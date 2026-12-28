use std::collections::BTreeMap;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use reeve_plugin::records::{DeviceCommand, HealthReport, PluginHealthStatus};
use reeve_plugin::{CallHost, Error, Host, Result, codes};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::config::{Account, Config};
use crate::devices;
use crate::holds::{Holds, Permit, Turn as LoginTurn};
use crate::lock;
use crate::memory::Memory;
use crate::reporter::Reporter;
use crate::search::{Found, search};
use crate::session::Session;
use crate::store::Store;
use crate::trouble::Trouble;
use crate::worker::{Order, Status, Turn, Worker};

const MOST_DEVICES: usize = 128;
const LOGINS_AT_ONCE: usize = 4;
const MOST_TROUBLES_NAMED: usize = 3;
const FAREWELL: Duration = Duration::from_secs(2);
const LOOK_FOR_A_CANCEL: Duration = Duration::from_millis(100);

#[cfg(not(test))]
fn search_interval(_: &Config) -> Duration {
    Duration::from_secs(5 * 60)
}
#[cfg(test)]
fn search_interval(config: &Config) -> Duration {
    config.poll / 4
}

#[cfg(not(test))]
const SHORTEST_SEARCH_GAP: Duration = Duration::from_secs(30);
#[cfg(test)]
const SHORTEST_SEARCH_GAP: Duration = Duration::from_millis(50);

pub struct Network {
    shared: Arc<Shared>,
    runtime: Mutex<Option<Runtime>>,
}

pub struct Shared {
    pub config: Config,
    pub reporter: Arc<Reporter>,
    host: Host,
    kept: OnceLock<Kept>,
    pub search_wanted: Notify,
    devices: Mutex<BTreeMap<String, Device>>,
    outcome: Mutex<Option<Vec<String>>>,
}

struct Device {
    orders: mpsc::Sender<Order>,
    status: Arc<Mutex<Status>>,
}

pub struct Kept {
    pub memory: Memory,
    pub holds: Arc<Holds>,
}

impl Kept {
    async fn load(host: Host, account: &Account) -> Result<Kept> {
        let store = Arc::new(Store::open(host).await?);
        Ok(Kept { memory: Memory::load(store.clone()).await?, holds: Arc::new(Holds::load(store, account).await?) })
    }
}

impl Network {
    pub fn start(config: Config, reporter: Arc<Reporter>, host: Host) -> std::io::Result<Network> {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let shared = Arc::new(Shared {
            config,
            reporter,
            host,
            kept: OnceLock::new(),
            search_wanted: Notify::new(),
            devices: Mutex::default(),
            outcome: Mutex::default(),
        });
        runtime.spawn(shared.clone().keep_searching());
        Ok(Network { shared, runtime: Mutex::new(Some(runtime)) })
    }

    pub fn stop(&self) {
        lock(&self.shared.devices).clear();
        if let Some(runtime) = lock(&self.runtime).take() {
            runtime.shutdown_timeout(FAREWELL);
        }
    }

    pub fn repeat_reports(&self) {
        self.shared.reporter.forget_descriptions();
        for device in lock(&self.shared.devices).values() {
            let _ = device.orders.try_send(Order::Poll);
        }
        self.shared.search_wanted.notify_one();
    }

    pub fn command(&self, caller: &CallHost, source_id: &str, command: DeviceCommand) -> Result<()> {
        let unknown =
            || Error::coded(codes::INVALID_OPERATION, "The device has not been found yet, so the command was not sent.");
        let (orders, status) = {
            let devices = lock(&self.shared.devices);
            let serves =
                |device: &&Device| lock(&device.status).sources.iter().any(|(id, _)| devices::source_id(id) == source_id);
            let device = devices.values().find(serves).ok_or_else(unknown)?;
            (device.orders.clone(), device.status.clone())
        };
        if let Some(trouble) = lock(&status).trouble.clone() {
            let reason = format!("The device is offline: {trouble}. The command was not sent.");
            return Err(Error::coded(codes::INVALID_OPERATION, reason));
        }
        let turn = Arc::new(Turn::default());
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        let order = Order::Command { source_id: source_id.to_owned(), command, turn: turn.clone(), reply };
        let stopped = || {
            if turn.give_up() {
                Error::coded(codes::INVALID_OPERATION, "The plugin stopped before the command, so it was not sent.")
            } else {
                Error::coded(codes::TIMEOUT, "The plugin stopped during the command, which may have been carried out.")
            }
        };
        orders.blocking_send(order).map_err(|_| stopped())?;
        loop {
            match answer.recv_timeout(LOOK_FOR_A_CANCEL) {
                Ok(outcome) => return outcome,
                Err(RecvTimeoutError::Disconnected) => return Err(stopped()),
                Err(RecvTimeoutError::Timeout) if caller.is_cancelled() && turn.give_up() => {
                    return Err(Error::coded(codes::CANCELLED, "The command was given up before it was sent."));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub fn health(&self) -> HealthReport {
        let outcome = lock(&self.shared.outcome).clone();
        let waiting = self.shared.kept().map_or(0, |kept| kept.holds.waiting());
        let Some(mut troubles) = outcome.or((waiting > 0).then(Vec::new)) else {
            return HealthReport::new(PluginHealthStatus::Healthy).with_message("Looking for devices.");
        };
        let devices = lock(&self.shared.devices);
        for device in devices.values() {
            let status = lock(&device.status);
            if let Some(trouble) = &status.trouble {
                troubles.push(format!("{}: {trouble}.", status.name));
            }
        }
        if waiting > 0 && troubles.is_empty() {
            let message = format!("Signing in to devices; {waiting} wait for their turn.");
            return HealthReport::new(PluginHealthStatus::Healthy).with_message(message);
        }
        if troubles.is_empty() {
            let message = match devices.len() {
                0 => "No devices found. List their addresses when a broadcast does not reach them.".to_owned(),
                1 => "1 device.".to_owned(),
                count => format!("{count} devices."),
            };
            return HealthReport::new(PluginHealthStatus::Healthy).with_message(message);
        }
        let more = troubles.len().saturating_sub(MOST_TROUBLES_NAMED);
        troubles.truncate(MOST_TROUBLES_NAMED);
        let mut message = troubles.join(" ");
        if more > 0 {
            message += &format!(" And {more} more.");
        }
        HealthReport::new(PluginHealthStatus::Degraded).with_message(message)
    }
}

impl Shared {
    async fn keep_searching(self: Arc<Self>) {
        self.load_what_was_kept().await;
        let interval = search_interval(&self.config);
        let mut is_first = true;
        loop {
            let troubles = self.search_once().await;
            if std::mem::take(&mut is_first) {
                self.miss_the_absent().await;
            }
            for trouble in &troubles {
                if !lock(&self.outcome).as_ref().is_some_and(|before| before.contains(trouble)) {
                    self.reporter.warning(trouble);
                }
            }
            *lock(&self.outcome) = Some(troubles);
            let first_end = self.kept().and_then(|kept| kept.holds.first_end()).unwrap_or(interval);
            let next = Instant::now() + first_end.min(interval);
            tokio::time::sleep(SHORTEST_SEARCH_GAP).await;
            let _ = tokio::time::timeout_at(next, self.search_wanted.notified()).await;
        }
    }

    async fn load_what_was_kept(&self) {
        let mut last_reason = None;
        while self.kept.get().is_none() {
            let reason = match Kept::load(self.host.clone(), &self.config.account).await {
                Ok(kept) => {
                    let _ = self.kept.set(kept);
                    return;
                }
                Err(error) if error.code() == Some(codes::PERMISSION_DENIED) => {
                    "Grant the permission storage: the plugin remembers there which devices must not be signed in to yet."
                        .to_owned()
                }
                Err(error) => format!("What the plugin remembers cannot be read, so it signs in to no device: {error}"),
            };
            *lock(&self.outcome) = Some(vec![reason.clone()]);
            if last_reason.as_ref() != Some(&reason) {
                self.reporter.warning(&reason);
                last_reason = Some(reason);
            }
            tokio::time::sleep(SHORTEST_SEARCH_GAP).await;
        }
    }

    pub fn kept(&self) -> Option<&Kept> {
        self.kept.get()
    }

    pub async fn sign_in(&self, found: &Found) -> Result<Session, Trouble> {
        let _turn = self.kept().map(|kept| kept.holds.begin(*found.address.ip()));
        self.log_in(found).await
    }

    async fn turn(&self, found: &Found) -> Result<Option<LoginTurn>, Trouble> {
        let ip = *found.address.ip();
        match self.kept() {
            Some(kept) if found.trouble.is_none() && !kept.holds.is_closed() && kept.holds.on(ip).is_none() => {
                kept.holds.turn(ip).await.map(Some).ok_or(Trouble::TooManyFailures)
            }
            _ => Ok(None),
        }
    }

    async fn log_in(&self, found: &Found) -> Result<Session, Trouble> {
        if let Some(trouble) = &found.trouble {
            return Err(trouble.clone());
        }
        let holds = &self.kept().ok_or(Trouble::Unreachable)?.holds;
        if holds.is_closed() {
            return Err(Trouble::Closed);
        }
        let ip = *found.address.ip();
        if let Some(trouble) = holds.on(ip) {
            return Err(trouble);
        }
        let session = Session::open(&self.config.account, found, Permit { holds: holds.clone(), ip }).await;
        match &session {
            Ok(_) => holds.welcome(ip).await,
            Err(Trouble::Damaged | Trouble::Refused(_) | Trouble::Unknown) => holds.acquit(ip).await,
            Err(trouble) => holds.put(ip, trouble).await,
        }
        session
    }

    async fn search_once(self: &Arc<Self>) -> Vec<String> {
        let search = search(&self.config).await;
        let mut troubles = search.troubles;
        let places = Arc::new(Semaphore::new(LOGINS_AT_ONCE));
        let mut logins = JoinSet::new();
        let mut waiting = 0;
        let mut is_closed = false;
        for found in search.found {
            if self.pass_on(&found) {
                continue;
            }
            let (shared, places) = (self.clone(), places.clone());
            logins.spawn(async move {
                let outcome = shared.greet(&found, &places).await;
                (*found.address.ip(), outcome)
            });
        }
        while let Some(login) = logins.join_next().await {
            match login {
                Ok((_, Err(Trouble::TooManyFailures))) => waiting += 1,
                Ok((_, Err(Trouble::Closed))) => is_closed = true,
                Ok((ip, Err(trouble))) => troubles.push(format!("{ip}: {trouble}.")),
                _ => {}
            }
        }
        troubles.sort();
        if is_closed {
            troubles.insert(
                0,
                "What the plugin noted about failed logins is damaged, so it signs in to no device for an hour.".to_owned(),
            );
        }
        if waiting > 0 {
            troubles.insert(
                0,
                format!("Too many logins failed within half an hour, so {waiting} new devices wait. Check the account."),
            );
        }
        troubles
    }

    async fn greet(self: &Arc<Self>, found: &Found, places: &Semaphore) -> Result<(), Trouble> {
        if self.kept().is_some_and(|kept| kept.holds.knows(*found.address.ip())) {
            let _place = places.acquire().await;
            return self.admit(self.sign_in(found).await?, found);
        }
        let _turn = self.turn(found).await?;
        let session = self.log_in(found).await?;
        self.admit(session, found)
    }

    pub fn admit(self: &Arc<Self>, session: Session, found: &Found) -> Result<(), Trouble> {
        let mut devices = lock(&self.devices);
        if let Some(device) = devices.get(&session.mac) {
            if lock(&device.status).trouble.is_some() {
                let _ = device.orders.try_send(Order::Session(Box::new(session), found.clone()));
            }
            return Ok(());
        }
        if devices.len() >= MOST_DEVICES {
            return Err(Trouble::Unsupported(format!("all {MOST_DEVICES} places are taken")));
        }
        let mac = session.mac.clone();
        let (orders, status) = Worker::start(self.clone(), session, found.clone());
        devices.insert(mac, Device { orders, status });
        Ok(())
    }

    fn pass_on(&self, found: &Found) -> bool {
        let devices = lock(&self.devices);
        let Some(device) = devices.values().find(|device| lock(&device.status).ip == *found.address.ip()) else { return false };
        if found.has_answered {
            let _ = device.orders.try_send(Order::Found(found.clone()));
        }
        true
    }

    async fn miss_the_absent(&self) {
        let served: Vec<String> =
            lock(&self.devices).values().flat_map(|device| lock(&device.status).sources.clone()).map(|(id, _)| id).collect();
        for (id, name) in self.kept().map(|kept| kept.memory.remembered()).unwrap_or_default() {
            if !served.contains(&id) {
                self.reporter.offline(&id, &name).await;
            }
        }
    }
}

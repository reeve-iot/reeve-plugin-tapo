use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reeve_plugin::records::{DeviceCommand, HealthReport, PluginHealthStatus};
use reeve_plugin::{CallHost, Error, Result, codes};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::config::Config;
use crate::devices;
use crate::lock;
use crate::memory::Memory;
use crate::reporter::Reporter;
use crate::search::{Found, search};
use crate::session::Session;
use crate::trouble::Trouble;
use crate::worker::{Order, Status, Worker};

const MOST_DEVICES: usize = 128;
const LOGINS_AT_ONCE: usize = 8;
const MOST_TROUBLES_NAMED: usize = 3;
const FAREWELL: Duration = Duration::from_secs(2);
const LOOK_FOR_A_CANCEL: Duration = Duration::from_millis(100);

#[cfg(not(test))]
const SEARCH_INTERVAL: Duration = Duration::from_secs(5 * 60);
#[cfg(test)]
const SEARCH_INTERVAL: Duration = Duration::from_millis(500);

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
    pub memory: Memory,
    pub holds: Holds,
    pub search_wanted: Notify,
    devices: Mutex<BTreeMap<String, Device>>,
    outcome: Mutex<Option<Vec<String>>>,
}

struct Device {
    orders: mpsc::Sender<Order>,
    status: Arc<Mutex<Status>>,
}

#[derive(Default)]
pub struct Holds(Mutex<BTreeMap<IpAddr, (Instant, Trouble)>>);

impl Holds {
    pub fn put(&self, ip: IpAddr, trouble: &Trouble) {
        if let Some(time) = trouble.hold() {
            lock(&self.0).insert(ip, (Instant::now() + time, trouble.clone()));
        }
    }

    pub fn on(&self, ip: IpAddr) -> Option<Trouble> {
        let mut holds = lock(&self.0);
        holds.retain(|_, (until, _)| *until > Instant::now());
        holds.get(&ip).map(|(_, trouble)| trouble.clone())
    }

    fn lift(&self, ip: IpAddr) {
        lock(&self.0).remove(&ip);
    }
}

impl Network {
    pub fn start(config: Config, reporter: Arc<Reporter>, memory: Memory) -> std::io::Result<Network> {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let shared = Arc::new(Shared {
            config,
            reporter,
            memory,
            holds: Holds::default(),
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
        let begun = Arc::new(AtomicBool::new(false));
        let (reply, mut answer) = oneshot::channel();
        let order = Order::Command { source_id: source_id.to_owned(), command, begun: begun.clone(), reply };
        let stopped = || {
            if begun.load(Ordering::SeqCst) {
                Error::coded(codes::TIMEOUT, "The plugin stopped during the command, which may have been carried out.")
            } else {
                Error::coded(codes::INVALID_OPERATION, "The plugin stopped before the command, so it was not sent.")
            }
        };
        orders.blocking_send(order).map_err(|_| stopped())?;
        let runtime = lock(&self.runtime).as_ref().map(|runtime| runtime.handle().clone()).ok_or_else(stopped)?;
        loop {
            let waited = runtime.block_on(async { tokio::time::timeout(LOOK_FOR_A_CANCEL, &mut answer).await });
            match waited {
                Ok(Ok(outcome)) => return outcome,
                Ok(Err(_)) => return Err(stopped()),
                Err(_) if caller.is_cancelled() && !begun.load(Ordering::SeqCst) => {
                    return Err(Error::coded(codes::CANCELLED, "The command was given up before it was sent."));
                }
                Err(_) => {}
            }
        }
    }

    pub fn health(&self) -> HealthReport {
        let Some(mut troubles) = lock(&self.shared.outcome).clone() else {
            return HealthReport::new(PluginHealthStatus::Healthy).with_message("Looking for devices.");
        };
        let devices = lock(&self.shared.devices);
        for device in devices.values() {
            let status = lock(&device.status);
            if let Some(trouble) = &status.trouble {
                troubles.push(format!("{}: {trouble}.", status.name));
            }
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
        self.memory.load().await;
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
            tokio::time::sleep(SHORTEST_SEARCH_GAP).await;
            let _ = tokio::time::timeout(SEARCH_INTERVAL, self.search_wanted.notified()).await;
        }
    }

    async fn search_once(self: &Arc<Self>) -> Vec<String> {
        let search = search(&self.config).await;
        let mut troubles = search.troubles;
        let gate = Arc::new(Semaphore::new(LOGINS_AT_ONCE));
        let mut logins = JoinSet::new();
        for found in search.found {
            if self.pass_on(&found) {
                continue;
            }
            let (shared, gate) = (self.clone(), gate.clone());
            logins.spawn(async move {
                let _turn = gate.acquire_owned().await;
                let outcome = shared.greet(&found).await;
                (found.ip, outcome)
            });
        }
        while let Some(login) = logins.join_next().await {
            if let Ok((ip, Err(trouble))) = login {
                troubles.push(format!("{ip}: {trouble}."));
            }
        }
        troubles.sort();
        troubles
    }

    async fn greet(self: &Arc<Self>, found: &Found) -> Result<(), Trouble> {
        if let Some(trouble) = &found.trouble {
            return Err(trouble.clone());
        }
        if let Some(trouble) = self.holds.on(found.ip) {
            return Err(trouble);
        }
        let session = Session::open(&self.config.account, &found.address, found.kind).await;
        let session = session.inspect_err(|trouble| self.holds.put(found.ip, trouble))?;
        self.holds.lift(found.ip);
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
        let Some(device) = devices.values().find(|device| lock(&device.status).ip == found.ip) else { return false };
        let _ = device.orders.try_send(Order::Found(found.clone()));
        true
    }

    async fn miss_the_absent(&self) {
        let served: Vec<String> =
            lock(&self.devices).values().flat_map(|device| lock(&device.status).sources.clone()).map(|(id, _)| id).collect();
        for (id, name) in self.memory.remembered() {
            if !served.contains(&id) {
                self.reporter.offline(&id, &name).await;
            }
        }
    }
}

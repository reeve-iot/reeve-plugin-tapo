use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reeve_plugin::records::DeviceCommand;
use reeve_plugin::{Error, Result, codes};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::commands::Change;
use crate::devices;
use crate::lock;
use crate::network::Shared;
use crate::reading::Reading;
use crate::search::Found;
use crate::session::Session;
use crate::trouble::Trouble;

const QUEUE: usize = 32;
const NOWHERE: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
const MISSES_BEFORE_OFFLINE: u32 = 2;
const CONFIRMING_READS: usize = 6;
const LONGEST_RETRY: Duration = Duration::from_secs(5 * 60);

#[cfg(not(test))]
const FIRST_RETRY: Duration = Duration::from_secs(5);
#[cfg(test)]
const FIRST_RETRY: Duration = Duration::from_millis(50);

#[cfg(not(test))]
const CONFIRMING_PAUSE: Duration = Duration::from_millis(500);
#[cfg(test)]
const CONFIRMING_PAUSE: Duration = Duration::from_millis(30);

pub enum Order {
    Poll,
    Session(Box<Session>, Found),
    Found(Found),
    Command { source_id: String, command: DeviceCommand, turn: Arc<Turn>, reply: SyncSender<Result<()>> },
}

#[derive(Default)]
pub struct Turn(AtomicU8);

impl Turn {
    const WAITING: u8 = 0;
    const BEGUN: u8 = 1;
    const GIVEN_UP: u8 = 2;

    fn begin(&self) -> bool {
        self.0.compare_exchange(Self::WAITING, Self::BEGUN, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    pub fn give_up(&self) -> bool {
        match self.0.compare_exchange(Self::WAITING, Self::GIVEN_UP, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => true,
            Err(turn) => turn == Self::GIVEN_UP,
        }
    }
}

pub struct Status {
    pub name: String,
    pub ip: Ipv4Addr,
    pub sources: Vec<(String, String)>,
    pub trouble: Option<Trouble>,
}

pub struct Worker {
    shared: Arc<Shared>,
    status: Arc<Mutex<Status>>,
    found: Found,
    mac: String,
    session: Option<Session>,
    readings: Vec<Reading>,
    misses: u32,
}

impl Worker {
    pub fn start(shared: Arc<Shared>, session: Session, found: Found) -> (mpsc::Sender<Order>, Arc<Mutex<Status>>) {
        let (orders, inbox) = mpsc::channel(QUEUE);
        let status = Status { name: session.name.clone(), ip: *found.address.ip(), sources: Vec::new(), trouble: None };
        let status = Arc::new(Mutex::new(status));
        let worker = Worker {
            shared,
            status: status.clone(),
            found,
            mac: session.mac.clone(),
            session: Some(session),
            readings: Vec::new(),
            misses: 0,
        };
        tokio::spawn(worker.run(inbox));
        (orders, status)
    }

    async fn run(mut self, mut inbox: mpsc::Receiver<Order>) {
        let mut next = Instant::now();
        loop {
            let (order, is_due) = match tokio::time::timeout_at(next, inbox.recv()).await {
                Ok(Some(order)) => (order, false),
                Ok(None) => return,
                Err(_) => (Order::Poll, true),
            };
            match order {
                Order::Session(session, found) => {
                    if self.session.is_none() {
                        self.found = found;
                        self.session = Some(*session);
                        lock(&self.status).ip = *self.found.address.ip();
                    }
                }
                Order::Command { source_id, command, turn, reply } => {
                    let _ = reply.send(self.carry_out(&source_id, &command, &turn).await);
                    continue;
                }
                Order::Found(found) => {
                    if self.session.is_some() || self.found.address.ip() != found.address.ip() {
                        continue;
                    }
                    self.found = found;
                }
                Order::Poll if self.session.is_none() && !is_due => continue,
                Order::Poll => {}
            }
            next = Instant::now() + self.poll().await;
        }
    }

    async fn poll(&mut self) -> Duration {
        match self.read_all().await {
            Ok(()) => self.shared.config.poll,
            Err(trouble) => self.miss(trouble).await,
        }
    }

    async fn read_all(&mut self) -> Result<(), Trouble> {
        if self.session.is_none() {
            if self.found.address == NOWHERE {
                return Err(Trouble::Unreachable);
            }
            let session = self.shared.sign_in(&self.found).await?;
            if session.mac != self.mac {
                lock(&self.status).ip = *NOWHERE.ip();
                let found = Found { address: NOWHERE, ..self.found.clone() };
                let _ = self.shared.admit(session, &std::mem::replace(&mut self.found, found));
                return Err(Trouble::Unreachable);
            }
            self.session = Some(session);
        }
        let readings = self.read(true).await?;
        self.publish(readings).await;
        let session = self.session.as_mut().ok_or(Trouble::Unknown)?;
        let found = session.presses(&self.readings).await;
        for press in &found.presses {
            self.shared.reporter.pressed(press).await;
        }
        for name in found.set_back_of {
            self.shared.reporter.warning(format!("{name}: the clock of its hub was set back; its presses go on being reported."));
        }
        for name in found.missed_of {
            self.shared
                .reporter
                .warning(format!("{name}: it was used so often since the last look that older presses are missing."));
        }
        Ok(())
    }

    async fn read(&mut self, with_meters: bool) -> Result<Vec<Reading>, Trouble> {
        let session = self.session.as_mut().ok_or(Trouble::Unreachable)?;
        match session.read(with_meters).await {
            Err(Trouble::SessionEnded) => match self.renewed().await?.read(with_meters).await {
                Err(Trouble::SessionEnded) => Err(self.hold(Trouble::LoginFailed).await),
                outcome => outcome,
            },
            outcome => outcome,
        }
    }

    async fn renewed(&mut self) -> Result<&mut Session, Trouble> {
        let _turn = self.shared.kept().map(|kept| kept.holds.begin(*self.found.address.ip()));
        let session = self.session.as_mut().ok_or(Trouble::Unreachable)?;
        if let Err(trouble) = session.renew().await {
            return Err(self.hold(trouble).await);
        }
        if let Some(kept) = self.shared.kept() {
            kept.holds.welcome(*self.found.address.ip()).await;
        }
        self.session.as_mut().ok_or(Trouble::Unreachable)
    }

    async fn hold(&mut self, trouble: Trouble) -> Trouble {
        if trouble.hold().is_some() {
            if let Some(kept) = self.shared.kept() {
                kept.holds.put(*self.found.address.ip(), &trouble).await;
            }
            self.miss(trouble.clone()).await;
        }
        trouble
    }

    async fn publish(&mut self, readings: Vec<Reading>) {
        let sources: Vec<(String, String)> = readings.iter().map(|reading| (reading.id.clone(), reading.name.clone())).collect();
        {
            let mut status = lock(&self.status);
            if let [only] = &readings[..] {
                status.name.clone_from(&only.name);
            }
            status.sources.clone_from(&sources);
            status.trouble = None;
        }
        self.misses = 0;
        let before = std::mem::replace(&mut self.readings, readings);
        for gone in before.iter().filter(|old| !self.readings.iter().any(|new| new.id == old.id)) {
            self.shared.reporter.offline(&gone.id, &gone.name).await;
        }
        for reading in &self.readings {
            self.shared.reporter.report(reading).await;
        }
        if let Some(kept) = self.shared.kept() {
            kept.memory.remember(&sources).await;
        }
    }

    async fn miss(&mut self, trouble: Trouble) -> Duration {
        self.misses = self.misses.saturating_add(1);
        if trouble.hold().is_some() || self.misses >= MISSES_BEFORE_OFFLINE {
            self.session = None;
            let is_news = lock(&self.status).trouble.replace(trouble.clone()) != Some(trouble.clone());
            if is_news {
                let name = lock(&self.status).name.clone();
                self.shared.reporter.warning(format!("{name}: {trouble}."));
                self.shared.search_wanted.notify_one();
            }
            for reading in &self.readings {
                self.shared.reporter.offline(&reading.id, &reading.name).await;
            }
        }
        let retry = FIRST_RETRY * 2_u32.saturating_pow(self.misses.saturating_sub(1).min(10));
        let rest = self.shared.kept().and_then(|kept| kept.holds.rest(*self.found.address.ip()));
        rest.or(trouble.hold()).unwrap_or(retry.min(LONGEST_RETRY))
    }

    async fn carry_out(&mut self, source_id: &str, command: &DeviceCommand, turn: &Turn) -> Result<()> {
        let not_sent = |reason: String| Error::coded(codes::INVALID_OPERATION, format!("{reason} The command was not sent."));
        let reading = self.readings.iter().find(|reading| devices::source_id(&reading.id) == source_id).cloned();
        let reading = reading.ok_or_else(|| not_sent("The device is not known.".to_owned()))?;
        if !reading.is_online {
            return Err(not_sent(format!("{} does not answer its hub.", reading.name)));
        }
        let change = Change::from(command, &reading)?;
        let Some(session) = self.session.as_mut() else {
            return Err(not_sent(format!("{} is offline.", reading.name)));
        };
        if !turn.begin() {
            return Err(not_sent("The command was given up.".to_owned()));
        }
        let mut forwarded = session.forwarded();
        let mut sent = session.send(&change, &reading).await;
        if let Err((0, Trouble::SessionEnded)) = sent {
            let session = self.renewed().await.map_err(|trouble| not_sent(format!("{}: {trouble}.", reading.name)))?;
            forwarded = session.forwarded();
            sent = session.send(&change, &reading).await;
        }
        let was_forwarded = forwarded.is_none() || self.session.as_ref().and_then(Session::forwarded) != forwarded;
        match sent {
            Err((0, _)) if !was_forwarded => Err(not_sent(format!("{} cannot be reached.", reading.name))),
            Ok(()) => self.confirm(&change, &reading).await,
            Err((0, Trouble::Refused(reason))) => {
                let text = format!("{} refused the command ({reason}), which was not carried out.", reading.name);
                Err(Error::coded(codes::FAILED, text))
            }
            Err((0, trouble @ Trouble::SessionEnded)) => Err(not_sent(format!("{}: {trouble}.", reading.name))),
            Err((0, trouble)) => {
                let text = format!("{}: {trouble}. The command may have been carried out.", reading.name);
                Err(Error::coded(codes::TIMEOUT, text))
            }
            Err((done, trouble)) => {
                let parts = change.parts();
                let text =
                    format!("{}: {trouble}. {done} of {parts} parts of the command were carried out before.", reading.name);
                Err(Error::coded(codes::TIMEOUT, text))
            }
        }
    }

    async fn confirm(&mut self, change: &Change, before: &Reading) -> Result<()> {
        for attempt in 0..CONFIRMING_READS {
            if attempt > 0 {
                tokio::time::sleep(CONFIRMING_PAUSE).await;
            }
            let Ok(readings) = self.read(false).await else { continue };
            if readings.iter().any(|reading| reading.id == before.id && change.is_shown_by(reading)) {
                if let Ok(whole) = self.read(true).await {
                    self.publish(whole).await;
                }
                return Ok(());
            }
        }
        let text = format!(
            "{} accepted the command but does not show the wanted state. The command may have been carried out.",
            before.name
        );
        Err(Error::coded(codes::TIMEOUT, text))
    }
}

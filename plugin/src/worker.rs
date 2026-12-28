use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reeve_plugin::records::DeviceCommand;
use reeve_plugin::{Error, Result, codes};
use tokio::sync::{mpsc, oneshot};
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
const NOWHERE: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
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
    Command { source_id: String, command: DeviceCommand, begun: Arc<AtomicBool>, reply: oneshot::Sender<Result<()>> },
}

pub struct Status {
    pub name: String,
    pub ip: IpAddr,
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
        let status = Status { name: session.name.clone(), ip: found.ip, sources: Vec::new(), trouble: None };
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
            let order = match tokio::time::timeout_at(next, inbox.recv()).await {
                Ok(Some(order)) => order,
                Ok(None) => return,
                Err(_) => Order::Poll,
            };
            match order {
                Order::Session(session, found) => {
                    if self.session.is_none() {
                        self.found = found;
                        self.session = Some(*session);
                        lock(&self.status).ip = self.found.ip;
                    }
                }
                Order::Command { source_id, command, begun, reply } => {
                    if !reply.is_closed() {
                        let outcome = self.carry_out(&source_id, &command, &begun).await;
                        let _ = reply.send(outcome);
                    }
                    continue;
                }
                Order::Found(found) => {
                    if self.session.is_some() || self.found.ip != found.ip {
                        continue;
                    }
                    self.found = found;
                }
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
            if self.found.ip == NOWHERE {
                return Err(Trouble::Unreachable);
            }
            if let Some(trouble) = self.shared.holds.on(self.found.ip) {
                return Err(trouble);
            }
            let session = Session::open(&self.shared.config.account, &self.found.address, self.found.kind).await?;
            if session.mac != self.mac {
                lock(&self.status).ip = NOWHERE;
                let found = Found { ip: NOWHERE, ..self.found.clone() };
                let _ = self.shared.admit(session, &std::mem::replace(&mut self.found, found));
                return Err(Trouble::Unreachable);
            }
            self.session = Some(session);
        }
        let readings = self.read(true).await?;
        self.publish(readings).await;
        let session = self.session.as_mut().ok_or(Trouble::Unknown)?;
        for press in session.presses(&self.readings).await {
            self.shared.reporter.pressed(&press).await;
        }
        Ok(())
    }

    async fn read(&mut self, with_meters: bool) -> Result<Vec<Reading>, Trouble> {
        let session = self.session.as_mut().ok_or(Trouble::Unreachable)?;
        match session.read(with_meters).await {
            Err(Trouble::SessionEnded) => self.renewed().await?.read(with_meters).await,
            outcome => outcome,
        }
    }

    async fn renewed(&mut self) -> Result<&mut Session, Trouble> {
        let session = self.session.as_mut().ok_or(Trouble::Unreachable)?;
        if let Err(trouble) = session.renew().await {
            if trouble.hold().is_some() {
                self.miss(trouble.clone()).await;
            }
            return Err(trouble);
        }
        self.session.as_mut().ok_or(Trouble::Unreachable)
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
        self.shared.memory.remember(&sources).await;
    }

    async fn miss(&mut self, trouble: Trouble) -> Duration {
        self.misses = self.misses.saturating_add(1);
        self.shared.holds.put(self.found.ip, &trouble);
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
        trouble.hold().unwrap_or(retry.min(LONGEST_RETRY))
    }

    async fn carry_out(&mut self, source_id: &str, command: &DeviceCommand, begun: &AtomicBool) -> Result<()> {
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
        begun.store(true, Ordering::SeqCst);
        let mut sent = session.send(&change, &reading).await;
        if let Err((0, Trouble::SessionEnded)) = sent {
            let session = self.renewed().await.map_err(|trouble| not_sent(format!("{}: {trouble}.", reading.name)))?;
            sent = session.send(&change, &reading).await;
        }
        match sent {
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

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reeve_plugin::Result;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tokio::sync::Notify;

use crate::config::Account;
use crate::lock;
use crate::store::{Store, now};
use crate::trouble::Trouble;

const NAME: &str = "holds";
const ROUNDS: u32 = 100_000;
const MARKS: u8 = 16;
const MOST_FAILURES: usize = 5;
const FAILURES_COUNT_FOR: u64 = 30 * 60;
const REST_AFTER_DAMAGE: u64 = 60 * 60;
const FIRST_CUT: u64 = 60;
const LATER_CUTS: u64 = 15 * 60;
const DAY: u64 = 24 * 60 * 60;
const KNOWN_FOR: u64 = 30 * DAY;

pub struct Holds {
    store: Arc<Store>,
    salt: String,
    mark: u8,
    kept: Mutex<Kept>,
    saving: tokio::sync::Mutex<()>,
    ended: Notify,
    waiting: AtomicUsize,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Kept {
    closed_until: u64,
    held: BTreeMap<Ipv4Addr, Hold>,
    failures: Vec<(u64, Ipv4Addr)>,
    known: BTreeMap<Ipv4Addr, Known>,
    running: BTreeMap<Ipv4Addr, HasProof>,
}

type HasProof = bool;

#[derive(Clone, Debug, PartialEq)]
struct Hold {
    until: u64,
    trouble: Trouble,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Known {
    at: u64,
    cuts: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Room {
    Now,
    Later,
    None,
}

pub struct Turn {
    holds: Arc<Holds>,
    ip: Ipv4Addr,
}

impl Drop for Turn {
    fn drop(&mut self) {
        lock(&self.holds.kept).running.remove(&self.ip);
        self.holds.ended.notify_waiters();
    }
}

impl Kept {
    fn forget_the_old(&mut self, now: u64) {
        self.failures.retain(|(at, _)| at + FAILURES_COUNT_FOR > now);
        self.known.retain(|_, known| known.at + KNOWN_FOR > now);
    }

    fn has_room_for(&mut self, ip: Ipv4Addr, now: u64) -> Room {
        self.forget_the_old(now);
        let undecided = self.running.values().filter(|has_proof| **has_proof).count();
        let failed = self.failures.len().saturating_sub(undecided);
        if self.known.contains_key(&ip) || failed + self.running.len() < MOST_FAILURES {
            Room::Now
        } else if failed < MOST_FAILURES {
            Room::Later
        } else {
            Room::None
        }
    }

    fn clear(&mut self, ip: Ipv4Addr) {
        self.held.remove(&ip);
        self.failures.retain(|(_, failed)| *failed != ip);
        self.mark_proof(ip, false);
    }

    fn take_back_a_failure(&mut self, ip: Ipv4Addr) {
        if let Some(at) = self.failures.iter().rposition(|(_, failed)| *failed == ip) {
            self.failures.remove(at);
        }
        self.mark_proof(ip, false);
    }

    fn mark_proof(&mut self, ip: Ipv4Addr, is_out: bool) {
        if let Some(has_proof) = self.running.get_mut(&ip) {
            *has_proof = is_out;
        }
    }
}

impl Holds {
    pub async fn load(store: Arc<Store>, account: &Account) -> Result<Holds> {
        let account = account.clone();
        let stored = store.read(NAME).await?;
        let is_new = stored.is_none();
        let stored = stored.and_then(|bytes| Stored::parse(&bytes));
        let is_damaged = stored.is_none() && !is_new;
        let salt = stored.as_ref().map_or_else(|| STANDARD.encode(rand::random::<[u8; 16]>()), |stored| stored.salt.clone());
        let mark = mark(account, salt.clone()).await;
        let mut kept = stored.filter(|stored| stored.mark == mark).map(|stored| stored.kept).unwrap_or_default();
        kept.forget_the_old(now());
        if is_damaged {
            kept.closed_until = now() + REST_AFTER_DAMAGE;
        }
        let holds = Holds {
            store,
            salt,
            mark,
            kept: Mutex::new(kept),
            saving: tokio::sync::Mutex::default(),
            ended: Notify::new(),
            waiting: AtomicUsize::new(0),
        };
        if is_damaged {
            holds.save().await;
        }
        Ok(holds)
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.kept).closed_until > now()
    }

    pub async fn before_a_proof(&self, ip: Ipv4Addr) -> bool {
        let before = {
            let mut kept = lock(&self.kept);
            kept.forget_the_old(now());
            let before = kept.clone();
            let rest = match kept.known.get_mut(&ip) {
                Some(known) => {
                    known.cuts += 1;
                    if known.cuts == 1 { FIRST_CUT } else { LATER_CUTS }
                }
                None => LATER_CUTS,
            };
            kept.held.insert(ip, Hold { until: now() + rest, trouble: Trouble::LoginCut });
            kept.failures.push((now(), ip));
            kept.mark_proof(ip, true);
            before
        };
        let is_saved = self.save().await;
        if !is_saved {
            let mut kept = lock(&self.kept);
            kept.held.remove(&ip);
            if let Some(hold) = before.held.get(&ip) {
                kept.held.insert(ip, hold.clone());
            }
            kept.take_back_a_failure(ip);
            if let (Some(known), Some(earlier)) = (kept.known.get_mut(&ip), before.known.get(&ip)) {
                *known = *earlier;
            }
        }
        is_saved
    }

    pub async fn put(&self, ip: Ipv4Addr, trouble: &Trouble) {
        let Some(time) = trouble.hold() else { return };
        {
            let mut kept = lock(&self.kept);
            let was_begun = kept.held.get(&ip).is_some_and(|hold| hold.trouble == Trouble::LoginCut);
            if was_begun && *trouble == Trouble::LoginCut {
                return;
            }
            kept.held.insert(ip, Hold { until: now() + time.as_secs(), trouble: trouble.clone() });
            if !was_begun && trouble.is_a_failed_proof() {
                kept.failures.push((now(), ip));
            }
        }
        if trouble.code().is_some() {
            self.save().await;
        }
    }

    pub async fn welcome(&self, ip: Ipv4Addr) {
        self.change(|kept| {
            kept.clear(ip);
            let known = kept.known.entry(ip).or_insert(Known { at: now(), cuts: 0 });
            known.cuts = 0;
            if known.at + DAY <= now() {
                known.at = now();
            }
        })
        .await;
    }

    pub async fn clear(&self, ip: Ipv4Addr) {
        self.change(|kept| kept.clear(ip)).await;
    }

    pub async fn acquit(&self, ip: Ipv4Addr) {
        self.change(|kept| {
            if kept.running.get(&ip) == Some(&true) {
                kept.take_back_a_failure(ip);
            }
        })
        .await;
    }

    async fn change(&self, change: impl FnOnce(&mut Kept)) {
        let is_news = {
            let mut kept = lock(&self.kept);
            let before = kept.clone();
            change(&mut kept);
            *kept != before
        };
        if is_news {
            self.save().await;
        }
    }

    pub fn knows(&self, ip: Ipv4Addr) -> bool {
        let mut kept = lock(&self.kept);
        kept.forget_the_old(now());
        kept.known.contains_key(&ip)
    }

    pub fn begin(self: &Arc<Self>, ip: Ipv4Addr) -> Turn {
        lock(&self.kept).running.insert(ip, false);
        Turn { holds: self.clone(), ip }
    }

    pub async fn turn(self: &Arc<Self>, ip: Ipv4Addr) -> Option<Turn> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let turn = self.wait_for_a_turn(ip).await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        turn
    }

    async fn wait_for_a_turn(self: &Arc<Self>, ip: Ipv4Addr) -> Option<Turn> {
        loop {
            let mut ended = std::pin::pin!(self.ended.notified());
            ended.as_mut().enable();
            {
                let mut kept = lock(&self.kept);
                match kept.has_room_for(ip, now()) {
                    Room::Now => {
                        kept.running.insert(ip, false);
                        return Some(Turn { holds: self.clone(), ip });
                    }
                    Room::Later => {}
                    Room::None => return None,
                }
            }
            ended.await;
        }
    }

    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    pub fn on(&self, ip: Ipv4Addr) -> Option<Trouble> {
        self.current(ip).map(|hold| hold.trouble)
    }

    pub fn first_end(&self) -> Option<Duration> {
        let kept = lock(&self.kept);
        let ends = kept.held.values().map(|hold| hold.until).chain([kept.closed_until]);
        ends.filter(|until| *until > now()).min().map(|until| Duration::from_secs(until - now()))
    }

    pub fn rest(&self, ip: Ipv4Addr) -> Option<Duration> {
        self.current(ip).map(|hold| Duration::from_secs(hold.until.saturating_sub(now()).max(1)))
    }

    fn current(&self, ip: Ipv4Addr) -> Option<Hold> {
        let mut kept = lock(&self.kept);
        kept.held.retain(|_, hold| hold.until > now());
        kept.held.get(&ip).cloned()
    }

    async fn save(&self) -> bool {
        let _turn = self.saving.lock().await;
        let stored = Stored { salt: self.salt.clone(), mark: self.mark, kept: lock(&self.kept).clone() };
        self.store.write(NAME, stored.to_json().to_string().into_bytes()).await
    }
}

struct Stored {
    salt: String,
    mark: u8,
    kept: Kept,
}

impl Stored {
    fn parse(bytes: &[u8]) -> Option<Stored> {
        let stored: Value = serde_json::from_slice(bytes).ok()?;
        let salt = stored["salt"].as_str().filter(|salt| STANDARD.decode(salt).is_ok_and(|salt| salt.len() == 16))?;
        let mark = u8::try_from(stored["mark"].as_u64()?).ok().filter(|mark| *mark < MARKS)?;
        let held = stored["held"].as_object()?.iter().map(|(ip, hold)| {
            let trouble = Trouble::from_code(hold["why"].as_str()?)?;
            let latest = now() + trouble.hold()?.as_secs();
            Some((ip.parse().ok()?, Hold { until: hold["until"].as_u64()?.min(latest), trouble }))
        });
        let failures = stored["failures"]
            .as_array()?
            .iter()
            .map(|failure| Some((failure["at"].as_u64()?.min(now()), failure["ip"].as_str()?.parse().ok()?)));
        let known = stored["known"].as_object()?.iter().map(|(ip, known)| {
            Some((ip.parse().ok()?, Known { at: known["at"].as_u64()?.min(now()), cuts: known["cuts"].as_u64()? }))
        });
        let kept = Kept {
            closed_until: stored["closedUntil"].as_u64()?.min(now() + REST_AFTER_DAMAGE),
            held: held.collect::<Option<_>>()?,
            failures: failures.collect::<Option<_>>()?,
            known: known.collect::<Option<_>>()?,
            running: BTreeMap::new(),
        };
        Some(Stored { salt: salt.to_owned(), mark, kept })
    }

    fn to_json(&self) -> Value {
        let held: Map<String, Value> = self
            .kept
            .held
            .iter()
            .filter_map(|(ip, hold)| Some((ip.to_string(), json!({"until": hold.until, "why": hold.trouble.code()?}))))
            .collect();
        let known: Map<String, Value> =
            self.kept.known.iter().map(|(ip, known)| (ip.to_string(), json!({"at": known.at, "cuts": known.cuts}))).collect();
        let failures: Vec<Value> = self.kept.failures.iter().map(|(at, ip)| json!({"at": at, "ip": ip.to_string()})).collect();
        json!({
            "salt": self.salt, "mark": self.mark, "closedUntil": self.kept.closed_until, "held": held, "failures": failures,
            "known": known,
        })
    }
}

pub struct Permit {
    pub holds: Arc<Holds>,
    pub ip: Ipv4Addr,
}

impl Permit {
    pub async fn is_given(&self) -> bool {
        self.holds.before_a_proof(self.ip).await
    }
}

async fn mark(account: Account, salt: String) -> u8 {
    let work = move || {
        let mut mark = [0; 1];
        let account = format!("{}\0{}", account.email, account.password);
        pbkdf2::pbkdf2_hmac::<Sha256>(account.as_bytes(), salt.as_bytes(), ROUNDS, &mut mark);
        mark[0] % MARKS
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_counts_as_known_for_thirty_days_only() {
        let (known, new) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
        let room = |ip, days| {
            let now = days * DAY;
            let mut kept = Kept { failures: vec![(now, new); MOST_FAILURES], ..Kept::default() };
            kept.known.insert(known, Known { at: 0, cuts: 0 });
            kept.has_room_for(ip, now)
        };

        assert_eq!((room(new, 1), room(known, 29), room(known, 30)), (Room::None, Room::Now, Room::None));
    }

    #[test]
    fn failed_and_running_logins_share_one_bound() {
        let ip = |last| Ipv4Addr::new(192, 0, 2, last);
        let room = |failed: u8, silent: u8, proving: u8| {
            let failures = (0..failed).chain(100..100 + proving).map(|last| (DAY, ip(last)));
            let running =
                (50..50 + silent).map(|last| (ip(last), false)).chain((100..100 + proving).map(|last| (ip(last), true)));
            let mut kept = Kept { failures: failures.collect(), running: running.collect(), ..Kept::default() };
            kept.has_room_for(ip(200), DAY)
        };

        assert_eq!(room(2, 1, 1), Room::Now);
        for (failed, silent, proving) in [(2, 1, 2), (4, 0, 1), (0, 5, 0), (0, 0, 5)] {
            assert_eq!(room(failed, silent, proving), Room::Later);
        }
        assert_eq!(room(5, 0, 1), Room::None);
    }
}

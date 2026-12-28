use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reeve_plugin::Result;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::config::Account;
use crate::lock;
use crate::store::{Store, now};
use crate::trouble::Trouble;

const NAME: &str = "holds";
const ROUNDS: u32 = 100_000;
const MOST_FAILURES: usize = 5;
const FAILURES_COUNT_FOR: u64 = 30 * 60;
const DAY: u64 = 24 * 60 * 60;
const KNOWN_FOR: u64 = 30 * DAY;

pub struct Holds {
    store: Arc<Store>,
    salt: String,
    mark: String,
    held: Mutex<BTreeMap<Ipv4Addr, (u64, Trouble)>>,
    failures: Mutex<Vec<u64>>,
    known: Mutex<BTreeMap<Ipv4Addr, u64>>,
    saving: tokio::sync::Mutex<()>,
}

impl Holds {
    pub async fn load(store: Arc<Store>, account: &Account) -> Result<Holds> {
        let stored: Value = serde_json::from_slice(&store.read(NAME).await?).unwrap_or_default();
        let salt = stored["salt"].as_str().map_or_else(|| STANDARD.encode(rand::random::<[u8; 16]>()), str::to_owned);
        let mark = mark(account.clone(), salt.clone()).await;
        let is_same_account = stored["mark"] == mark.as_str();
        let held = stored["held"].as_object().into_iter().flatten().filter(|_| is_same_account).filter_map(|(ip, hold)| {
            let trouble = Trouble::from_code(hold["why"].as_str()?)?;
            let latest = now() + trouble.hold()?.as_secs();
            Some((ip.parse().ok()?, (hold["until"].as_u64()?.min(latest), trouble)))
        });
        let held = Mutex::new(held.collect());
        let failures = stored["failures"].as_array().into_iter().flatten().filter(|_| is_same_account);
        let failures = Mutex::new(failures.filter_map(Value::as_u64).map(|at| at.min(now())).collect());
        let known = stored["known"].as_object().into_iter().flatten().filter(|_| is_same_account);
        let known = known.filter_map(|(ip, at)| Some((ip.parse().ok()?, at.as_u64()?)));
        let known = Mutex::new(known.filter(|(_, at)| at + KNOWN_FOR > now()).collect());
        Ok(Holds { store, salt, mark, held, failures, known, saving: tokio::sync::Mutex::default() })
    }

    pub async fn put(&self, ip: Ipv4Addr, trouble: &Trouble) {
        let Some(time) = trouble.hold() else { return };
        lock(&self.held).insert(ip, (now() + time.as_secs(), trouble.clone()));
        if trouble.is_a_failed_proof() {
            lock(&self.failures).push(now());
        }
        if trouble.code().is_some() {
            self.save().await;
        }
    }

    pub async fn welcome(&self, ip: Ipv4Addr) {
        let is_news = {
            let mut known = lock(&self.known);
            let is_news = known.get(&ip).is_none_or(|at| at + DAY <= now());
            if is_news {
                known.insert(ip, now());
            }
            is_news
        };
        if is_news {
            self.save().await;
        }
    }

    pub fn keeps_out(&self, ip: Ipv4Addr) -> bool {
        self.are_too_many() && !lock(&self.known).contains_key(&ip)
    }

    fn are_too_many(&self) -> bool {
        let mut failures = lock(&self.failures);
        failures.retain(|at| at + FAILURES_COUNT_FOR > now());
        failures.len() >= MOST_FAILURES
    }

    pub fn on(&self, ip: Ipv4Addr) -> Option<Trouble> {
        self.current(ip).map(|(_, trouble)| trouble)
    }

    pub fn rest(&self, ip: Ipv4Addr) -> Option<Duration> {
        self.current(ip).map(|(until, _)| Duration::from_secs(until.saturating_sub(now()).max(1)))
    }

    fn current(&self, ip: Ipv4Addr) -> Option<(u64, Trouble)> {
        let mut held = lock(&self.held);
        held.retain(|_, (until, _)| *until > now());
        held.get(&ip).cloned()
    }

    async fn save(&self) {
        let _turn = self.saving.lock().await;
        let held: serde_json::Map<String, Value> = lock(&self.held)
            .iter()
            .filter_map(|(ip, (until, trouble))| Some((ip.to_string(), json!({"until": until, "why": trouble.code()?}))))
            .collect();
        let known: serde_json::Map<String, Value> =
            lock(&self.known).iter().map(|(ip, at)| (ip.to_string(), json!(at))).collect();
        let stored =
            json!({"salt": self.salt, "mark": self.mark, "held": held, "failures": *lock(&self.failures), "known": known});
        self.store.write(NAME, stored.to_string().into_bytes()).await;
    }
}

async fn mark(account: Account, salt: String) -> String {
    let work = move || {
        let mut mark = [0; 2];
        let account = format!("{}\0{}", account.email, account.password);
        pbkdf2::pbkdf2_hmac::<Sha256>(account.as_bytes(), salt.as_bytes(), ROUNDS, &mut mark);
        STANDARD.encode(mark)
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

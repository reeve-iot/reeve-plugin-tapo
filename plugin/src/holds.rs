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

pub struct Holds {
    store: Arc<Store>,
    salt: String,
    mark: String,
    held: Mutex<BTreeMap<Ipv4Addr, (u64, Trouble)>>,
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
        Ok(Holds { store, salt, mark, held })
    }

    pub async fn put(&self, ip: Ipv4Addr, trouble: &Trouble) {
        let Some(time) = trouble.hold() else { return };
        lock(&self.held).insert(ip, (now() + time.as_secs(), trouble.clone()));
        if trouble.code().is_some() {
            self.save().await;
        }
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
        let held: serde_json::Map<String, Value> = lock(&self.held)
            .iter()
            .filter_map(|(ip, (until, trouble))| Some((ip.to_string(), json!({"until": until, "why": trouble.code()?}))))
            .collect();
        let stored = json!({"salt": self.salt, "mark": self.mark, "held": held});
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

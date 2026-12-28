use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use reeve_plugin::Result;
use serde_json::{Value, json};

use crate::lock;
use crate::store::{Store, now};

const NAME: &str = "served";
const DAY: u64 = 24 * 60 * 60;
const KEPT_DAYS: u64 = 30;

pub struct Memory {
    store: Arc<Store>,
    served: Mutex<BTreeMap<String, Served>>,
    saving: tokio::sync::Mutex<()>,
}

#[derive(Clone, Debug, PartialEq)]
struct Served {
    name: String,
    day: u64,
}

impl Memory {
    pub async fn load(store: Arc<Store>) -> Result<Memory> {
        let mut served = parse(&store.read(NAME).await?.unwrap_or_default());
        let oldest = today().saturating_sub(KEPT_DAYS);
        served.retain(|_, device| device.day >= oldest);
        Ok(Memory { store, served: Mutex::new(served), saving: tokio::sync::Mutex::default() })
    }

    pub fn remembered(&self) -> Vec<(String, String)> {
        lock(&self.served).iter().map(|(id, device)| (id.clone(), device.name.clone())).collect()
    }

    pub async fn remember(&self, sources: &[(String, String)]) {
        let _turn = self.saving.lock().await;
        let day = today();
        let bytes = {
            let mut served = lock(&self.served);
            let before = served.clone();
            served.extend(sources.iter().map(|(id, name)| (id.clone(), Served { name: name.clone(), day })));
            if *served == before {
                return;
            }
            write(&served)
        };
        self.store.write(NAME, bytes).await;
    }
}

fn parse(bytes: &[u8]) -> BTreeMap<String, Served> {
    let stored: Value = serde_json::from_slice(bytes).unwrap_or_default();
    let devices = stored.as_object().into_iter().flatten();
    devices
        .filter_map(|(id, device)| {
            let name = device["name"].as_str()?.to_owned();
            Some((id.clone(), Served { name, day: device["day"].as_u64()? }))
        })
        .collect()
}

fn write(served: &BTreeMap<String, Served>) -> Vec<u8> {
    let devices = served.iter().map(|(id, device)| (id.clone(), json!({"name": device.name, "day": device.day})));
    Value::Object(devices.collect()).to_string().into_bytes()
}

fn today() -> u64 {
    now() / DAY
}

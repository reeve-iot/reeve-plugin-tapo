use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use reeve_plugin::records::{KeyRequest, StorageHandleRequest, StoragePutRequest};
use reeve_plugin::{Host, Result, codes};
use serde_json::{Value, json};

use crate::lock;

const DAY: u64 = 24 * 60 * 60;
const KEPT_DAYS: u64 = 30;

pub struct Memory {
    host: Host,
    is_kept: AtomicBool,
    key: Mutex<String>,
    served: Mutex<BTreeMap<String, Served>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Served {
    name: String,
    day: u64,
}

impl Memory {
    pub fn new(host: Host) -> Memory {
        Memory { host, is_kept: AtomicBool::new(false), key: Mutex::default(), served: Mutex::default() }
    }

    pub async fn load(&self) {
        match self.read().await {
            Ok(bytes) => {
                self.is_kept.store(true, Ordering::SeqCst);
                let oldest = today().saturating_sub(KEPT_DAYS);
                let mut served = parse(&bytes);
                served.retain(|_, device| device.day >= oldest);
                *lock(&self.served) = served;
            }
            Err(error) if error.code() == Some(codes::PERMISSION_DENIED) => {}
            Err(error) => self.host.warning(format!("The devices served before cannot be read: {error}")),
        }
    }

    pub fn remembered(&self) -> Vec<(String, String)> {
        lock(&self.served).iter().map(|(id, device)| (id.clone(), device.name.clone())).collect()
    }

    pub async fn remember(&self, sources: &[(String, String)]) {
        let day = today();
        let text = {
            let mut served = lock(&self.served);
            let before = served.clone();
            served.extend(sources.iter().map(|(id, name)| (id.clone(), Served { name: name.clone(), day })));
            if *served == before || !self.is_kept.load(Ordering::SeqCst) {
                return;
            }
            write(&served)
        };
        let key = lock(&self.key).clone();
        if let Err(error) = self.host.storage_put_async(&StoragePutRequest::new(key, text)).await {
            self.host.warning(format!("The served devices cannot be stored: {error}"));
        }
    }

    async fn read(&self) -> Result<Vec<u8>> {
        let instance = self.host.host_info_async().await?.instance_id.map(|id| id.to_string()).unwrap_or_default();
        let key = format!("served/{instance}");
        lock(&self.key).clone_from(&key);
        let start = self.host.storage_read_open_async(&KeyRequest::new(key)).await?;
        let (mut bytes, mut is_whole) = (start.data.into_vec(), start.end || !start.found);
        while !is_whole {
            let Some(handle) = start.handle_id else { break };
            let part = self.host.storage_read_next_async(&StorageHandleRequest::new(handle)).await?;
            bytes.extend(part.data.into_vec());
            is_whole = part.end;
        }
        Ok(bytes)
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
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() / DAY)
}

use reeve_plugin::records::{KeyRequest, StorageHandleRequest, StoragePutRequest};
use reeve_plugin::{Host, Result};

pub struct Store {
    host: Host,
    instance: String,
}

impl Store {
    pub async fn open(host: Host) -> Result<Store> {
        let instance = host.host_info_async().await?.instance_id.map(|id| id.to_string()).unwrap_or_default();
        Ok(Store { host, instance })
    }

    pub async fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let start = self.host.storage_read_open_async(&KeyRequest::new(self.key(name))).await?;
        if !start.found {
            return Ok(None);
        }
        let (mut bytes, mut is_whole) = (start.data.into_vec(), start.end);
        while !is_whole {
            let Some(handle) = start.handle_id else { break };
            let part = self.host.storage_read_next_async(&StorageHandleRequest::new(handle)).await?;
            bytes.extend(part.data.into_vec());
            is_whole = part.end;
        }
        Ok(Some(bytes))
    }

    pub async fn write(&self, name: &str, bytes: Vec<u8>) -> bool {
        let outcome = self.host.storage_put_async(&StoragePutRequest::new(self.key(name), bytes)).await;
        if let Err(error) = &outcome {
            self.host.warning(format!("What the plugin remembers cannot be stored: {error}"));
        }
        outcome.is_ok()
    }

    fn key(&self, name: &str) -> String {
        format!("{name}/{}", self.instance)
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

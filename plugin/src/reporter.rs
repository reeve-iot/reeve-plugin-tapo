use std::collections::BTreeMap;
use std::sync::Mutex;

use reeve_plugin::records::{
    DeviceAvailabilityRequest, DeviceDiscoveredRequest, DeviceEventOccurredEvent, DeviceEventPayload, DeviceEventRequest,
    TypedDiscoveredDevice,
};
use reeve_plugin::{Host, Result};

use crate::devices::{self, DOUBLE_CLICK, RAW, SINGLE_CLICK};
use crate::lock;
use crate::reading::Reading;
use crate::session::{Press, PressKind};

pub struct Reporter {
    host: Host,
    known: Mutex<BTreeMap<String, Known>>,
}

#[derive(Default)]
struct Known {
    described: Option<TypedDiscoveredDevice>,
    is_offline: bool,
    was_refused: bool,
}

impl Reporter {
    pub fn new(host: Host) -> Reporter {
        Reporter { host, known: Mutex::default() }
    }

    pub fn warning(&self, line: impl AsRef<str>) {
        self.host.warning(line);
    }

    pub fn forget_descriptions(&self) {
        lock(&self.known).values_mut().for_each(|known| known.described = None);
    }

    pub async fn report(&self, reading: &Reading) -> bool {
        let outcome = self.deliver(reading).await;
        self.note(&reading.id, &reading.name, outcome)
    }

    pub async fn offline(&self, id: &str, name: &str) {
        if std::mem::replace(&mut lock(&self.known).entry(id.to_owned()).or_default().is_offline, true) {
            return;
        }
        let outcome = self.available(id, false).await;
        if !self.note(id, name, outcome) {
            lock(&self.known).entry(id.to_owned()).or_default().is_offline = false;
        }
    }

    pub async fn pressed(&self, press: &Press) {
        let (event_type, payload) = match press.kind {
            PressKind::Single => (SINGLE_CLICK, DeviceEventPayload::new().with_click_count(1)),
            PressKind::Double => (DOUBLE_CLICK, DeviceEventPayload::new().with_click_count(2)),
            PressKind::Rotation(degrees) => (RAW, DeviceEventPayload::new().with_raw(format!("rotation {degrees}"))),
        };
        let Ok(at) = reeve_plugin::jiff::Timestamp::from_second(press.seconds) else { return };
        let event = DeviceEventOccurredEvent::new(event_type, payload, at);
        let request = DeviceEventRequest::new(devices::source_id(&press.id), event);
        let outcome = self.host.device_event_async(&request).await;
        self.note(&press.id, &press.id, outcome);
    }

    async fn deliver(&self, reading: &Reading) -> Result<()> {
        if !reading.is_online {
            self.describe(reading).await?;
            self.offline(&reading.id, &reading.name).await;
            return Ok(());
        }
        self.describe(reading).await?;
        self.host.device_state_async(&devices::state(reading)).await?;
        if lock(&self.known).get(&reading.id).is_some_and(|known| known.is_offline) {
            self.available(&reading.id, true).await?;
            lock(&self.known).entry(reading.id.clone()).or_default().is_offline = false;
        }
        Ok(())
    }

    async fn describe(&self, reading: &Reading) -> Result<()> {
        let mut device = devices::describe(reading);
        {
            let known = lock(&self.known);
            if let Some(described) = known.get(&reading.id).and_then(|known| known.described.as_ref()) {
                devices::keep_measurements(&mut device, described);
                if device == *described {
                    return Ok(());
                }
            }
        }
        self.host.device_discovered_async(&DeviceDiscoveredRequest::new(device.clone())).await?;
        lock(&self.known).entry(reading.id.clone()).or_default().described = Some(device);
        Ok(())
    }

    async fn available(&self, id: &str, online: bool) -> Result<()> {
        self.host.device_availability_async(&DeviceAvailabilityRequest::new(devices::source_id(id), online)).await
    }

    fn note(&self, id: &str, name: &str, outcome: Result<()>) -> bool {
        let is_refused = outcome.is_err();
        let is_news =
            std::mem::replace(&mut lock(&self.known).entry(id.to_owned()).or_default().was_refused, is_refused) != is_refused;
        if let Err(error) = outcome
            && is_news
            && !self.host.is_cancelled()
        {
            self.host.warning(format!("{name}: Reeve did not take a report: {error}"));
        }
        !is_refused
    }
}

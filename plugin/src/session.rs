use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde_json::Value;
use tapo::requests::TemperatureUnitKE100;
use tapo::responses::S200Event;
use tapo::{
    ApiClient, DeviceType, Error, HandlerExt, HubHandler, PlugEnergyMonitoringHandler, PowerStripEnergyMonitoringHandler,
};

use crate::commands::Change;
use crate::config::Account;
use crate::reading::{self, Body, Meter, Reading};
use crate::trouble::Trouble;

const PAGE: usize = 10;
const MOST_PAGES: usize = 13;
const LOG_PAGE: u64 = 20;

#[cfg(not(test))]
const REQUEST_TIME: Duration = Duration::from_secs(10);
#[cfg(test)]
const REQUEST_TIME: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Single,
    Strip,
    Hub,
}

impl Kind {
    pub fn announced(family: &str, model: &str) -> Kind {
        let model = model.split('(').next().unwrap_or_default();
        match DeviceType::from_model(model) {
            DeviceType::PowerStrip | DeviceType::PowerStripEnergyMonitoring => Kind::Strip,
            _ if family == "SMART.TAPOHUB" => Kind::Hub,
            _ => Kind::Single,
        }
    }
}

enum Handler {
    Single(PlugEnergyMonitoringHandler),
    Strip(PowerStripEnergyMonitoringHandler),
    Hub(HubHandler),
}

pub struct Session {
    pub mac: String,
    pub name: String,
    handler: Handler,
    is_metered: bool,
    last_logs: BTreeMap<String, u64>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Session({})", self.mac)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Press {
    pub id: String,
    pub seconds: i64,
    pub kind: PressKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PressKind {
    Single,
    Double,
    Rotation(i16),
}

impl Session {
    pub async fn open(account: &Account, address: &str, announced: Kind) -> Result<Session, Trouble> {
        let handler = Handler::connect(account, address, announced).await?;
        let info = handler.info().await?;
        let components = handler.components().await?;
        let family = info["type"].as_str().unwrap_or_default();
        let actual = match components.contains("child_device") {
            true if family.contains("HUB") => Kind::Hub,
            true => Kind::Strip,
            false => Kind::Single,
        };
        let handler = if actual == handler.kind() { handler } else { Handler::connect(account, address, actual).await? };
        let mac = normalised_mac(&info).ok_or(Trouble::Damaged)?;
        let name = reading::name(&info);
        Ok(Session { mac, name, handler, is_metered: components.contains("energy_monitoring"), last_logs: BTreeMap::new() })
    }

    pub async fn renew(&mut self) -> Result<(), Trouble> {
        match &mut self.handler {
            Handler::Single(device) => device.refresh_session().await.map(drop)?,
            Handler::Strip(strip) => strip.refresh_session().await.map(drop)?,
            Handler::Hub(hub) => hub.refresh_session().await.map(drop)?,
        }
        Ok(())
    }

    pub async fn read(&self, with_meters: bool) -> Result<Vec<Reading>, Trouble> {
        let with_meters = with_meters && self.is_metered;
        match &self.handler {
            Handler::Single(device) => {
                let info = device.get_device_info_json().await?;
                let mut reading = self.checked(&info, Reading::of_device(&self.mac, &info))?;
                if with_meters && let Body::Outlet { meter, .. } = &mut reading.body {
                    *meter = meter_of(device.get_energy_meter_data().await, device.get_energy_usage().await)?;
                }
                Ok(vec![reading])
            }
            Handler::Strip(strip) => {
                let info = strip.get_device_info_json().await?;
                let list = strip.get_child_device_list_json().await?;
                let children = list["child_device_list"].as_array().map(Vec::as_slice).unwrap_or_default();
                let mut reading = self.checked(&info, Reading::of_strip(&self.mac, &info, children))?;
                if with_meters && let Body::Outlet { sockets, meter } = &mut reading.body {
                    for socket in sockets.iter_mut() {
                        let plug = strip.plug_unchecked(socket.wire_id.clone().unwrap_or_default());
                        socket.meter = meter_of(plug.get_energy_meter_data().await, plug.get_energy_usage().await)?;
                    }
                    *meter = Meter::sum(sockets.iter().map(|socket| &socket.meter));
                }
                Ok(vec![reading])
            }
            Handler::Hub(hub) => {
                let mut children = Vec::new();
                for page in 0..MOST_PAGES {
                    let list = hub.get_child_device_list_json((page * PAGE) as u64).await?;
                    let part = list["child_device_list"].as_array().cloned().unwrap_or_default();
                    let is_last = part.len() < PAGE;
                    children.extend(part);
                    if is_last {
                        break;
                    }
                }
                Ok(children.iter().filter_map(Reading::of_hub_child).collect())
            }
        }
    }

    pub async fn presses(&mut self, readings: &[Reading]) -> Vec<Press> {
        let Handler::Hub(hub) = &self.handler else { return Vec::new() };
        let mut presses = Vec::new();
        for button in readings.iter().filter(|reading| reading.is_online && matches!(reading.body, Body::Button { .. })) {
            let page = match unless_refused(hub.s200_unchecked(button.wire_id.clone()).get_trigger_logs(LOG_PAGE, 0).await) {
                Ok(Some(page)) => page,
                Ok(None) => continue,
                Err(_) => break,
            };
            let newest = page.logs.iter().map(|log| log.id).max().unwrap_or(0);
            let last = self.last_logs.insert(button.id.clone(), newest);
            let mut fresh: Vec<_> = page.logs.into_iter().filter(|log| last.is_some_and(|last| log.id > last)).collect();
            fresh.sort_by_key(|log| log.id);
            presses.extend(fresh.into_iter().filter_map(|log| {
                let kind = match log.event {
                    S200Event::SingleClick => PressKind::Single,
                    S200Event::DoubleClick => PressKind::Double,
                    S200Event::Rotation { params } => PressKind::Rotation(params.rotation_degrees),
                    S200Event::LowBattery => return None,
                };
                Some(Press { id: button.id.clone(), seconds: log.triggered_at.timestamp(), kind })
            }));
        }
        presses
    }

    pub async fn send(&self, change: &Change, reading: &Reading) -> Result<(), (usize, Trouble)> {
        match (&self.handler, change) {
            (Handler::Strip(strip), Change::Sockets(wanted)) => {
                let Body::Outlet { sockets, .. } = &reading.body else { return Err((0, Trouble::Damaged)) };
                for (done, (number, on)) in wanted.iter().enumerate() {
                    let socket = sockets.iter().find(|socket| socket.number == *number);
                    let id = socket.and_then(|socket| socket.wire_id.clone()).ok_or((done, Trouble::Damaged))?;
                    let plug = strip.plug_unchecked(id);
                    let sent = if *on { plug.on().await } else { plug.off().await };
                    sent.map_err(|error| (done, error.into()))?;
                }
                Ok(())
            }
            (Handler::Single(device), change) => {
                let on = match change {
                    Change::Sockets(wanted) => wanted.values().all(|on| *on),
                    Change::Switch(on) => *on,
                    Change::Light(shade) => {
                        let sent = device.get_client().await.set_device_info(shade.to_wire()).await;
                        return sent.map_err(|error| (0, error.into()));
                    }
                    Change::Radiator { .. } => return Err((0, Trouble::Damaged)),
                };
                let sent = if on { device.on().await } else { device.off().await };
                sent.map_err(|error| (0, error.into()))
            }
            (Handler::Hub(hub), Change::Switch(on)) => {
                let switch = hub.s210_unchecked(reading.wire_id.clone());
                let sent = if *on { switch.on().await } else { switch.off().await };
                sent.map_err(|error| (0, error.into()))
            }
            (Handler::Hub(hub), Change::Radiator { target, heats }) => {
                let valve = hub.ke100_unchecked(reading.wire_id.clone());
                let mut done = 0;
                if let Some(heats) = heats {
                    valve.set_frost_protection(!heats).await.map_err(|error| (0, error.into()))?;
                    done += 1;
                }
                if let Some(target) = target {
                    let sent = valve.set_target_temperature(*target, TemperatureUnitKE100::Celsius).await;
                    sent.map_err(|error| (done, error.into()))?;
                }
                Ok(())
            }
            _ => Err((0, Trouble::Damaged)),
        }
    }

    fn checked(&self, info: &Value, reading: Option<Reading>) -> Result<Reading, Trouble> {
        reading.filter(|_| normalised_mac(info).as_deref() == Some(&self.mac)).ok_or(Trouble::Damaged)
    }
}

impl Handler {
    async fn connect(account: &Account, address: &str, kind: Kind) -> Result<Handler, Error> {
        let client = ApiClient::new(&account.email, &account.password).with_timeout(REQUEST_TIME);
        Ok(match kind {
            Kind::Single => Handler::Single(client.p110(address).await?),
            Kind::Strip => Handler::Strip(client.p304(address).await?),
            Kind::Hub => Handler::Hub(client.h100(address).await?),
        })
    }

    fn kind(&self) -> Kind {
        match self {
            Handler::Single(_) => Kind::Single,
            Handler::Strip(_) => Kind::Strip,
            Handler::Hub(_) => Kind::Hub,
        }
    }

    async fn info(&self) -> Result<Value, Error> {
        match self {
            Handler::Single(device) => device.get_device_info_json().await,
            Handler::Strip(strip) => strip.get_device_info_json().await,
            Handler::Hub(hub) => hub.get_device_info_json().await,
        }
    }

    async fn components(&self) -> Result<BTreeSet<String>, Error> {
        let components = match self {
            Handler::Single(device) => device.get_component_list().await?,
            Handler::Strip(strip) => strip.get_component_list().await?,
            Handler::Hub(hub) => hub.get_component_list().await?,
        };
        Ok(components.into_iter().map(|component| component.id).collect())
    }
}

fn normalised_mac(info: &Value) -> Option<String> {
    let mac: String = info["mac"].as_str()?.chars().filter(char::is_ascii_hexdigit).collect();
    (mac.len() == 12).then(|| mac.to_ascii_lowercase())
}

fn meter_of(
    now: Result<tapo::responses::EnergyMeterDataResult, Error>,
    usage: Result<tapo::responses::EnergyUsageResult, Error>,
) -> Result<Option<Meter>, Trouble> {
    let (now, usage) = (unless_refused(now)?, unless_refused(usage)?);
    let thousandths = |number: u64| number as f64 / 1000.0;
    let meter = Meter {
        watts: now
            .as_ref()
            .map(|now| now.power_mw)
            .or_else(|| usage.as_ref().and_then(|usage| usage.current_power))
            .map(thousandths),
        volts: now.as_ref().map(|now| thousandths(now.voltage_mv)),
        amperes: now.as_ref().map(|now| thousandths(now.current_ma)),
        watt_hours: usage.as_ref().map(|usage| usage.today_energy as f64),
    };
    Ok((meter != Meter::default()).then_some(meter))
}

fn unless_refused<T>(answer: Result<T, Error>) -> Result<Option<T>, Trouble> {
    match answer.map_err(Trouble::from) {
        Ok(answer) => Ok(Some(answer)),
        Err(Trouble::Refused(_) | Trouble::Damaged) => Ok(None),
        Err(trouble) => Err(trouble),
    }
}

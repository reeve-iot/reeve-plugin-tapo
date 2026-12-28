use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde_json::Value;
use tapo::requests::TemperatureUnitKE100;
use tapo::responses::{S200Event, TriggerLog};
use tapo::{
    ApiClient, DeviceType, Error, HandlerExt, HubHandler, PlugEnergyMonitoringHandler, PowerStripEnergyMonitoringHandler,
    TapoResponseError,
};

use crate::commands::Change;
use crate::config::Account;
use crate::gate::{Fault, Gate};
use crate::holds::Permit;
use crate::reading::{self, Body, Meter, Reading};
use crate::search::{Found, foreign};
use crate::trouble::Trouble;

const NO_CODE: &str = "missing field `error_code`";
const PAGE: usize = 10;
const MOST_PAGES: usize = 13;
const MOST_SOCKETS: usize = 10;
const MOST_BEHIND_A_HUB: usize = 64;
const LOG_PAGE: usize = 20;
const MOST_LOG_PAGES: usize = 10;
const MOST_UNREADABLE: u64 = 32;
const EMPTY_LOOKS_THAT_COUNT: u32 = 3;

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
    gate: Gate,
    handler: Handler,
    is_metered: bool,
    logs_seen: BTreeMap<String, Seen>,
}

#[derive(Clone, Copy, Debug)]
enum Seen {
    Empty(u32),
    Unreadable,
    UpTo(Last),
}

#[derive(Clone, Copy, Debug, Default)]
struct Last {
    seconds: i64,
    id: u64,
    latest: i64,
    ends_unreadable: bool,
}

#[derive(Debug, Default)]
pub struct Presses {
    pub presses: Vec<Press>,
    pub missed_of: Vec<String>,
    pub set_back_of: Vec<String>,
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
    pub async fn open(account: &Account, found: &Found, permit: Permit) -> Result<Session, Trouble> {
        let (holds, ip) = (permit.holds.clone(), permit.ip);
        let gate = Gate::open(found.address, permit).await.map_err(|_| Trouble::Unknown)?;
        let handler = login(&gate, Handler::connect(account, &gate, found.kind)).await?;
        let info = match handler.info().await {
            Err(error) if speaks_another_language(&error) && !holds.knows(ip) => {
                holds.clear(ip).await;
                return Err(Trouble::OtherPlugin);
            }
            info => info?,
        };
        let family = info["type"].as_str().unwrap_or_default();
        if let Some(foreign) = foreign(family, info["model"].as_str().unwrap_or_default()) {
            holds.clear(ip).await;
            return Err(foreign);
        }
        holds.welcome(ip).await;
        let components = handler.components().await?;
        let actual = match components.contains("child_device") {
            true if family.contains("HUB") => Kind::Hub,
            true => Kind::Strip,
            false => Kind::Single,
        };
        let handler = match actual == handler.kind() {
            true => handler,
            false => login(&gate, Handler::connect(account, &gate, actual)).await?,
        };
        let mac = normalised_mac(&info).ok_or(Trouble::Damaged)?;
        let name = reading::name(&info);
        let is_metered = components.contains("energy_monitoring");
        Ok(Session { mac, name, gate, handler, is_metered, logs_seen: BTreeMap::new() })
    }

    pub fn forwarded(&self) -> Option<usize> {
        Some(self.gate.forwarded())
    }

    pub async fn renew(&mut self) -> Result<(), Trouble> {
        let handler = &mut self.handler;
        login(&self.gate, async {
            match handler {
                Handler::Single(device) => device.refresh_session().await.map(drop),
                Handler::Strip(strip) => strip.refresh_session().await.map(drop),
                Handler::Hub(hub) => hub.refresh_session().await.map(drop),
            }
        })
        .await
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
                let claimed = list["sum"].as_u64().and_then(|sum| usize::try_from(sum).ok()).unwrap_or(0);
                Trouble::unless_more_than(MOST_SOCKETS, children.len().max(claimed))?;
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
                    Trouble::unless_more_than(MOST_BEHIND_A_HUB, children.len())?;
                    if is_last {
                        break;
                    }
                }
                Ok(children.iter().filter_map(Reading::of_hub_child).collect())
            }
        }
    }

    pub async fn presses(&mut self, readings: &[Reading]) -> Presses {
        let mut found = Presses::default();
        let Handler::Hub(hub) = &self.handler else { return found };
        for button in readings.iter().filter(|reading| reading.is_online && matches!(reading.body, Body::Button { .. })) {
            let log = Log { hub, wire_id: &button.wire_id };
            let seen = self.logs_seen.get(&button.id).copied();
            let Ok(news) = log.read_after(seen).await else { break };
            self.logs_seen.insert(button.id.clone(), news.seen);
            if news.is_set_back {
                found.set_back_of.push(button.name.clone());
            }
            if news.is_cut_off {
                found.missed_of.push(button.name.clone());
            }
            found.presses.extend(news.entries.into_iter().filter_map(|entry| {
                let kind = match entry.event {
                    S200Event::SingleClick => PressKind::Single,
                    S200Event::DoubleClick => PressKind::Double,
                    S200Event::Rotation { params } => PressKind::Rotation(params.rotation_degrees),
                    S200Event::LowBattery => return None,
                };
                Some(Press { id: button.id.clone(), seconds: entry.triggered_at.timestamp(), kind })
            }));
        }
        found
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

struct Log<'a> {
    hub: &'a HubHandler,
    wire_id: &'a str,
}

type Entry = TriggerLog<S200Event>;

struct News {
    entries: Vec<Entry>,
    seen: Seen,
    is_cut_off: bool,
    is_set_back: bool,
}

impl Log<'_> {
    async fn read_after(&self, seen: Option<Seen>) -> Result<News, Trouble> {
        if let Some(Seen::UpTo(last)) = seen {
            return self.newer_than(last).await;
        }
        let newest = self.page(1, 0).await?.map(|page| page.into_iter().next());
        let (seen, entries) = match (newest, seen) {
            (None, _) => (Seen::Unreadable, Vec::new()),
            (Some(None), Some(Seen::Empty(looks))) => (Seen::Empty(looks.saturating_add(1)), Vec::new()),
            (Some(None), _) => (Seen::Empty(1), Vec::new()),
            (Some(Some(_)), Some(Seen::Empty(looks))) if looks >= EMPTY_LOOKS_THAT_COUNT => {
                return self.newer_than(Last::default()).await;
            }
            (Some(Some(newest)), Some(Seen::Unreadable)) => (up_to(&newest), self.above_the_unreadable().await?),
            (Some(Some(newest)), _) => (up_to(&newest), Vec::new()),
        };
        Ok(News { entries, seen, is_cut_off: false, is_set_back: false })
    }

    async fn above_the_unreadable(&self) -> Result<Vec<Entry>, Trouble> {
        let mut entries = Vec::new();
        for size in 1..=LOG_PAGE {
            match self.page(size, 0).await? {
                Some(page) if page.len() == size => entries = page,
                Some(_) => break,
                None => {
                    entries.sort_by_key(place);
                    return Ok(entries);
                }
            }
        }
        Ok(Vec::new())
    }

    async fn newer_than(&self, mut last: Last) -> Result<News, Trouble> {
        let mut entries: Vec<Entry> = Vec::new();
        let mut is_cut_off = true;
        let mut start = 0;
        let mut page = self.page(LOG_PAGE, start).await?;
        let goes_on = self.goes_on_after(last, page.as_deref().unwrap_or_default()).await?;
        for number in 0..MOST_LOG_PAGES {
            if number > 0 {
                page = self.page(LOG_PAGE, start).await?;
            }
            let (part, is_last) = match page.take() {
                Some(part) => {
                    let is_last = part.len() < LOG_PAGE;
                    (part, is_last)
                }
                None => (self.one_by_one(start, &mut last).await?, false),
            };
            let is_fresh = |entry: &Entry| if goes_on { entry.id > last.id } else { place(entry) > (last.latest, last.id) };
            let reaches_the_known = part.is_empty() || !part.iter().all(is_fresh);
            start = part.last().map_or(0, |entry| entry.id.saturating_sub(1));
            entries.extend(part.into_iter().filter(is_fresh));
            if is_last || reaches_the_known || start == 0 {
                is_cut_off = false;
                break;
            }
        }
        entries.sort_by_key(|entry| if goes_on { (0, entry.id) } else { place(entry) });
        entries.dedup_by_key(|entry| entry.id);
        let is_set_back = goes_on && entries.iter().any(|entry| entry.triggered_at.timestamp() < last.seconds);
        if let Some(newest) = entries.last() {
            let latest = entries.iter().map(|entry| entry.triggered_at.timestamp()).max().unwrap_or_default().max(last.latest);
            last = Last { seconds: newest.triggered_at.timestamp(), id: newest.id, latest, ..last };
        }
        Ok(News { entries, seen: Seen::UpTo(last), is_cut_off, is_set_back })
    }

    async fn goes_on_after(&self, last: Last, newest: &[Entry]) -> Result<bool, Trouble> {
        let is_the_last = |entry: &Entry| (entry.id, entry.triggered_at.timestamp()) == (last.id, last.seconds);
        if last.id == 0 || newest.iter().any(is_the_last) {
            return Ok(last.id > 0);
        }
        Ok(self.page(1, last.id).await?.is_some_and(|page| page.iter().any(is_the_last)))
    }

    async fn one_by_one(&self, start: u64, last: &mut Last) -> Result<Vec<Entry>, Trouble> {
        let mut entries: Vec<Entry> = Vec::new();
        let mut start = start;
        if start == 0 {
            let newest = self.page(1, 0).await?;
            let was_unreadable = std::mem::replace(&mut last.ends_unreadable, newest.is_none());
            match newest {
                Some(newest) => entries.extend(newest),
                None if was_unreadable || last.id == 0 => return Ok(entries),
                None => {}
            }
            start = entries.first().map_or(last.id + MOST_UNREADABLE, |entry| entry.id.saturating_sub(1));
        }
        let mut unreadable = 0;
        while start > last.id && unreadable < MOST_UNREADABLE && entries.len() < LOG_PAGE {
            match self.page(1, start).await?.map(|page| page.into_iter().next()) {
                Some(Some(entry)) => {
                    start = entry.id.saturating_sub(1);
                    entries.push(entry);
                }
                Some(None) => break,
                None => {
                    start -= 1;
                    unreadable += 1;
                }
            }
        }
        Ok(entries)
    }

    async fn page(&self, size: usize, start: u64) -> Result<Option<Vec<Entry>>, Trouble> {
        let page = self.hub.s200_unchecked(self.wire_id.to_owned()).get_trigger_logs(size as u64, start).await;
        Ok(unless_refused(page)?.map(|page| page.logs))
    }
}

fn place(entry: &Entry) -> (i64, u64) {
    (entry.triggered_at.timestamp(), entry.id)
}

fn up_to(entry: &Entry) -> Seen {
    let seconds = entry.triggered_at.timestamp();
    Seen::UpTo(Last { seconds, id: entry.id, latest: seconds, ends_unreadable: false })
}

impl Handler {
    async fn connect(account: &Account, gate: &Gate, kind: Kind) -> Result<Handler, Error> {
        let address = gate.address().to_string();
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

fn speaks_another_language(error: &Error) -> bool {
    match error {
        Error::Tapo(TapoResponseError::DeviceError { kind, .. }) => *kind == "UNKNOWN_METHOD",
        Error::Serde(error) => error.is_data() && error.to_string().starts_with(NO_CODE),
        _ => false,
    }
}

fn told_by(gate: &Gate, trouble: Trouble) -> Trouble {
    match (trouble, gate.last_fault()) {
        (_, Some(Fault::NoPermit)) => Trouble::NotStored,
        (Trouble::Unreachable | Trouble::Damaged | Trouble::Unknown, Some(Fault::NoAnswer)) => Trouble::Unreachable,
        (Trouble::Unreachable | Trouble::Damaged | Trouble::Unknown, Some(Fault::UnusableAnswer)) => Trouble::Damaged,
        (trouble, _) => trouble,
    }
}

async fn login<T>(gate: &Gate, work: impl Future<Output = Result<T, Error>>) -> Result<T, Trouble> {
    gate.expect_a_login();
    work.await.map_err(|error| match told_by(gate, Trouble::from(error)) {
        Trouble::NotStored => Trouble::NotStored,
        _ if gate.has_lost_an_answer_to_a_proof() => Trouble::LoginCut,
        trouble if trouble.hold().is_none() && gate.has_sent_a_proof() => Trouble::LoginFailed,
        trouble => trouble,
    })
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

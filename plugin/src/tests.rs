use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reeve_plugin::harness::{Harness, Instance};
use reeve_plugin::records::ConnectionHeldResponse;
use reeve_plugin::{Error, Result, codes};
use serde_json::{Value, json};
use tapo_simulator::{Login, Model, Obedience, Options, Simulator};

use crate::{leave_the_proxies_behind, tapo};

const EMAIL: &str = "Owner@example.com";
const PASSWORD: &str = "correct horse";
const PATIENCE: Duration = Duration::from_secs(20);
const MAC: &str = "5C-62-8B-01-02-03";
const ID: &str = "tapo-5c628b010203";

fn plugin() -> Harness {
    plugin_that_may_connect(Arc::new(AtomicBool::new(true)))
}

type Stored = Arc<Mutex<BTreeMap<String, String>>>;

fn plugin_that_may_connect(may: Arc<AtomicBool>) -> Harness {
    plugin_that_remembers(may, Stored::default())
}

fn plugin_that_remembers(may: Arc<AtomicBool>, stored: Stored) -> Harness {
    let harness = Harness::new(tapo());
    for operation in ["connection.acquire", "connection.is_owned"] {
        let may = may.clone();
        harness.answer(operation, move |_: Value| Ok(ConnectionHeldResponse::new(may.load(Ordering::SeqCst))));
    }
    harness.answer("host.info", |(): ()| {
        Ok(json!({
            "scope": "Instance", "replicaId": "a", "isMultiReplica": true, "grantedPermissions": [], "allDeviceTypes": false,
            "deviceTypes": [], "services": [], "instanceId": "00000000-0000-0000-0000-000000000001",
        }))
    });
    let kept = stored.clone();
    harness.answer("storage.read.open", move |request: Value| {
        let kept = kept.lock().unwrap().get(request["key"].as_str().unwrap()).cloned();
        Ok(json!({"found": kept.is_some(), "data": kept.unwrap_or_default(), "end": true}))
    });
    harness.answer("storage.put", move |request: Value| {
        let text = |name: &str| request[name].as_str().unwrap().to_owned();
        stored.lock().unwrap().insert(text("key"), text("data"));
        Ok(json!(null))
    });
    harness
}

fn address() -> Ipv4Addr {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let [_, _, high, low] = std::process::id().to_be_bytes();
    Ipv4Addr::new(127, high | 0x80, low, NEXT.fetch_add(1, Ordering::Relaxed))
}

fn simulate(model: Model) -> Simulator {
    simulate_with(model, |_| {})
}

fn simulate_with(model: Model, adjust: impl FnOnce(&mut Options)) -> Simulator {
    let mut options = Options {
        model,
        login: Login::Tpap,
        username: EMAIL.into(),
        password: PASSWORD.into(),
        nickname: "Desk".into(),
        mac: MAC.into(),
        address: address(),
        port: 0,
        answers_discovery: true,
    };
    adjust(&mut options);
    Simulator::start(options).unwrap()
}

fn configured(devices: &[&Simulator]) -> Value {
    let addresses: Vec<String> = devices.iter().map(|device| device.address().to_string()).collect();
    json!({"email": EMAIL, "password": PASSWORD, "discovery": "listed", "addresses": addresses.join(","), "pollSeconds": "2"})
}

fn configured_slowly(device: &Simulator) -> Value {
    let mut fields = configured(&[device]);
    fields["pollSeconds"] = json!("3600");
    fields
}

fn wait(harness: &Harness, operation: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        if let Some(found) = harness.asked::<Value>(operation).into_iter().rev().find(&wanted) {
            return found;
        }
        assert!(start.elapsed() < PATIENCE, "{operation}: {:?}\n{:?}", harness.asked::<Value>(operation), harness.log());
        std::thread::yield_now();
    }
}

fn description(harness: &Harness, id: &str) -> Value {
    wait(harness, "device.discovered", |request| request["device"]["sourceId"] == id)["device"].clone()
}

fn state(harness: &Harness, id: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    wait(harness, "device.state", |request| request["sourceId"] == id && wanted(&request["state"]))["state"].clone()
}

fn availability(harness: &Harness, id: &str, online: bool) {
    wait(harness, "device.availability", |request| request["sourceId"] == id && request["online"] == online);
}

fn poll(instance: &Instance) {
    instance.call::<_, ()>("input.resync", &()).unwrap();
}

fn command(instance: &Instance, id: &str, kind: &str, values: Value) -> Result<()> {
    instance.call("input.command", &json!({"sourceId": id, "command": {"deviceType": kind, "values": values}}))
}

fn toggle(key: &str, on: bool) -> Value {
    json!([{"key": key, "kind": "Toggle", "boolValue": on}])
}

fn switch_socket(instance: &Instance, on: bool) -> Result<()> {
    command(instance, ID, "Outlet", toggle("outlet.channels[1].isOn", on))
}

fn number(key: &str, number: f64) -> Value {
    json!([{"key": key, "kind": "Number", "numberValue": number}])
}

fn health(instance: &Instance) -> (String, String) {
    let report: Value = instance.call("health.get", &()).unwrap();
    let text = |name: &str| report[name].as_str().unwrap_or_default().to_owned();
    (text("status"), text("message"))
}

fn wait_health(instance: &Instance, wanted: &str) -> (String, String) {
    let start = Instant::now();
    loop {
        let (status, message) = health(instance);
        if message.contains(wanted) {
            return (status, message);
        }
        assert!(start.elapsed() < PATIENCE, "{wanted}: {status}: {message}");
        std::thread::yield_now();
    }
}

fn wait_until(what: &str, is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::yield_now();
    }
}

fn sets(device: &Simulator) -> usize {
    device.requests().iter().filter(|request| request.contains("set_device_info")).count()
}

fn searches(harness: &Harness, instance: &Instance, device: &Simulator, count: usize) {
    let _ = harness;
    for _ in 0..count {
        let seen = device.queries();
        poll(instance);
        wait_until("another search reaches the device", || device.queries() > seen);
    }
}

fn refusal(outcome: Result<()>) -> Error {
    outcome.expect_err("the command fails")
}

#[test]
fn a_plug_is_found_described_and_switched_over_either_login() {
    for login in [Login::Tpap, Login::Klap] {
        let device = simulate_with(Model::Plug, |options| options.login = login);
        let harness = plugin();
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();

        let described = description(&harness, ID);
        assert_eq!((&described["deviceKind"], &described["friendlyName"]), (&json!("outlet"), &json!("Desk")));
        assert_eq!(state(&harness, ID, |_| true)["channels"][0]["isOn"], false);

        switch_socket(&instance, true).unwrap();

        assert_eq!(device.face().info["device_on"], true);
        state(&harness, ID, |state| state["channels"][0]["isOn"] == true);
        assert_eq!(wait_health(&instance, "device"), ("Healthy".into(), "1 device.".into()));
        instance.stop().unwrap();
    }
}

#[test]
fn a_change_at_the_device_is_reported() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |state| state["channels"][0]["isOn"] == false);

    device.face().info["device_on"] = json!(true);

    state(&harness, ID, |state| state["channels"][0]["isOn"] == true);
}

#[test]
fn a_meter_is_read_in_canonical_units() {
    let device = simulate(Model::MeteredPlug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    let power = state(&harness, ID, |_| true)["power"].clone();
    assert_eq!(power, json!({"power": 98.5, "voltage": 230.4, "current": 0.435, "energy": 512.0}));
    let described = description(&harness, ID);
    assert_eq!((&described["powerWatts"]["unit"], &described["energyKWh"]["unit"]), (&json!("W"), &json!("Wh")));
}

#[test]
fn only_the_named_socket_of_a_strip_switches_and_the_strip_sums_its_meters() {
    let device = simulate(Model::PowerStrip);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    let first = state(&harness, ID, |_| true);
    assert_eq!(first["channels"][2]["power"]["power"], 98.5);
    assert_eq!((&first["power"]["power"], &first["power"]["voltage"]), (&json!(394.0), &json!(230.4)));

    command(&instance, ID, "Outlet", toggle("outlet.channels[3].isOn", true)).unwrap();

    let on: Vec<bool> = device.face().children.iter().map(|socket| socket["device_on"] == true).collect();
    assert_eq!(on, [false, false, true, false]);
    let refused = refusal(command(&instance, ID, "Outlet", toggle("outlet.channels[5].isOn", true)));
    assert_eq!(refused.code(), Some(codes::NOT_SUPPORTED));
}

#[test]
fn a_wall_switch_and_a_dimmer_are_a_switch_and_a_light() {
    let wall = simulate(Model::WallSwitch);
    let dimmer = simulate_with(Model::Dimmer, |options| options.mac = "5C-62-8B-01-02-04".into());
    let harness = plugin();
    let instance = harness.create(configured(&[&wall, &dimmer]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    state(&harness, "tapo-5c628b010204", |state| state["brightness"] == 50);

    command(&instance, ID, "Switch", toggle("switch.channels[1].isOn", true)).unwrap();
    command(&instance, "tapo-5c628b010204", "Light", number("light.brightness", 0.2)).unwrap();

    assert_eq!(wall.face().info["device_on"], true);
    let info = dimmer.face().info.clone();
    assert_eq!((&info["device_on"], &info["brightness"]), (&json!(true), &json!(1)));
}

#[test]
fn colour_and_white_replace_each_other() {
    let device = simulate(Model::Bulb);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    let first = state(&harness, ID, |_| true);
    assert_eq!((&first["colorTemperature"], &first["color"]), (&json!(2700), &Value::Null));

    let blue = json!([{"key": "light.color", "kind": "Color", "colorValue": {"red": 0, "green": 0, "blue": 255}}]);
    command(&instance, ID, "Light", blue).unwrap();
    let shown = state(&harness, ID, |state| state["color"]["blue"] == 255);
    assert_eq!((&shown["isOn"], &shown["colorTemperature"]), (&json!(true), &Value::Null));

    command(&instance, ID, "Light", number("light.colorTemperature", 9999.0)).unwrap();
    let shown = state(&harness, ID, |state| state["colorTemperature"] == 6500);
    assert_eq!(shown["color"], Value::Null);
}

#[test]
fn a_command_with_one_unusable_value_sends_nothing() {
    let device = simulate(Model::WhiteBulb);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);

    let values = json!([
        {"key": "light.brightness", "kind": "Number", "numberValue": 20},
        {"key": "light.colorTemperature", "kind": "Number", "numberValue": 3000},
    ]);
    assert_eq!(refusal(command(&instance, ID, "Light", values)).code(), Some(codes::NOT_SUPPORTED));
    assert_eq!(refusal(command(&instance, ID, "Light", json!([]))).code(), Some(codes::INVALID_ARGUMENT));

    assert_eq!(sets(&device), 0);
}

const MOTION: &str = "tapo-802e000000000000000000000000000000000001";
const DOOR: &str = "tapo-802e000000000000000000000000000000000002";
const LEAK: &str = "tapo-802e000000000000000000000000000000000003";
const CELLAR: &str = "tapo-802e000000000000000000000000000000000004";
const RADIATOR: &str = "tapo-802e000000000000000000000000000000000005";
const BUTTON: &str = "tapo-802e000000000000000000000000000000000006";
const CEILING: &str = "tapo-802e000000000000000000000000000000000007";

#[test]
fn the_sensors_of_a_hub_are_devices_of_their_own() {
    let hub = simulate(Model::Hub);
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    assert_eq!(description(&harness, DOOR)["friendlyName"], "Front door");
    let cellar = state(&harness, CELLAR, |_| true);
    assert_eq!(
        (&cellar["temperature"], &cellar["humidity"], &cellar["batteryLevel"]),
        (&json!(18.4), &json!(61.0), &json!(80.0))
    );
    assert_eq!(state(&harness, LEAK, |_| true)["leakDetected"], false);

    hub.face().child("Front door")["open"] = json!(true);
    hub.face().child("Hall motion")["detected"] = json!(true);
    hub.face().child("Washing machine")["water_leak_status"] = json!("water_leak");
    hub.face().child("Cellar")["at_low_battery"] = json!(true);

    state(&harness, DOOR, |state| state["contactOpen"] == true);
    state(&harness, MOTION, |state| state["motionDetected"] == true);
    state(&harness, LEAK, |state| state["leakDetected"] == true);
    state(&harness, CELLAR, |state| state["batteryLow"] == true);
}

#[test]
fn a_radiator_valve_and_a_switch_behind_a_hub_take_commands() {
    let hub = simulate(Model::Hub);
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    let valve = state(&harness, RADIATOR, |_| true);
    assert_eq!(
        (&valve["targetTemperature"], &valve["mode"], &valve["runningState"]),
        (&json!(21.0), &json!("heat"), &json!("heat"))
    );

    command(&instance, RADIATOR, "Climate", number("climate.targetTemperature", 18.0)).unwrap();
    let off = json!([{"key": "climate.mode", "kind": "Enum", "tokenValue": "system_off"}]);
    command(&instance, RADIATOR, "Climate", off).unwrap();
    command(&instance, CEILING, "Switch", toggle("switch.channels[1].isOn", true)).unwrap();

    assert_eq!(hub.face().child("Radiator")["target_temp"], 18);
    state(&harness, RADIATOR, |state| state["mode"] == "system_off" && state["targetTemperature"] == 18.0);
    assert_eq!(hub.face().child("Ceiling light")["device_on"], true);
}

#[test]
fn only_presses_after_the_start_become_events() {
    let hub = simulate(Model::Hub);
    let press = |id: u64, event: &str| json!({"id": id, "timestamp": 1_800_000_000 + id, "eventId": "x", "event": event});
    hub.face().logs.push(press(7, "singleClick"));
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    state(&harness, BUTTON, |_| true);
    wait_until("the log is read", || hub.requests().iter().any(|request| request.contains("get_trigger_logs")));

    hub.face().logs.extend([press(8, "doubleClick"), press(9, "singleClick")]);

    let last = wait(&harness, "device.event", |request| request["event"]["eventType"] == "button.singleClick");
    assert_eq!((&last["sourceId"], &last["event"]["occurredAtUtc"]), (&json!(BUTTON), &json!("2027-01-15T08:00:09Z")));
    let types: Vec<Value> =
        harness.asked::<Value>("device.event").iter().map(|request| request["event"]["eventType"].clone()).collect();
    assert_eq!(types, ["button.doubleClick", "button.singleClick"]);
}

#[test]
fn a_sensor_out_of_reach_of_its_hub_is_offline_alone() {
    let hub = simulate(Model::Hub);
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    state(&harness, CEILING, |_| true);

    hub.face().child("Ceiling light")["status"] = json!("offline");

    availability(&harness, CEILING, false);
    let refused = refusal(command(&instance, CEILING, "Switch", toggle("switch.channels[1].isOn", true)));
    assert!(refused.message().contains("not sent"), "{refused}");
    hub.face().child("Ceiling light")["status"] = json!("online");
    availability(&harness, CEILING, true);
    assert!(!harness.asked::<Value>("device.availability").iter().any(|request| request["sourceId"] != CEILING));
}

#[test]
fn a_wrong_password_is_named_and_not_tried_again() {
    for (login, attempts) in [(Login::Tpap, 1), (Login::Klap, 1)] {
        let device = simulate_with(Model::Plug, |options| {
            options.login = login;
            options.password = "another".into();
        });
        let harness = plugin();
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        let (status, message) = wait_health(&instance, "rejected the TP-Link account");
        assert_eq!(status, "Degraded");
        assert!(message.contains(&device.address().to_string()), "{message}");

        searches(&harness, &instance, &device, 3);

        assert_eq!(device.login_attempts(), attempts);
    }
}

#[test]
fn a_device_that_locked_itself_is_left_alone() {
    let device = simulate(Model::Plug);
    device.lock_itself(true);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    wait_health(&instance, "has locked itself");

    searches(&harness, &instance, &device, 3);

    assert_eq!(device.login_attempts(), 1);
}

#[test]
fn a_refused_login_names_third_party_compatibility() {
    let device = simulate_with(Model::Plug, |options| options.login = Login::Klap);
    device.forbid_klap(true);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    wait_health(&instance, "Third-Party Compatibility");
}

#[test]
fn a_device_that_goes_away_is_offline_alone_and_comes_back() {
    let device = simulate(Model::Plug);
    let other = simulate_with(Model::Plug, |options| options.mac = "5C-62-8B-01-02-04".into());
    let harness = plugin();
    let instance = harness.create(configured(&[&device, &other]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    state(&harness, "tapo-5c628b010204", |_| true);

    device.power_off();
    availability(&harness, ID, false);
    let refused = refusal(switch_socket(&instance, true));
    assert!(refused.message().contains("does not answer") && refused.message().contains("not sent"), "{refused}");
    other.face().info["device_on"] = json!(true);
    state(&harness, "tapo-5c628b010204", |state| state["channels"][0]["isOn"] == true);

    device.power_on().unwrap();
    availability(&harness, ID, true);
    switch_socket(&instance, true).unwrap();
}

#[test]
fn a_device_at_a_new_address_is_the_same_device() {
    let before = simulate(Model::Plug);
    let after = simulate(Model::Plug);
    after.power_off();
    let harness = plugin();
    let instance = harness.create(configured(&[&before, &after]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);

    before.power_off();
    availability(&harness, ID, false);
    after.power_on().unwrap();
    availability(&harness, ID, true);
    switch_socket(&instance, true).unwrap();

    assert_eq!(after.face().info["device_on"], true);
}

#[test]
fn what_answers_in_the_name_of_a_device_without_the_password_gets_nothing() {
    let real = simulate(Model::Plug);
    let impostor = simulate_with(Model::Plug, |options| options.password = "guessed".into());
    impostor.power_off();
    let harness = plugin();
    let instance = harness.create(configured(&[&real, &impostor]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    real.power_off();
    availability(&harness, ID, false);

    impostor.power_on().unwrap();
    wait_until("the impostor is tried", || impostor.login_attempts() == 1);
    wait_health(&instance, "rejected");
    refusal(switch_socket(&instance, true));

    assert!(impostor.requests().is_empty());
}

#[test]
fn a_session_that_ended_is_renewed_and_the_command_carried_out_once() {
    for login in [Login::Tpap, Login::Klap] {
        let device = simulate_with(Model::Plug, |options| options.login = login);
        let harness = plugin();
        let instance = harness.create(configured_slowly(&device));
        instance.start().unwrap();
        state(&harness, ID, |_| true);
        let attempts = device.login_attempts();
        device.forget_sessions();

        switch_socket(&instance, true).unwrap();

        assert_eq!((sets(&device), device.login_attempts()), (1, attempts + 1));
    }
}

#[test]
fn a_command_is_done_only_when_the_device_shows_it() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);

    device.face().obedience = Obedience::Ignores;
    let ignored = refusal(switch_socket(&instance, true));
    assert_eq!(ignored.code(), Some(codes::TIMEOUT));
    assert!(ignored.message().contains("does not show"), "{ignored}");

    device.face().obedience = Obedience::Refuses;
    let refused = refusal(switch_socket(&instance, true));
    assert_eq!(refused.code(), Some(codes::FAILED));
    assert!(refused.message().contains("not carried out"), "{refused}");
}

#[test]
fn a_command_without_an_answer_may_have_been_carried_out() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    device.drop_the_connection_after_a_command();

    let failure = refusal(switch_socket(&instance, true));

    assert_eq!(failure.code(), Some(codes::TIMEOUT));
    assert!(failure.message().contains("may have been carried out"), "{failure}");
    assert_eq!(device.face().info["device_on"], true);
}

#[test]
fn only_the_holder_contacts_devices_and_the_others_hand_commands_over() {
    let device = simulate(Model::Plug);
    let may = Arc::new(AtomicBool::new(false));
    let harness = plugin_that_may_connect(may.clone());
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    harness.wait_asked::<Value>("connection.acquire", 3);

    switch_socket(&instance, true).unwrap();
    assert_eq!(harness.wait_asked::<Value>("connection.command", 1)[0]["sourceId"], ID);
    assert_eq!((device.queries(), device.login_attempts()), (0, 0));

    may.store(true, Ordering::SeqCst);
    state(&harness, ID, |_| true);
    may.store(false, Ordering::SeqCst);
    wait_health(&instance, "Waiting for the connections");
    let reported = harness.asked::<Value>("device.state").len();
    device.face().info["device_on"] = json!(true);
    let asked = harness.asked::<Value>("connection.acquire").len();
    harness.wait_asked::<Value>("connection.acquire", asked + 5);
    assert_eq!(harness.asked::<Value>("device.state").len(), reported);
    assert!(harness.asked::<Value>("device.availability").is_empty());
}

#[test]
fn a_device_served_before_that_is_off_at_the_start_is_offline() {
    let device = simulate(Model::Plug);
    device.power_off();
    let harness = plugin();
    let stored = json!({"5c628b010203": {"name": "Desk", "day": 9_999_999}, "5c628b010299": {"name": "Old", "day": 1}});
    harness.answer("storage.read.open", move |request: Value| {
        let is_served = request["key"].as_str().unwrap().starts_with("served/");
        Ok(json!({"found": is_served, "data": STANDARD.encode(stored.to_string()), "end": true}))
    });
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    availability(&harness, ID, false);
    assert_eq!(harness.asked::<Value>("device.availability").len(), 1);

    device.power_on().unwrap();
    availability(&harness, ID, true);
    let kept = wait(&harness, "storage.put", |request| request["key"].as_str().unwrap().starts_with("served/"));
    let kept = STANDARD.decode(kept["data"].as_str().unwrap()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&kept).unwrap().as_object().unwrap().len(), 1);
}

#[test]
fn without_the_storage_permission_no_device_is_signed_in_to() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    harness.answer("storage.read.open", |_: Value| Err::<Value, _>(Error::coded(codes::PERMISSION_DENIED, "no")));
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    let (status, _) = wait_health(&instance, "Grant the permission storage");

    assert_eq!((status.as_str(), device.login_attempts()), ("Degraded", 0));
}

#[test]
fn stopping_ends_a_command_under_way() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    device.face().obedience = Obedience::Ignores;
    let request = json!({"sourceId": ID, "command": {"deviceType": "Outlet", "values": toggle("outlet.channels[1].isOn", true)}});
    let running = instance.begin::<_, ()>("input.command", &request);
    wait_until("the command is sent", || sets(&device) == 1);

    instance.stop().unwrap();

    let failure = refusal(running.wait());
    assert_eq!(failure.code(), Some(codes::TIMEOUT));
}

#[test]
fn a_missing_account_is_named_without_contacting_a_device() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(json!({"discovery": "listed", "addresses": device.address().to_string()}));
    instance.start().unwrap();

    let (status, message) = health(&instance);
    assert_eq!(status, "NotConfigured");
    assert!(message.contains("email"), "{message}");
    assert_eq!(device.queries(), 0);
}

#[test]
fn nothing_the_plugin_says_carries_the_account() {
    let device = simulate(Model::Plug);
    let stranger = simulate_with(Model::Plug, |options| options.password = "another".into());
    let harness = plugin();
    let instance = harness.create(configured(&[&device, &stranger]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    let (_, message) = wait_health(&instance, "rejected");

    let said = format!("{message} {:?} {:?}", harness.log(), harness.asked::<Value>("device.discovered"));
    assert!(!said.contains(PASSWORD) && !said.contains(EMAIL), "{said}");
}

#[test]
fn a_device_is_signed_in_to_once_at_a_time() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    for _ in 0..3 {
        let offline = harness.asked::<Value>("device.availability").len();
        device.power_off();
        harness.wait_asked::<Value>("device.availability", offline + 1);
        device.power_on().unwrap();
        harness.wait_asked::<Value>("device.availability", offline + 2);
    }

    assert_eq!(device.most_logins_at_once(), 1);
}

#[test]
fn another_device_at_the_address_is_served_as_itself() {
    let before = simulate(Model::Plug);
    let moved = simulate(Model::Plug);
    moved.power_off();
    let harness = plugin();
    let instance = harness.create(configured(&[&before, &moved]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    before.power_off();
    let after = simulate_with(Model::Plug, |options| {
        options.mac = "5C-62-8B-01-02-04".into();
        options.address = before.address();
        options.port = before.port();
    });

    state(&harness, "tapo-5c628b010204", |_| true);
    availability(&harness, ID, false);
    refusal(switch_socket(&instance, true));
    moved.power_on().unwrap();
    availability(&harness, ID, true);
    switch_socket(&instance, true).unwrap();

    assert_eq!((&moved.face().info["device_on"], &after.face().info["device_on"]), (&json!(true), &json!(false)));
}

#[test]
fn a_strip_that_stops_halfway_says_how_far_it_came() {
    let device = simulate(Model::PowerStrip);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    device.refuse_commands_after(1);

    let values = json!([
        {"key": "outlet.channels[1].isOn", "kind": "Toggle", "boolValue": true},
        {"key": "outlet.channels[2].isOn", "kind": "Toggle", "boolValue": true},
    ]);
    let failure = refusal(command(&instance, ID, "Outlet", values));

    assert_eq!(failure.code(), Some(codes::TIMEOUT));
    assert!(failure.message().contains("1 of 2 parts"), "{failure}");
}

#[test]
fn a_login_that_fails_during_a_command_is_not_repeated() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured_slowly(&device));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    let attempts = device.login_attempts();
    device.forget_sessions();
    device.lock_itself(true);

    for _ in 0..3 {
        let refused = refusal(switch_socket(&instance, true));
        assert!(refused.message().contains("not sent"), "{refused}");
    }

    assert_eq!((sets(&device), device.login_attempts()), (0, attempts + 1));
    availability(&harness, ID, false);
}

#[test]
fn a_login_that_fails_while_a_command_is_confirmed_is_not_repeated() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured_slowly(&device));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    let attempts = device.login_attempts();
    device.lock_itself(true);
    device.end_sessions_after_a_command();

    let failure = refusal(switch_socket(&instance, true));

    assert_eq!(failure.code(), Some(codes::TIMEOUT));
    assert!(failure.message().contains("may have been carried out"), "{failure}");
    assert_eq!((sets(&device), device.login_attempts()), (1, attempts + 1));
}

#[test]
fn a_button_without_a_log_costs_the_others_no_press() {
    let hub = simulate(Model::Hub);
    let mut second = hub.face().child("Bedside button").clone();
    second["device_id"] = json!("802E000000000000000000000000000000000008");
    hub.face().refuses_logs_of = Some(second["device_id"].clone());
    hub.face().children.push(second);
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    wait_until("the empty log is read often enough", || log_reads(&hub) >= 8);

    hub.face().logs.push(json!({"id": 1, "timestamp": 1_800_000_001, "eventId": "x", "event": "singleClick"}));

    let pressed = wait(&harness, "device.event", |_| true);
    assert_eq!(pressed["sourceId"], BUTTON);
}

fn announcement(port: u16) -> Vec<u8> {
    let scheme = json!({"encrypt_type": "KLAP", "http_port": port, "is_support_https": false, "lv": 2});
    let result = json!({
        "device_id": "0", "device_model": "P100(EU)", "device_type": "SMART.TAPOPLUG", "factory_default": false,
        "mac": MAC, "mgt_encrypt_schm": scheme,
    });
    [vec![0; 16], json!({"error_code": 0, "result": result}).to_string().into_bytes()].concat()
}

fn announce(asked: Ipv4Addr, answers_from: Ipv4Addr, port: u16) {
    let is_same = asked == answers_from;
    let asked = UdpSocket::bind((asked, 20002)).unwrap();
    let answering = if is_same { asked.try_clone() } else { UdpSocket::bind((answers_from, 20002)) }.unwrap();
    std::thread::spawn(move || {
        while let Ok((_, from)) = asked.recv_from(&mut [0; 2048]) {
            let _ = answering.send_to(&announcement(port), from);
        }
    });
}

struct Host {
    address: Ipv4Addr,
    port: u16,
    visits: Arc<AtomicUsize>,
}

impl Host {
    fn start(address: Ipv4Addr, answer: impl Fn(&mut TcpStream, &str) + Send + 'static) -> Host {
        Host::start_at(address, 0, answer)
    }

    fn start_at(address: Ipv4Addr, port: u16, answer: impl Fn(&mut TcpStream, &str) + Send + 'static) -> Host {
        let listener = TcpListener::bind((address, port)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let visits = Arc::new(AtomicUsize::new(0));
        let counted = visits.clone();
        std::thread::spawn(move || {
            for mut visitor in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut request = [0; 4096];
                let size = visitor.read(&mut request).unwrap_or_default();
                answer(&mut visitor, &String::from_utf8_lossy(&request[..size]));
            }
        });
        Host { address, port, visits }
    }

    fn visits(&self) -> usize {
        self.visits.load(Ordering::SeqCst)
    }
}

fn listed(addresses: &[Ipv4Addr]) -> Value {
    let addresses: Vec<String> = addresses.iter().map(ToString::to_string).collect();
    json!({"email": EMAIL, "password": PASSWORD, "discovery": "listed", "addresses": addresses.join(",")})
}

#[test]
fn an_endless_answer_is_cut_off() {
    let sent = Arc::new(AtomicUsize::new(0));
    let (address, counted) = (address(), sent.clone());
    let host = Host::start(address, move |visitor, _| {
        let _ = visitor.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        let block = [b"10000\r\n".as_slice(), &[b' '; 0x10000], b"\r\n"].concat();
        while visitor.write_all(&block).is_ok() {
            counted.fetch_add(block.len(), Ordering::SeqCst);
        }
    });
    announce(address, address, host.port);
    let harness = plugin();
    let instance = harness.create(listed(&[address]));
    instance.start().unwrap();

    wait_health(&instance, &address.to_string());

    let sent = sent.load(Ordering::SeqCst);
    assert!(host.visits() > 0 && sent < 64 << 20, "{sent} bytes were taken");
}

#[test]
fn a_redirect_is_not_followed() {
    for status in ["302 Found", "307 Temporary Redirect", "103 Early Hints"] {
        let (address, trap_address) = (address(), address());
        let trap = Host::start(trap_address, |_, _| {});
        let trap_port = trap.port;
        let host = Host::start(address, move |visitor, _| {
            let target = format!("http://{trap_address}:{trap_port}/internal/admin");
            let _ = write!(visitor, "HTTP/1.1 {status}\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n");
        });
        announce(address, address, host.port);
        let harness = plugin();
        let instance = harness.create(listed(&[address]));
        instance.start().unwrap();

        wait_health(&instance, &address.to_string());

        assert!(host.visits() > 0);
        assert_eq!(trap.visits(), 0, "{status}");
        instance.stop().unwrap();
    }
}

#[test]
fn an_answer_from_another_address_is_ignored() {
    let (asked, answering) = (address(), address());
    let host = Host::start(answering, |_, _| {});
    announce(asked, answering, host.port);
    let harness = plugin();
    let instance = harness.create(listed(&[asked]));
    instance.start().unwrap();

    let (_, message) = wait_health(&instance, &asked.to_string());

    assert!(!message.contains(&answering.to_string()), "{message}");
    assert_eq!(host.visits(), 0);
}

#[test]
fn a_failed_login_is_remembered_over_restarts_and_by_the_other_replicas() {
    let device = simulate(Model::Plug);
    let stored = Stored::default();
    let start = |password: &str, message: &str| {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let mut fields = configured(&[&device]);
        fields["password"] = json!(password);
        let instance = harness.create(fields);
        instance.start().unwrap();
        wait_health(&instance, message);
        instance.stop().unwrap();
    };
    start(PASSWORD, "1 device.");
    let salt = STANDARD.encode([0; 16]);
    let empty = json!({"salt": salt, "mark": 0, "closedUntil": 0, "held": {}, "failures": [], "known": {}});
    let (key, _) = holds_in(&stored);
    stored.lock().unwrap().insert(key, STANDARD.encode(empty.to_string()));
    let attempts = device.login_attempts();
    for _ in 0..5 {
        start("wrong", "rejected the TP-Link account");
    }
    assert_eq!(device.login_attempts(), attempts + 1);

    start(PASSWORD, "1 device.");

    assert!(!format!("{:?}", stored.lock().unwrap()).contains(PASSWORD));
}

#[test]
fn a_login_that_fails_after_the_proof_is_not_repeated() {
    for login in [Login::Klap, Login::Tpap] {
        let device = simulate_with(Model::Plug, |options| options.login = login);
        device.refuse_proofs(true);
        let harness = plugin();
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        wait_health(&instance, &device.address().to_string());

        searches(&harness, &instance, &device, 4);

        assert_eq!(device.login_attempts(), 1, "{login:?}");
        instance.stop().unwrap();
    }
}

#[test]
fn a_known_device_that_ends_every_session_is_left_alone() {
    for login in [Login::Klap, Login::Tpap] {
        let device = simulate_with(Model::Plug, |options| options.login = login);
        let harness = plugin();
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        state(&harness, ID, |_| true);
        let attempts = device.login_attempts();

        device.end_every_session();
        availability(&harness, ID, false);
        searches(&harness, &instance, &device, 4);

        assert_eq!(device.login_attempts(), attempts + 1, "{login:?}");
        instance.stop().unwrap();
    }
}

fn press(id: u64, event: &str) -> Value {
    json!({"id": id, "timestamp": 1_800_000_000 + id, "eventId": "x", "event": event})
}

fn events(harness: &Harness) -> Vec<Value> {
    harness.asked::<Value>("device.event").iter().map(|request| request["event"]["occurredAtUtc"].clone()).collect()
}

fn log_reads(hub: &Simulator) -> usize {
    hub.requests().iter().filter(|request| request.contains("get_trigger_logs")).count()
}

fn wait_for_another_look(hub: &Simulator) {
    let seen = log_reads(hub);
    wait_until("the log is read again", || log_reads(hub) >= seen + 2);
}

#[test]
fn old_presses_are_not_replayed_after_an_empty_log() {
    let hub = simulate(Model::Hub);
    let old: Vec<Value> = (1..=20).map(|id| press(id, "singleClick")).collect();
    hub.face().logs = old.clone();
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    wait_until("the log is read", || log_reads(&hub) > 0);

    hub.face().logs.clear();
    wait_for_another_look(&hub);
    hub.face().logs = old;
    wait_for_another_look(&hub);
    hub.face().logs.push(press(21, "doubleClick"));

    let event = wait(&harness, "device.event", |_| true);
    assert_eq!(event["event"]["eventType"], "button.doubleClick");
    assert_eq!(events(&harness).len(), 1);
}

#[test]
fn every_press_of_a_busy_button_arrives() {
    let hub = simulate(Model::Hub);
    hub.face().logs.push(press(1, "singleClick"));
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    wait_until("the log is read", || log_reads(&hub) > 0);

    hub.face().logs.extend((2..=51).map(|id| press(id, "singleClick")));
    wait_until("all presses arrive", || events(&harness).len() >= 50);
    assert_eq!(events(&harness).len(), 50);

    hub.face().logs.extend((52..=400).map(|id| press(id, "singleClick")));
    wait_until("the missed presses are named", || format!("{:?}", harness.log()).contains("older presses are missing"));
    assert_eq!(events(&harness).len(), 250);
}

#[test]
fn an_unknown_entry_costs_only_itself() {
    let hub = simulate(Model::Hub);
    hub.face().logs.push(press(1, "singleClick"));
    let harness = plugin();
    let instance = harness.create(configured(&[&hub]));
    instance.start().unwrap();
    wait_until("the log is read", || log_reads(&hub) > 0);

    hub.face().logs.extend([press(4, "singleClick"), press(6, "tripleClick")]);
    wait_until("the press below arrives", || events(&harness).len() == 1);
    hub.face().logs.extend([press(9, "singleClick"), press(10, "swipe"), press(12, "doubleClick")]);
    wait_until("the presses around arrive", || events(&harness).len() >= 3);

    assert_eq!(events(&harness), ["2027-01-15T08:00:04Z", "2027-01-15T08:00:09Z", "2027-01-15T08:00:12Z"]);
}

#[test]
fn a_typed_address_of_another_kind_of_device_is_named_and_left_alone() {
    let camera = simulate(Model::Camera);
    let kasa = simulate(Model::KasaPlug);
    let harness = plugin();
    let instance = harness.create(configured(&[&camera, &kasa]));
    instance.start().unwrap();

    wait_health(&instance, "it is a C220(EU)");
    wait_health(&instance, "use the plugin TP-Link Kasa");

    assert_eq!((camera.login_attempts(), kasa.login_attempts()), (0, 0));
    assert!(camera.requests().is_empty() && kasa.requests().is_empty());
}

#[test]
fn a_name_that_leads_to_this_machine_is_refused() {
    let harness = plugin();
    let mut fields = listed(&[]);
    fields["addresses"] = json!("localhost");
    let instance = harness.create(fields);
    instance.start().unwrap();

    wait_health(&instance, "localhost: this is an address that no device can have");
}

#[test]
fn no_request_goes_to_the_proxy_of_the_environment() {
    const CHILD: &str = "TAPO_TEST_WITH_A_PROXY";
    if std::env::var_os(CHILD).is_none() {
        let proxy = Host::start(Ipv4Addr::LOCALHOST, |_, _| {});
        let name = "tests::no_request_goes_to_the_proxy_of_the_environment";
        let address = format!("http://127.0.0.1:{}", proxy.port);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", name]).env(CHILD, "1").env("HTTP_PROXY", &address).env("all_proxy", &address);
        let child = child.env_remove("NO_PROXY").env_remove("no_proxy").status().unwrap();
        assert!(child.success());
        assert_eq!(proxy.visits(), 0);
        return;
    }
    leave_the_proxies_behind().unwrap();
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    state(&harness, ID, |_| true);
}

#[test]
fn a_resync_does_not_hurry_the_next_login() {
    let gone = simulate(Model::Plug);
    let other = simulate_with(Model::Plug, |options| options.mac = "5C-62-8B-01-02-04".into());
    let harness = plugin();
    let instance = harness.create(configured(&[&gone, &other]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    state(&harness, "tapo-5c628b010204", |_| true);
    gone.power_off();
    availability(&harness, ID, false);
    let broken = Host::start_at(gone.address(), gone.port(), |_, _| {});
    wait_until("a login is tried", || broken.visits() > 0);
    let (visits, polls) = (broken.visits(), other.requests().len());

    wait_until("many resyncs reach the devices", || {
        poll(&instance);
        other.requests().len() > polls + 200
    });

    assert!(broken.visits() - visits < 30, "{} logins", broken.visits() - visits);
}

#[test]
fn many_failed_logins_stop_the_search_for_new_devices_only() {
    let known = simulate(Model::Plug);
    let strangers: Vec<Simulator> = (0..12)
        .map(|_| {
            simulate_with(Model::Plug, |options| {
                options.password = "guessed".into();
                options.answers_discovery = true;
            })
        })
        .collect();
    let stored = Stored::default();
    let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
    let all: Vec<&Simulator> = std::iter::once(&known).chain(&strangers).collect();
    strangers.iter().for_each(Simulator::power_off);
    let instance = harness.create(configured(&all));
    instance.start().unwrap();
    state(&harness, ID, |_| true);

    strangers.iter().for_each(|stranger| stranger.power_on().unwrap());
    wait_health(&instance, "Too many logins failed within half an hour");
    searches(&harness, &instance, &known, 4);

    let guesses = || strangers.iter().map(Simulator::login_attempts).sum::<usize>();
    let before = guesses();
    assert_eq!(before, 5);
    switch_socket(&instance, true).unwrap();
    instance.stop().unwrap();

    let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored);
    let instance = harness.create(configured(&all));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    wait_health(&instance, "Too many logins failed within half an hour");
    assert_eq!(guesses(), before);
}

#[test]
fn a_device_that_asks_for_endless_work_costs_the_others_nothing() {
    let good = simulate(Model::Plug);
    let mut addresses = vec![good.address()];
    for _ in 0..3 {
        let hostile = address();
        let host = Host::start(hostile, |visitor, request| {
            let port = visitor.local_addr().unwrap().port();
            let random = STANDARD.encode([7; 32]);
            let shadow = json!({"passwd_id": 5, "passwd_salt": "$5$abcdefgh$", "passwd_rounds": 999_999_999});
            let result = match request.contains("pake_register") {
                true => json!({
                    "dev_random": random, "dev_salt": random, "dev_share": random, "cipher_suites": 1, "iterations": 1000,
                    "encryption": "aes_128_ccm", "extra_crypt": {"type": "password_shadow", "params": shadow},
                }),
                false => json!({"mac": MAC, "tpap": {"dac": 0, "noc": 0, "pake": [2], "port": port, "tls": 0}}),
            };
            let body = json!({"error_code": 0, "result": result}).to_string();
            let _ = write!(visitor, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        });
        announce(hostile, hostile, host.port);
        addresses.push(hostile);
    }
    let harness = plugin();
    let instance = harness.create(listed(&addresses));
    instance.start().unwrap();

    state(&harness, ID, |_| true);
    wait_health(&instance, &format!("{}: its answer cannot be read", addresses[1]));
    switch_socket(&instance, true).unwrap();
    instance.stop().unwrap();
}

fn holds_in(stored: &Stored) -> (String, Value) {
    let stored = stored.lock().unwrap();
    let (key, data) = stored.iter().find(|(key, _)| key.starts_with("holds/")).expect("the holds are stored");
    (key.clone(), serde_json::from_slice(&STANDARD.decode(data).unwrap()).unwrap())
}

fn rest_of(stored: &Stored) -> u64 {
    let (_, holds) = holds_in(stored);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    holds["held"].as_object().unwrap().values().map(|hold| hold["until"].as_u64().unwrap().saturating_sub(now)).max().unwrap_or(0)
}

#[test]
fn damaged_notes_about_logins_are_named_and_no_device_is_signed_in_to() {
    let device = simulate(Model::Plug);
    let stored = Stored::default();
    let start = |message: &str| {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        wait_health(&instance, message);
        instance.stop().unwrap();
    };
    start("1 device.");
    let (proofs, (key, whole)) = (device.proofs(), holds_in(&stored));
    let mut without_salt = whole.clone();
    without_salt.as_object_mut().unwrap().remove("salt");
    let text = whole.to_string();
    for damaged in [&text[..text.len() / 2], "", &without_salt.to_string()] {
        stored.lock().unwrap().insert(key.clone(), STANDARD.encode(damaged));
        start("about failed logins is damaged");
        start("about failed logins is damaged");
    }
    assert_eq!(device.proofs(), proofs);
}

#[test]
fn no_proof_is_sent_while_it_cannot_be_noted() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    harness.answer("storage.put", |_: Value| Err::<Value, _>(Error::coded(codes::FAILED, "full")));
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    wait_health(&instance, "cannot be written");
    searches(&harness, &instance, &device, 3);

    assert_eq!(device.proofs(), 0);
}

#[test]
fn a_stop_while_a_device_thinks_about_a_proof_does_not_lead_to_another_one() {
    let device = simulate(Model::Plug);
    device.think_about_proofs();
    let stored = Stored::default();
    for round in 0..4 {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        if round == 0 {
            wait_until("the proof arrives", || device.proofs() == 1);
        } else {
            wait_health(&instance, "the connection broke during the login");
        }
        instance.stop().unwrap();
    }
    assert_eq!(device.proofs(), 1);
    assert!(rest_of(&stored) > 10 * 60);
}

#[test]
fn a_known_device_that_is_cut_off_once_rests_shortly() {
    let device = simulate(Model::Plug);
    let stored = Stored::default();
    let start = |message: &str| {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        wait_health(&instance, message);
        instance.stop().unwrap();
    };
    start("1 device.");
    assert_eq!(rest_of(&stored), 0);
    device.think_about_proofs();

    start("the connection broke during the login");
    assert!((1..=60).contains(&rest_of(&stored)));

    let (key, mut holds) = holds_in(&stored);
    holds["held"] = json!({});
    stored.lock().unwrap().insert(key, STANDARD.encode(holds.to_string()));
    start("the connection broke during the login");
    assert!(rest_of(&stored) > 10 * 60);
}

#[test]
fn two_lengths_of_one_answer_are_refused() {
    let address = address();
    let host = Host::start(address, |visitor, _| {
        let _ = visitor.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 40\r\n\r\n{}");
    });
    announce(address, address, host.port);
    let harness = plugin();
    let instance = harness.create(listed(&[address]));
    instance.start().unwrap();

    wait_health(&instance, &format!("{address}: its answer cannot be read"));
}

fn hub_with(logs: Vec<Value>) -> Simulator {
    let hub = simulate(Model::Hub);
    hub.face().logs = logs;
    hub
}

fn start_and_look<'a>(harness: &'a Harness, hub: &Simulator) -> Instance<'a> {
    let instance = harness.create(configured(&[hub]));
    instance.start().unwrap();
    wait_until("the log is read", || log_reads(hub) > 0);
    instance
}

#[test]
fn a_log_that_was_shorter_for_a_while_replays_nothing() {
    let old: Vec<Value> = (1..=100).map(|id| press(id, "singleClick")).collect();
    let hub = hub_with(old.clone());
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    hub.face().logs.truncate(10);
    wait_for_another_look(&hub);
    hub.face().logs = old;
    wait_for_another_look(&hub);

    hub.face().logs.push(press(101, "doubleClick"));

    let event = wait(&harness, "device.event", |_| true);
    assert_eq!(event["event"]["eventType"], "button.doubleClick");
    assert_eq!(events(&harness).len(), 1);
}

#[test]
fn a_log_that_is_empty_once_at_the_start_replays_nothing() {
    let hub = hub_with((1..=30).map(|id| press(id, "singleClick")).collect());
    hub.face().empty_looks_at_logs = 1;
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    wait_for_another_look(&hub);

    hub.face().logs.push(press(31, "doubleClick"));

    let event = wait(&harness, "device.event", |_| true);
    assert_eq!(event["event"]["eventType"], "button.doubleClick");
    assert_eq!(events(&harness).len(), 1);
}

#[test]
fn a_log_that_starts_again_at_one_loses_no_press() {
    let hub = hub_with(vec![press(50, "singleClick")]);
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    let later = json!({"id": 1, "timestamp": 1_800_000_500, "eventId": "x", "event": "doubleClick"});

    hub.face().logs = vec![later];

    assert_eq!(wait(&harness, "device.event", |_| true)["event"]["eventType"], "button.doubleClick");
}

#[test]
fn the_first_press_ever_arrives() {
    let hub = hub_with(Vec::new());
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    wait_for_another_look(&hub);
    wait_for_another_look(&hub);

    hub.face().logs = vec![json!({"id": 1, "timestamp": 1_000, "eventId": "x", "event": "singleClick"})];

    wait(&harness, "device.event", |_| true);
}

#[test]
fn presses_before_the_start_stay_unreported_below_an_unknown_entry() {
    let hub = hub_with(vec![press(1, "singleClick"), press(2, "swipe")]);
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    wait_for_another_look(&hub);

    hub.face().logs.push(press(3, "doubleClick"));

    wait(&harness, "device.event", |_| true);
    assert_eq!(events(&harness), ["2027-01-15T08:00:03Z"]);
}

#[test]
fn a_device_is_signed_in_to_when_its_hold_ends_and_not_with_the_next_search() {
    let device = simulate(Model::Plug);
    let stored = Stored::default();
    let start = |message: &str| {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured_slowly(&device));
        instance.start().unwrap();
        wait_health(&instance, message);
        if message != "1 device." {
            wait_health(&instance, "1 device.");
        }
        instance.stop().unwrap();
    };
    start("1 device.");
    let (key, mut holds) = holds_in(&stored);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    holds["held"] = json!({(device.address().to_string()): {"until": now + 4, "why": "cut"}});
    stored.lock().unwrap().insert(key, STANDARD.encode(holds.to_string()));

    start("the connection broke during the login");
}

#[test]
fn a_command_that_never_left_says_that_it_was_not_sent() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    let instance = harness.create(configured_slowly(&device));
    instance.start().unwrap();
    state(&harness, ID, |_| true);
    device.power_off();

    let failure = refusal(switch_socket(&instance, true));

    assert_eq!(failure.code(), Some(codes::INVALID_OPERATION));
    assert!(failure.message().contains("was not sent"), "{failure}");
}

#[test]
fn presses_arrive_after_the_clock_of_the_hub_was_set_back() {
    let hub = hub_with((1..=30).map(|id| press(id, "singleClick")).collect());
    let harness = plugin();
    let _instance = start_and_look(&harness, &hub);
    let earlier = |id: u64| json!({"id": id, "timestamp": 1_000 + id, "eventId": "x", "event": "doubleClick"});

    hub.face().logs.push(earlier(31));
    wait_until("the first press arrives", || events(&harness).len() == 1);
    hub.face().logs.push(earlier(32));
    wait_until("the second press arrives", || events(&harness).len() == 2);
    wait_for_another_look(&hub);

    let reported = harness.asked::<Value>("device.event");
    assert!(reported.iter().all(|event| event["event"]["eventType"] == "button.doubleClick"));
    let lines = harness.log().iter().filter(|line| format!("{line:?}").contains("was set back")).count();
    assert_eq!(lines, 1);

    let whole = hub.face().logs.clone();
    hub.face().logs.truncate(10);
    wait_for_another_look(&hub);
    hub.face().logs = whole;
    wait_for_another_look(&hub);
    assert_eq!(events(&harness).len(), 2);
}

#[test]
fn a_known_hub_that_is_signed_in_to_twice_and_cut_off_once_rests_shortly() {
    let hub = simulate_with(Model::Hub, |options| {
        options.login = Login::Klap;
        options.answers_discovery = false;
    });
    announce(hub.address(), hub.address(), hub.port());
    let stored = Stored::default();
    let start = |message: &str| {
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&hub]));
        instance.start().unwrap();
        wait_health(&instance, message);
        instance.stop().unwrap();
    };
    start("1 device.");
    let proofs = hub.proofs();
    hub.think_about_proofs_after(1);

    start("the connection broke during the login");

    assert_eq!(hub.proofs(), proofs + 2);
    assert!((1..=60).contains(&rest_of(&stored)));
}

#[test]
fn a_silent_kasa_device_is_left_to_the_other_plugin_and_its_login_is_no_failed_one() {
    for (model, login) in [(Model::KasaPlug, Login::Klap), (Model::KasaPlug, Login::Tpap), (Model::OldKasaPlug, Login::Klap)] {
        let device = simulate_with(model, |options| {
            options.login = login;
            options.answers_discovery = false;
            options.port = 8080;
        });
        let stored = Stored::default();
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();

        wait_health(&instance, "use the plugin TP-Link Kasa");

        let (_, holds) = holds_in(&stored);
        assert_eq!((&holds["failures"], &holds["held"], device.proofs()), (&json!([]), &json!({}), 1), "{model:?} {login:?}");
        assert_eq!(holds["known"], json!({}), "{model:?} {login:?}");
        assert!(harness.asked::<Value>("device.discovered").is_empty(), "{model:?} {login:?}");
        instance.stop().unwrap();
    }
}

#[test]
fn a_long_name_is_cut_where_it_is_read() {
    let long = "N".repeat(100_000);
    for model in [Model::Plug, Model::PowerStrip] {
        let device = simulate_with(model, |options| options.nickname = long.clone());
        device.face().children.iter_mut().for_each(|child| child["nickname"] = json!(STANDARD.encode(&long)));
        let stored = Stored::default();
        let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();
        state(&harness, ID, |_| true);
        wait_until("the device is remembered", || stored.lock().unwrap().keys().any(|key| key.starts_with("served/")));

        assert_eq!(description(&harness, ID)["friendlyName"], long[..64]);
        device.power_off();
        wait_health(&instance, "it does not answer");

        let is_long = |text: String| text.contains(&long[..65]);
        assert!(!is_long(health(&instance).1) && !is_long(format!("{:?}", harness.log())), "{model:?}");
        assert!(!is_long(format!("{:?}", harness.asked::<Value>("device.discovered"))), "{model:?}");
        let served = stored.lock().unwrap().values().map(|data| STANDARD.decode(data).unwrap().len()).max().unwrap();
        assert!(served < 1_000, "{model:?}: {served}");
        instance.stop().unwrap();
    }
}

#[test]
fn a_device_that_names_more_children_than_any_has_is_not_polled() {
    for model in [Model::PowerStrip, Model::Hub] {
        let device = simulate(model);
        {
            let mut face = device.face();
            let child = face.children[0].clone();
            face.children = (0..100)
                .map(|number| {
                    let mut child = child.clone();
                    child["device_id"] = json!(format!("80060000000000000000000000000000000000{number:02}"));
                    child["position"] = json!(number + 1);
                    child
                })
                .collect();
        }
        let harness = plugin();
        let instance = harness.create(configured(&[&device]));
        instance.start().unwrap();

        wait_health(&instance, "which no such device has");

        assert!(device.requests().len() < 20, "{model:?}: {}", device.requests().len());
        assert!(harness.asked::<Value>("device.state").is_empty(), "{model:?}");
        instance.stop().unwrap();
    }
}

#[test]
fn good_new_devices_wait_for_their_turn_beside_failed_logins() {
    let devices: Vec<Simulator> = (0..16)
        .map(|number| {
            simulate_with(Model::Plug, |options| {
                options.login = Login::Klap;
                options.port = 8080;
                options.mac = format!("5C-62-8B-01-03-{number:02}");
                if number < 2 {
                    options.password = "guessed".into();
                }
            })
        })
        .collect();
    let harness = plugin();
    let mut fields = configured(&devices.iter().collect::<Vec<_>>());
    fields["pollSeconds"] = json!("3600");
    let instance = harness.create(fields);
    instance.start().unwrap();

    for number in 2..16 {
        state(&harness, &format!("tapo-5c628b0103{number:02}"), |_| true);
    }

    let (_, message) = wait_health(&instance, "it rejected the TP-Link account");
    assert!(!message.contains("Too many logins"), "{message}");
}

#[test]
fn new_devices_that_wait_for_their_turn_hold_up_no_known_one() {
    let plug = |number: usize, password: &str| {
        simulate_with(Model::Plug, |options| {
            options.login = Login::Klap;
            options.port = 8080;
            options.mac = format!("5C-62-8B-01-04-{number:02}");
            options.password = password.into();
        })
    };
    let silent: Vec<Host> = (0..12).map(|_| Host::start_at(address(), 8080, |_, _| std::thread::park())).collect();
    let known: Vec<Simulator> = (0..5).map(|number| plug(number, PASSWORD)).collect();
    let wrong: Vec<Simulator> = (5..9).map(|number| plug(number, "guessed")).collect();
    let stored = Stored::default();
    let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
    let instance = harness.create(configured(&known.iter().chain(&wrong).collect::<Vec<_>>()));
    instance.start().unwrap();
    let all_up = |harness: &Harness| {
        for number in 0..5 {
            state(harness, &format!("tapo-5c628b0104{number:02}"), |_| true);
        }
    };
    all_up(&harness);
    wait_until("four failures are noted", || {
        let (_, holds) = holds_in(&stored);
        holds["failures"].as_array().unwrap().len() == 4 && holds["held"].as_object().unwrap().len() == 4
    });
    instance.stop().unwrap();

    let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored);
    let mut fields = configured(&known.iter().collect::<Vec<_>>());
    let addresses = silent.iter().map(|host| host.address.to_string()).chain([fields["addresses"].as_str().unwrap().to_owned()]);
    fields["addresses"] = json!(addresses.collect::<Vec<_>>().join(","));
    let instance = harness.create(fields);
    instance.start().unwrap();
    all_up(&harness);

    let visited = silent.iter().filter(|host| host.visits() > 0).count();
    assert!(visited < 6, "{visited} of the new devices went first");
}

#[test]
fn one_odd_first_answer_makes_no_kasa_device() {
    let refused = json!({"error_code": -1301});
    let foreign = "use the plugin TP-Link Kasa";
    for (login, is_known, answer, message) in [
        (Login::Klap, false, Some(refused.clone()), "it refused the request"),
        (Login::Klap, true, Some(refused.clone()), "it refused the request"),
        (Login::Tpap, true, Some(refused), "it refused the request"),
        (Login::Tpap, false, None, "its answer cannot be read"),
        (Login::Tpap, true, None, "its answer cannot be read"),
        (Login::Klap, true, Some(json!({})), "its answer cannot be read"),
        (Login::Klap, true, Some(json!({"error_code": -1002})), "it refused the request"),
        (Login::Klap, false, Some(json!({"error_code": -1002})), foreign),
    ] {
        let device = simulate_with(Model::Plug, |options| options.login = login);
        let stored = Stored::default();
        let start = |message: &str| {
            let harness = plugin_that_remembers(Arc::new(AtomicBool::new(true)), stored.clone());
            let instance = harness.create(configured_slowly(&device));
            instance.start().unwrap();
            wait_health(&instance, message);
            instance.stop().unwrap();
        };
        if is_known {
            start("1 device.");
        }
        match answer {
            Some(answer) => device.face().next_answer = Some(answer),
            None => device.garble_the_next_answer(),
        }

        start(message);

        assert_eq!(holds_in(&stored).1["failures"], json!([]), "{login:?} {is_known} {message}");
    }
}

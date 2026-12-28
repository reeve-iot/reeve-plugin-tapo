use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reeve_plugin::harness::{Harness, Instance};
use reeve_plugin::records::ConnectionHeldResponse;
use reeve_plugin::{Error, Result, codes};
use serde_json::{Value, json};
use tapo_simulator::{Login, Model, Obedience, Options, Simulator};

use crate::tapo;

const EMAIL: &str = "Owner@example.com";
const PASSWORD: &str = "correct horse";
const PATIENCE: Duration = Duration::from_secs(20);
const MAC: &str = "5C-62-8B-01-02-03";
const ID: &str = "tapo-5c628b010203";

fn plugin() -> Harness {
    plugin_that_may_connect(Arc::new(AtomicBool::new(true)))
}

fn plugin_that_may_connect(may: Arc<AtomicBool>) -> Harness {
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
    harness.answer("storage.read.open", |_: Value| Ok(json!({"found": false, "data": "", "end": true})));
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
    harness.answer("storage.read.open", move |_: Value| {
        Ok(json!({"found": true, "data": STANDARD.encode(stored.to_string()), "end": true}))
    });
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();

    availability(&harness, ID, false);
    assert_eq!(harness.asked::<Value>("device.availability").len(), 1);

    device.power_on().unwrap();
    availability(&harness, ID, true);
    let kept = wait(&harness, "storage.put", |_| true);
    let kept = STANDARD.decode(kept["data"].as_str().unwrap()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&kept).unwrap().as_object().unwrap().len(), 1);
}

#[test]
fn without_the_storage_permission_everything_else_works() {
    let device = simulate(Model::Plug);
    let harness = plugin();
    harness.answer("storage.read.open", |_: Value| Err::<Value, _>(Error::coded(codes::PERMISSION_DENIED, "no")));
    let instance = harness.create(configured(&[&device]));
    instance.start().unwrap();
    state(&harness, ID, |_| true);

    switch_socket(&instance, true).unwrap();

    assert!(harness.asked::<Value>("storage.put").is_empty());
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
    wait_until("the log is read", || hub.requests().iter().any(|request| request.contains("get_trigger_logs")));

    hub.face().logs.push(json!({"id": 1, "timestamp": 1_800_000_001, "eventId": "x", "event": "singleClick"}));

    let pressed = wait(&harness, "device.event", |_| true);
    assert_eq!(pressed["sourceId"], BUTTON);
}

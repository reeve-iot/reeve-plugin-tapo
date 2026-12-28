use reeve_plugin::records::*;

use crate::reading::{Battery, Body, Light, Meter, Radiator, Reading, Sensor, Tone};

pub const SINGLE_CLICK: &str = "button.singleClick";
pub const DOUBLE_CLICK: &str = "button.doubleClick";
pub const RAW: &str = "raw";

pub const HEAT: &str = "heat";
pub const OFF: &str = "system_off";
const IDLE: &str = "idle";

pub fn source_id(id: &str) -> String {
    format!("tapo-{id}")
}

pub fn describe(reading: &Reading) -> TypedDiscoveredDevice {
    let (id, name) = (source_id(&reading.id), reading.name.as_str());
    match &reading.body {
        Body::Outlet { sockets, meter } => {
            let channels = sockets.iter().map(|socket| {
                DiscoveredSwitchChannel::new(socket.number, &socket.name, format!("channel{}", socket.number), true)
            });
            let mut outlet = DiscoveredOutletDevice::new(channels, id, name);
            let meter = meter.unwrap_or_default();
            outlet.power_watts = meter.watts.map(|_| measurement("power", "Power", "W"));
            outlet.voltage_volts = meter.volts.map(|_| measurement("voltage", "Voltage", "V"));
            outlet.current_amperes = meter.amperes.map(|_| measurement("current", "Current", "A"));
            outlet.energy_k_wh = meter.watt_hours.map(|_| measurement("energy", "Energy", "Wh"));
            outlet.into()
        }
        Body::Switch { .. } => {
            DiscoveredSwitchDevice::new([DiscoveredSwitchChannel::new(1, name, "channel1", true)], id, name).into()
        }
        Body::Light(light) => {
            let mut described = DiscoveredLightDevice::new(DiscoveredToggleFeature::new("isOn", "State", true), id, name);
            described.brightness = light.brightness.map(|_| setting("brightness", "Brightness", "%", 1.0, 100.0));
            described.color_temperature = light
                .kelvins
                .map(|(least, most)| setting("colorTemperature", "Color temperature", "K", least.into(), most.into()));
            described.color = light.has_colours.then(|| DiscoveredColorFeature::new("red", "green", "blue", "Color", true));
            described.into()
        }
        Body::Sensor(sensor) => {
            let mut described = DiscoveredSensorDevice::new(id, name);
            (described.battery_low, described.battery_level) = describe_battery(&sensor.battery);
            described.motion_detected = sensor.motion.map(|_| flag("motionDetected", "Motion"));
            described.contact_open = sensor.open.map(|_| flag("contactOpen", "Open"));
            described.leak_detected = sensor.leak.map(|_| flag("leakDetected", "Leak"));
            described.temperature = sensor.celsius.map(|_| measurement("temperature", "Temperature", "°C"));
            described.humidity = sensor.humidity.map(|_| measurement("humidity", "Humidity", "%"));
            described.into()
        }
        Body::Radiator(radiator) => {
            let mut described = DiscoveredClimateDevice::new(id, name);
            let (least, most) = radiator.range;
            (described.battery_low, described.battery_level) = describe_battery(&radiator.battery);
            described.current_temperature = radiator.celsius.map(|_| measurement("currentTemperature", "Temperature", "°C"));
            described.target_temperature =
                Some(setting("targetTemperature", "Target temperature", "°C", least.into(), most.into()));
            described.mode = Some(DiscoveredEnumFeature::new("mode", "Mode", true, [OFF, HEAT]));
            described.running_state =
                radiator.is_heating.map(|_| DiscoveredEnumFeature::new("runningState", "State", false, [IDLE, HEAT]));
            described.into()
        }
        Body::Button { battery } => {
            let mut described = DiscoveredSceneControllerDevice::new([SINGLE_CLICK, DOUBLE_CLICK, RAW], id, name);
            (described.battery_low, described.battery_level) = describe_battery(battery);
            described.into()
        }
    }
}

pub fn keep_measurements(new: &mut TypedDiscoveredDevice, old: &TypedDiscoveredDevice) {
    if let (TypedDiscoveredDevice::Outlet(new), TypedDiscoveredDevice::Outlet(old)) = (new, old) {
        let keep = |new: &mut Option<DiscoveredNumericFeature>, old: &Option<DiscoveredNumericFeature>| {
            if new.is_none() {
                new.clone_from(old);
            }
        };
        keep(&mut new.power_watts, &old.power_watts);
        keep(&mut new.voltage_volts, &old.voltage_volts);
        keep(&mut new.current_amperes, &old.current_amperes);
        keep(&mut new.energy_k_wh, &old.energy_k_wh);
    }
}

pub fn state(reading: &Reading) -> DeviceStateRequest {
    let (id, name, online) = (source_id(&reading.id), reading.name.as_str(), reading.is_online);
    let state: CanonicalDevice = match &reading.body {
        Body::Outlet { sockets, meter } => {
            let channels = sockets.iter().map(|socket| {
                let mut channel = OutletChannel::new(socket.number, socket.on).with_label(&socket.name);
                channel.power = socket.meter.map(power);
                channel
            });
            let mut outlet = OutletDevice::new(channels, &id, name, online);
            outlet.power = meter.map(power);
            outlet.into()
        }
        Body::Switch { on } => SwitchDevice::new([SwitchChannel::new(1, *on)], &id, name, online).into(),
        Body::Light(light) => light_state(&id, name, online, light).into(),
        Body::Sensor(sensor) => sensor_state(&id, name, online, sensor).into(),
        Body::Radiator(radiator) => radiator_state(&id, name, online, radiator).into(),
        Body::Button { battery } => {
            let mut button = SceneControllerDevice::new(&id, name, online);
            (button.battery_low, button.battery_level) = (battery.is_low, battery.percent);
            button.into()
        }
    };
    DeviceStateRequest::new(id).with_state(state)
}

fn light_state(id: &str, name: &str, online: bool, light: &Light) -> LightDevice {
    let mut state = LightDevice::new(light.on, id, name, online);
    state.brightness = light.brightness.map(i32::from);
    match light.tone {
        Tone::White(kelvin) => state.color_temperature = kelvin.map(i32::from),
        Tone::Colour { hue, saturation } => state.color = Some(colour(hue.into(), saturation.into())),
        Tone::Effect => {}
    }
    state
}

fn sensor_state(id: &str, name: &str, online: bool, sensor: &Sensor) -> SensorDevice {
    let mut state = SensorDevice::new(id, name, online);
    (state.battery_low, state.battery_level) = (sensor.battery.is_low, sensor.battery.percent);
    state.motion_detected = sensor.motion;
    state.contact_open = sensor.open;
    state.leak_detected = sensor.leak;
    state.temperature = sensor.celsius;
    state.humidity = sensor.humidity;
    state
}

fn radiator_state(id: &str, name: &str, online: bool, radiator: &Radiator) -> ClimateDevice {
    let mut state = ClimateDevice::new(id, name, online);
    (state.battery_low, state.battery_level) = (radiator.battery.is_low, radiator.battery.percent);
    state.current_temperature = radiator.celsius;
    state.target_temperature = radiator.target;
    state.mode = Some(if radiator.is_off { OFF } else { HEAT }.to_owned());
    state.running_state = radiator.is_heating.map(|heats| if heats { HEAT } else { IDLE }.to_owned());
    state
}

fn power(meter: Meter) -> PowerSpec {
    let mut power = PowerSpec::new();
    power.power = meter.watts;
    power.voltage = meter.volts;
    power.current = meter.amperes;
    power.energy = meter.watt_hours;
    power
}

fn colour(hue: f64, saturation: f64) -> ColorValue {
    let [red, green, blue] = [5.0, 3.0, 1.0].map(|offset| {
        let position = (offset + hue / 60.0) % 6.0;
        let missing = position.min(4.0 - position).clamp(0.0, 1.0) * saturation / 100.0;
        ((1.0 - missing) * 255.0).round() as u8
    });
    ColorValue::new(red, green, blue).with_model(ColorModel::HueSaturation).with_hue(hue).with_saturation(saturation)
}

fn describe_battery(battery: &Battery) -> (Option<DiscoveredToggleFeature>, Option<DiscoveredNumericFeature>) {
    let low = battery.is_low.map(|_| flag("batteryLow", "Battery low"));
    (low, battery.percent.map(|_| measurement("batteryLevel", "Battery", "%")))
}

fn flag(key: &str, name: &str) -> DiscoveredToggleFeature {
    DiscoveredToggleFeature::new(key, name, false)
}

fn measurement(key: &str, name: &str, unit: &str) -> DiscoveredNumericFeature {
    DiscoveredNumericFeature::new(key, name, false).with_unit(unit)
}

fn setting(key: &str, name: &str, unit: &str, least: f64, most: f64) -> DiscoveredNumericFeature {
    DiscoveredNumericFeature::new(key, name, true).with_min_value(least).with_max_value(most).with_step(1.0).with_unit(unit)
}

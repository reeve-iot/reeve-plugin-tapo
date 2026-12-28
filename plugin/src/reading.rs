use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

const LONGEST_NAME: usize = 64;
const LONGEST_ID: usize = 64;
const USUAL_KELVINS: (u16, u16) = (2500, 6500);

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub id: String,
    pub wire_id: String,
    pub name: String,
    pub is_online: bool,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Outlet { sockets: Vec<Socket>, meter: Option<Meter> },
    Switch { on: bool },
    Light(Light),
    Sensor(Sensor),
    Radiator(Radiator),
    Button { battery: Battery },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Socket {
    pub number: i32,
    pub name: String,
    pub on: bool,
    pub wire_id: Option<String>,
    pub meter: Option<Meter>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meter {
    pub watts: Option<f64>,
    pub volts: Option<f64>,
    pub amperes: Option<f64>,
    pub watt_hours: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light {
    pub on: bool,
    pub brightness: Option<u8>,
    pub kelvins: Option<(u16, u16)>,
    pub has_colours: bool,
    pub tone: Tone,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    White(Option<u16>),
    Colour { hue: u16, saturation: u8 },
    Effect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Battery {
    pub is_low: Option<bool>,
    pub percent: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sensor {
    pub battery: Battery,
    pub motion: Option<bool>,
    pub open: Option<bool>,
    pub leak: Option<bool>,
    pub celsius: Option<f64>,
    pub humidity: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radiator {
    pub battery: Battery,
    pub celsius: Option<f64>,
    pub target: Option<f64>,
    pub range: (u8, u8),
    pub is_off: bool,
    pub is_heating: Option<bool>,
}

impl Meter {
    pub fn sum<'a>(meters: impl IntoIterator<Item = &'a Option<Meter>>) -> Option<Meter> {
        let meters: Vec<Meter> = meters.into_iter().copied().collect::<Option<_>>()?;
        let sum = |part: fn(&Meter) -> Option<f64>| meters.iter().map(part).sum::<Option<f64>>();
        (!meters.is_empty()).then(|| Meter {
            watts: sum(|meter| meter.watts),
            volts: meters[0].volts,
            amperes: sum(|meter| meter.amperes),
            watt_hours: sum(|meter| meter.watt_hours),
        })
    }
}

impl Reading {
    pub fn of_device(mac: &str, info: &Value) -> Option<Reading> {
        let on = info["device_on"].as_bool()?;
        let name = name(info);
        let family = info["type"].as_str().unwrap_or_default();
        let body = if info["brightness"].is_number() {
            Body::Light(light(info, on))
        } else if family.contains("SWITCH") {
            Body::Switch { on }
        } else {
            let socket = Socket { number: 1, name: name.clone(), on, wire_id: None, meter: None };
            Body::Outlet { sockets: vec![socket], meter: None }
        };
        Some(Reading { id: mac.to_owned(), wire_id: String::new(), name, is_online: true, body })
    }

    pub fn of_strip(mac: &str, info: &Value, children: &[Value]) -> Option<Reading> {
        let sockets: Vec<Socket> = children.iter().enumerate().filter_map(|(index, child)| socket(index, child)).collect();
        let mut numbers: Vec<i32> = sockets.iter().map(|socket| socket.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        (!sockets.is_empty() && numbers.len() == sockets.len()).then(|| Reading {
            id: mac.to_owned(),
            wire_id: String::new(),
            name: name(info),
            is_online: true,
            body: Body::Outlet { sockets, meter: None },
        })
    }

    pub fn of_hub_child(child: &Value) -> Option<Reading> {
        let wire_id = child["device_id"].as_str().filter(|id| id.len() <= LONGEST_ID)?.to_owned();
        let is_online = child["status"].as_str().is_none_or(|status| status == "online");
        let battery = Battery {
            is_low: child["at_low_battery"].as_bool(),
            percent: child["battery_percentage"].as_f64().filter(|percent| (0.0..=100.0).contains(percent)),
        };
        let body = if child["target_temp"].is_number() {
            Body::Radiator(radiator(child, battery))
        } else if let Some(on) = child["device_on"].as_bool() {
            Body::Switch { on }
        } else if child["model"].as_str().is_some_and(|model| model.starts_with("S200")) {
            Body::Button { battery }
        } else {
            let sensor = Sensor {
                battery,
                motion: child["detected"].as_bool(),
                open: child["open"].as_bool(),
                leak: child["water_leak_status"].as_str().map(|status| status == "water_leak"),
                celsius: celsius(child, "current_temp"),
                humidity: child["current_humidity"].as_f64(),
            };
            let measures = sensor != Sensor { battery, ..Sensor::default() };
            measures.then_some(Body::Sensor(sensor))?
        };
        Some(Reading { id: wire_id.to_ascii_lowercase(), wire_id, name: name(child), is_online, body })
    }
}

pub fn name(info: &Value) -> String {
    let nickname = info["nickname"].as_str().and_then(|text| STANDARD.decode(text).ok());
    let nickname = nickname.and_then(|bytes| String::from_utf8(bytes).ok()).filter(|name| !name.trim().is_empty());
    let model = || info["model"].as_str().map_or_else(|| "Tapo".to_owned(), |model| format!("Tapo {model}"));
    bounded(&nickname.unwrap_or_else(model))
}

pub fn bounded(name: &str) -> String {
    name.chars().take(LONGEST_NAME).collect()
}

fn socket(index: usize, child: &Value) -> Option<Socket> {
    let number = child["position"].as_i64().and_then(|position| i32::try_from(position).ok()).unwrap_or(index as i32 + 1);
    let has_name = child["nickname"].as_str().is_some_and(|name| !name.is_empty());
    Some(Socket {
        number,
        name: if has_name { name(child) } else { format!("Socket {number}") },
        on: child["device_on"].as_bool()?,
        wire_id: Some(child["device_id"].as_str()?.to_owned()),
        meter: None,
    })
}

fn light(info: &Value, on: bool) -> Light {
    let small = |key: &str| info[key].as_u64().and_then(|number| u16::try_from(number).ok());
    let kelvins = match info["color_temp_range"].as_array().map(Vec::as_slice) {
        Some([least, most]) => {
            let end = |value: &Value| value.as_u64().and_then(|kelvin| u16::try_from(kelvin).ok());
            end(least).zip(end(most)).filter(|(least, most)| least < most)
        }
        _ => info["color_temp"].is_number().then_some(USUAL_KELVINS),
    };
    let kelvin = small("color_temp").filter(|kelvin| *kelvin > 0);
    let colour = small("hue").zip(small("saturation"));
    let has_effect = ["lighting_effect", "segment_effect"].iter().any(|effect| info[*effect]["enable"] == 1)
        || info["dynamic_light_effect_enable"] == true;
    let tone = match (has_effect, kelvin, colour) {
        (true, _, _) => Tone::Effect,
        (_, None, Some((hue, saturation))) => Tone::Colour { hue, saturation: saturation.min(100) as u8 },
        _ => Tone::White(kelvin.filter(|_| kelvins.is_some())),
    };
    let brightness = small("brightness").and_then(|percent| u8::try_from(percent).ok()).filter(|percent| *percent <= 100);
    Light { on, brightness, kelvins, has_colours: colour.is_some(), tone }
}

fn radiator(child: &Value, battery: Battery) -> Radiator {
    let limit = |key: &str, usual: u8| child[key].as_u64().and_then(|limit| u8::try_from(limit).ok()).unwrap_or(usual);
    let states = child["trv_states"].as_array();
    Radiator {
        battery,
        celsius: celsius(child, "current_temp"),
        target: celsius(child, "target_temp"),
        range: (limit("min_control_temp", 5), limit("max_control_temp", 30)),
        is_off: child["frost_protection_on"] == true,
        is_heating: states.map(|states| states.iter().any(|state| state == "heating")),
    }
}

fn celsius(child: &Value, key: &str) -> Option<f64> {
    let degrees = child[key].as_f64()?;
    let is_fahrenheit = child["temp_unit"].as_str().is_some_and(|unit| unit.eq_ignore_ascii_case("fahrenheit"));
    Some(if is_fahrenheit { ((degrees - 32.0) / 1.8 * 10.0).round() / 10.0 } else { degrees })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read_light(info: Value) -> Light {
        let mut whole = json!({"device_on": true, "brightness": 40, "type": "SMART.TAPOBULB"});
        whole.as_object_mut().unwrap().extend(info.as_object().unwrap().clone());
        match Reading::of_device("mac", &whole).unwrap().body {
            Body::Light(light) => light,
            other => panic!("a light, not {other:?}"),
        }
    }

    #[test]
    fn a_light_shows_white_colour_or_an_effect() {
        let both = json!({"color_temp": 3000, "hue": 120, "saturation": 80});
        assert_eq!(read_light(both).tone, Tone::White(Some(3000)));

        let colour = json!({"color_temp": 0, "hue": 120, "saturation": 80});
        assert_eq!(read_light(colour).tone, Tone::Colour { hue: 120, saturation: 80 });

        let effect = json!({"color_temp": 0, "hue": 120, "saturation": 80, "lighting_effect": {"enable": 1}});
        assert_eq!(read_light(effect).tone, Tone::Effect);
    }

    #[test]
    fn a_light_with_one_fixed_white_has_no_colour_temperature() {
        let light = read_light(json!({"color_temp": 9000, "color_temp_range": [9000, 9000], "hue": 0, "saturation": 0}));

        assert_eq!((light.kelvins, light.tone), (None, Tone::White(None)));
    }

    #[test]
    fn a_sum_is_absent_while_one_socket_reports_nothing() {
        let meter = Meter { watts: Some(2.0), volts: Some(230.0), amperes: None, watt_hours: Some(5.0) };

        let sum = Meter::sum(&[Some(meter), Some(meter)]).unwrap();
        assert_eq!((sum.watts, sum.volts, sum.amperes, sum.watt_hours), (Some(4.0), Some(230.0), None, Some(10.0)));
        assert_eq!(Meter::sum(&[Some(meter), None]), None);
    }

    #[test]
    fn a_sensor_in_fahrenheit_is_reported_in_celsius() {
        let child = json!({"device_id": "80AB", "model": "T310", "current_temp": 68.0, "temp_unit": "fahrenheit", "current_humidity": 40});

        let reading = Reading::of_hub_child(&child).unwrap();

        assert_eq!(reading.id, "80ab");
        assert_eq!(reading.name, "Tapo T310");
        assert!(matches!(reading.body, Body::Sensor(Sensor { celsius: Some(20.0), humidity: Some(40.0), .. })), "{reading:?}");
    }

    #[test]
    fn a_hub_child_that_measures_nothing_known_is_left_out() {
        assert_eq!(Reading::of_hub_child(&json!({"device_id": "80AB", "model": "X1", "at_low_battery": false})), None);
    }

    #[test]
    fn a_strip_that_names_a_socket_twice_is_refused() {
        let socket = |id: &str| json!({"device_id": id, "device_on": true, "position": 1});

        assert!(Reading::of_strip("mac", &json!({}), &[socket("a"), socket("b")]).is_none());
    }
}

use std::collections::BTreeMap;

use reeve_plugin::records::{ColorValue, DeviceCommand, DeviceCommandValue};
use reeve_plugin::{Error, Result, codes};
use serde_json::{Value, json};

use crate::devices::{HEAT, OFF};
use crate::reading::{Body, Light, Radiator, Reading, Tone};

const KELVIN_TOLERANCE: u16 = 50;

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Sockets(BTreeMap<i32, bool>),
    Switch(bool),
    Light(Shade),
    Radiator { target: Option<u8>, heats: Option<bool> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shade {
    pub on: bool,
    pub brightness: Option<u8>,
    pub kelvin: Option<u16>,
    pub colour: Option<(u16, u8)>,
}

impl Change {
    pub fn from(command: &DeviceCommand, reading: &Reading) -> Result<Change> {
        if command.values.is_empty() {
            return Err(Error::coded(codes::INVALID_ARGUMENT, format!("The command for {} carries no value.", reading.name)));
        }
        let refuse = |value: &DeviceCommandValue| {
            Error::coded(codes::NOT_SUPPORTED, format!("{} does not take this value for {}.", reading.name, value.key))
        };
        match &reading.body {
            Body::Outlet { sockets, .. } => {
                let mut wanted = BTreeMap::new();
                for value in &command.values {
                    let number =
                        channel(&value.key, "outlet").filter(|number| sockets.iter().any(|socket| socket.number == *number));
                    let (number, on) = number.zip(value.bool_value).ok_or_else(|| refuse(value))?;
                    wanted.insert(number, on);
                }
                Ok(Change::Sockets(wanted))
            }
            Body::Switch { .. } => match &command.values[..] {
                [value] if channel(&value.key, "switch") == Some(1) => {
                    value.bool_value.map(Change::Switch).ok_or_else(|| refuse(value))
                }
                values => Err(refuse(&values[0])),
            },
            Body::Light(light) => shade(command, light, &reading.name, refuse).map(Change::Light),
            Body::Radiator(radiator) => heating(command, radiator, refuse),
            Body::Sensor(_) | Body::Button { .. } => Err(refuse(&command.values[0])),
        }
    }

    pub fn parts(&self) -> usize {
        match self {
            Change::Sockets(wanted) => wanted.len(),
            Change::Radiator { target, heats } => usize::from(target.is_some()) + usize::from(heats.is_some()),
            Change::Switch(_) | Change::Light(_) => 1,
        }
    }

    pub fn is_shown_by(&self, reading: &Reading) -> bool {
        match (self, &reading.body) {
            (Change::Sockets(wanted), Body::Outlet { sockets, .. }) => {
                wanted.iter().all(|(number, on)| sockets.iter().any(|socket| socket.number == *number && socket.on == *on))
            }
            (Change::Switch(wanted), Body::Switch { on }) => wanted == on,
            (Change::Light(shade), Body::Light(light)) => shade.is_shown_by(light),
            (Change::Radiator { target, heats }, Body::Radiator(radiator)) => {
                target.is_none_or(|target| radiator.target == Some(target.into()))
                    && heats.is_none_or(|heats| radiator.is_off != heats)
            }
            _ => false,
        }
    }
}

impl Shade {
    pub fn to_wire(self) -> Value {
        let mut wire = json!({"device_on": self.on});
        if let Some(brightness) = self.brightness {
            wire["brightness"] = json!(brightness);
        }
        if let Some(kelvin) = self.kelvin {
            wire["color_temp"] = json!(kelvin);
        }
        if let Some((hue, saturation)) = self.colour {
            wire["hue"] = json!(hue);
            wire["saturation"] = json!(saturation);
            wire["color_temp"] = json!(0);
        }
        wire
    }

    fn is_shown_by(self, light: &Light) -> bool {
        let has_kelvin =
            |wanted: u16| matches!(light.tone, Tone::White(Some(kelvin)) if kelvin.abs_diff(wanted) <= KELVIN_TOLERANCE);
        let has_colour =
            |wanted: (u16, u8)| matches!(light.tone, Tone::Colour { hue, saturation } if is_near((hue, saturation), wanted));
        light.on == self.on
            && self.brightness.is_none_or(|brightness| light.brightness == Some(brightness))
            && self.kelvin.is_none_or(has_kelvin)
            && self.colour.is_none_or(has_colour)
    }
}

fn is_near((hue, saturation): (u16, u8), (wanted_hue, wanted_saturation): (u16, u8)) -> bool {
    let turn = hue.abs_diff(wanted_hue) % 360;
    let is_grey = saturation == 0 && wanted_saturation == 0;
    saturation.abs_diff(wanted_saturation) <= 1 && (is_grey || turn.min(360 - turn) <= 1)
}

fn channel(key: &str, kind: &str) -> Option<i32> {
    key.strip_prefix(kind)?.strip_prefix(".channels[")?.strip_suffix("].isOn")?.parse().ok()
}

fn finite(value: &DeviceCommandValue) -> Option<f64> {
    value.number_value.filter(|number| number.is_finite())
}

fn shade(command: &DeviceCommand, light: &Light, name: &str, refuse: impl Fn(&DeviceCommandValue) -> Error) -> Result<Shade> {
    let mut shade = Shade { on: true, brightness: None, kelvin: None, colour: None };
    for value in &command.values {
        let is_taken = match value.key.as_str() {
            "light.isOn" => value.bool_value.map(|on| shade.on = on),
            "light.brightness" => finite(value)
                .filter(|_| light.brightness.is_some())
                .map(|percent| shade.brightness = Some(percent.round().clamp(1.0, 100.0) as u8)),
            "light.colorTemperature" => finite(value).zip(light.kelvins).map(|(kelvin, (least, most))| {
                shade.kelvin = Some(kelvin.round().clamp(least.into(), most.into()) as u16);
            }),
            "light.color" => value.color_value.as_ref().filter(|_| light.has_colours).map(|colour| {
                shade.colour = Some(hue_and_saturation(colour));
            }),
            _ => None,
        };
        is_taken.ok_or_else(|| refuse(value))?;
    }
    if shade.kelvin.is_some() && shade.colour.is_some() {
        let reason = format!("{name} shows either a colour or a colour temperature, not both at once.");
        return Err(Error::coded(codes::INVALID_ARGUMENT, reason));
    }
    Ok(if shade.on { shade } else { Shade { on: false, brightness: None, kelvin: None, colour: None } })
}

fn heating(command: &DeviceCommand, radiator: &Radiator, refuse: impl Fn(&DeviceCommandValue) -> Error) -> Result<Change> {
    let (mut target, mut heats) = (None, None);
    let (least, most) = radiator.range;
    for value in &command.values {
        let is_taken = match value.key.as_str() {
            "climate.targetTemperature" => {
                finite(value).map(|celsius| target = Some(celsius.round().clamp(least.into(), most.into()) as u8))
            }
            "climate.mode" => {
                let wanted = value.token_value.as_deref().filter(|mode| [HEAT, OFF].contains(mode));
                wanted.map(|mode| heats = Some(mode == HEAT))
            }
            _ => None,
        };
        is_taken.ok_or_else(|| refuse(value))?;
    }
    Ok(Change::Radiator { target, heats })
}

fn hue_and_saturation(colour: &ColorValue) -> (u16, u8) {
    let given = colour.hue.zip(colour.saturation).filter(|(hue, saturation)| hue.is_finite() && saturation.is_finite());
    let (hue, saturation) = given.unwrap_or_else(|| from_rgb(colour));
    ((hue.round() as i64).rem_euclid(360) as u16, saturation.round().clamp(0.0, 100.0) as u8)
}

fn from_rgb(colour: &ColorValue) -> (f64, f64) {
    let [red, green, blue] = [colour.red, colour.green, colour.blue].map(f64::from);
    let most = red.max(green).max(blue);
    let range = most - red.min(green).min(blue);
    if range == 0.0 {
        return (0.0, 0.0);
    }
    let sector = if most == red {
        (green - blue) / range
    } else if most == green {
        (blue - red) / range + 2.0
    } else {
        (red - green) / range + 4.0
    };
    ((sector * 60.0).rem_euclid(360.0), range / most * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_keeps_its_hue_and_saturation_whatever_its_brightness() {
        for (red, green, blue, expected) in
            [(255, 0, 0, (0, 100)), (0, 128, 0, (120, 100)), (127, 127, 255, (240, 50)), (9, 9, 9, (0, 0))]
        {
            assert_eq!(hue_and_saturation(&ColorValue::new(red, green, blue)), expected);
        }
        assert_eq!(hue_and_saturation(&ColorValue::new(0, 0, 0).with_hue(-30.0).with_saturation(120.0)), (330, 100));
    }

    #[test]
    fn hues_on_both_sides_of_red_are_near() {
        assert!(is_near((359, 100), (0, 100)));
        assert!(is_near((10, 0), (200, 0)));
        assert!(!is_near((357, 100), (0, 100)));
    }
}

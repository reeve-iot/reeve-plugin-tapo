use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

const UNKNOWN_METHOD: i64 = -1002;
const REFUSED: i64 = -1008;
const PAGE: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Plug,
    MeteredPlug,
    WallSwitch,
    Dimmer,
    WhiteBulb,
    Bulb,
    LightStrip,
    PowerStrip,
    Hub,
    Camera,
    KasaPlug,
    OldKasaPlug,
}

impl Model {
    pub const ALL: [Model; 12] = [
        Model::Plug,
        Model::MeteredPlug,
        Model::WallSwitch,
        Model::Dimmer,
        Model::WhiteBulb,
        Model::Bulb,
        Model::LightStrip,
        Model::PowerStrip,
        Model::Hub,
        Model::Camera,
        Model::KasaPlug,
        Model::OldKasaPlug,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Model::Plug => "P100",
            Model::MeteredPlug => "P110",
            Model::WallSwitch => "S500",
            Model::Dimmer => "S500D",
            Model::WhiteBulb => "L510",
            Model::Bulb => "L530",
            Model::LightStrip => "L930",
            Model::PowerStrip => "P304M",
            Model::Hub => "H100",
            Model::Camera => "C220",
            Model::KasaPlug => "KP125M",
            Model::OldKasaPlug => "HS110",
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            Model::Plug | Model::MeteredPlug | Model::PowerStrip => "SMART.TAPOPLUG",
            Model::WallSwitch | Model::Dimmer => "SMART.TAPOSWITCH",
            Model::WhiteBulb | Model::Bulb | Model::LightStrip => "SMART.TAPOBULB",
            Model::Hub => "SMART.TAPOHUB",
            Model::Camera => "SMART.IPCAMERA",
            Model::KasaPlug => "SMART.KASAPLUG",
            Model::OldKasaPlug => "IOT.SMARTPLUGSWITCH",
        }
    }

    fn components(self) -> &'static [&'static str] {
        match self {
            Model::Plug | Model::WallSwitch | Model::Camera | Model::KasaPlug | Model::OldKasaPlug => &["device"],
            Model::MeteredPlug => &["device", "energy_monitoring"],
            Model::Dimmer | Model::WhiteBulb => &["device", "brightness"],
            Model::Bulb | Model::LightStrip => &["device", "brightness", "color", "color_temperature"],
            Model::PowerStrip => &["device", "control_child", "child_device", "energy_monitoring"],
            Model::Hub => &["device", "control_child", "child_device"],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Obedience {
    #[default]
    Obeys,
    Refuses,
    Ignores,
}

pub struct Face {
    model: Model,
    pub info: Value,
    pub children: Vec<Value>,
    pub meter: Value,
    pub usage: Value,
    pub logs: Vec<Value>,
    pub refuses_logs_of: Option<Value>,
    pub empty_looks_at_logs: u32,
    pub next_answer: Option<Value>,
    pub obedience: Obedience,
    pub obeys_only: Option<usize>,
}

impl Face {
    pub fn new(model: Model, mac: &str, nickname: &str) -> Face {
        let mut info = json!({
            "device_id": format!("80{}", mac.replace('-', "")),
            "fw_ver": "1.4.8 Build 260601 Rel.120000",
            "hw_ver": "1.0",
            "mac": mac,
            "model": model.name(),
            "nickname": STANDARD.encode(nickname),
            "type": model.family(),
        });
        if !matches!(model, Model::PowerStrip | Model::Hub | Model::Camera) {
            info["device_on"] = json!(false);
        }
        if model.components().contains(&"brightness") {
            info["brightness"] = json!(50);
        }
        if model.components().contains(&"color") {
            merge(&mut info, &json!({"hue": 0, "saturation": 100, "color_temp": 2700, "color_temp_range": [2500, 6500]}));
        }
        if model == Model::LightStrip {
            info["lighting_effect"] = json!({"id": "", "name": "", "enable": 0, "brightness": 0, "custom": 0});
        }
        Face {
            model,
            info,
            children: children(model),
            meter: json!({"current_ma": 435, "energy_mwh": 1_200_000, "energy_wh": 1200, "power_mw": 98_500, "voltage_mv": 230_400}),
            usage: json!({
                "current_power": 98_400, "local_time": "2026-12-01 10:00:00", "today_energy": 512, "month_energy": 9100,
                "today_runtime": 300, "month_runtime": 5000,
            }),
            logs: Vec::new(),
            refuses_logs_of: None,
            empty_looks_at_logs: 0,
            next_answer: None,
            obedience: Obedience::default(),
            obeys_only: None,
        }
    }

    pub fn child(&mut self, name: &str) -> &mut Value {
        let nickname = STANDARD.encode(name);
        let found = self.children.iter_mut().find(|child| child["nickname"] == nickname.as_str());
        found.unwrap_or_else(|| panic!("no child is named {name}"))
    }

    pub fn answer(&mut self, request: &Value) -> Value {
        if let Some(answer) = self.next_answer.take() {
            return answer;
        }
        if self.model == Model::OldKasaPlug {
            return json!({});
        }
        let outcome = match request["method"].as_str() {
            Some("control_child") => self.control_child(&request["params"]),
            Some(method) => self.own(method, &request["params"]),
            None => Err(REFUSED),
        };
        reply(outcome)
    }

    fn own(&mut self, method: &str, params: &Value) -> Result<Value, i64> {
        match method {
            "component_nego" => {
                let components: Vec<Value> = self.model.components().iter().map(|id| json!({"id": id, "ver_code": 1})).collect();
                Ok(json!({"component_list": components}))
            }
            "get_device_info" => Ok(self.info.clone()),
            "set_device_info" => {
                let obedience = self.next_obedience();
                set(&mut self.info, params, obedience)
            }
            "get_emeter_data" if self.model == Model::MeteredPlug => Ok(self.meter.clone()),
            "get_energy_usage" if self.model == Model::MeteredPlug => Ok(self.usage.clone()),
            "get_child_device_list" if self.model.components().contains(&"child_device") => {
                let start = params["start_index"].as_u64().unwrap_or(0) as usize;
                let page: Vec<Value> = self.children.iter().skip(start).take(PAGE).cloned().collect();
                Ok(json!({"child_device_list": page, "start_index": start, "sum": self.children.len()}))
            }
            _ => Err(UNKNOWN_METHOD),
        }
    }

    fn next_obedience(&mut self) -> Obedience {
        match &mut self.obeys_only {
            Some(0) => Obedience::Refuses,
            Some(left) => {
                *left -= 1;
                self.obedience
            }
            None => self.obedience,
        }
    }

    fn control_child(&mut self, params: &Value) -> Result<Value, i64> {
        let index = self.children.iter().position(|child| child["device_id"] == params["device_id"]).ok_or(REFUSED)?;
        let requests = params["requestData"]["params"]["requests"].as_array().ok_or(REFUSED)?;
        let mut responses = Vec::new();
        for request in requests {
            let method = request["method"].as_str().ok_or(REFUSED)?;
            let mut response = reply(self.of_child(index, method, &request["params"]));
            response["method"] = json!(method);
            responses.push(response);
        }
        Ok(json!({"responseData": {"result": {"responses": responses}}}))
    }

    fn of_child(&mut self, index: usize, method: &str, params: &Value) -> Result<Value, i64> {
        match method {
            "get_device_info" => Ok(self.children[index].clone()),
            "set_device_info" => {
                let obedience = self.next_obedience();
                set(&mut self.children[index], params, obedience)
            }
            "get_emeter_data" if self.model == Model::PowerStrip => Ok(self.meter.clone()),
            "get_energy_usage" if self.model == Model::PowerStrip => Ok(self.usage.clone()),
            "get_trigger_logs" if self.refuses_logs_of.as_ref() != Some(&self.children[index]["device_id"]) => {
                let size = params["page_size"].as_u64().unwrap_or(0) as usize;
                let start = params["start_id"].as_u64().filter(|start| *start > 0).unwrap_or(u64::MAX);
                let is_wanted = |log: &&Value| log["id"].as_u64().is_some_and(|id| id <= start);
                let size = if self.empty_looks_at_logs > 0 { 0 } else { size };
                self.empty_looks_at_logs = self.empty_looks_at_logs.saturating_sub(1);
                let logs: Vec<Value> = self.logs.iter().rev().filter(is_wanted).take(size).cloned().collect();
                let newest = logs.first().map_or(json!(0), |log| log["id"].clone());
                Ok(json!({"start_id": newest, "sum": self.logs.len(), "logs": logs}))
            }
            _ => Err(UNKNOWN_METHOD),
        }
    }
}

fn reply(outcome: Result<Value, i64>) -> Value {
    match outcome {
        Ok(Value::Null) => json!({"error_code": 0}),
        Ok(result) => json!({"error_code": 0, "result": result}),
        Err(code) => json!({"error_code": code}),
    }
}

fn set(target: &mut Value, params: &Value, obedience: Obedience) -> Result<Value, i64> {
    match obedience {
        Obedience::Obeys => merge(target, params),
        Obedience::Ignores => {}
        Obedience::Refuses => return Err(REFUSED),
    }
    Ok(Value::Null)
}

fn merge(target: &mut Value, source: &Value) {
    if let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) {
        target.extend(source.iter().map(|(key, value)| (key.clone(), value.clone())));
    }
}

fn children(model: Model) -> Vec<Value> {
    match model {
        Model::PowerStrip => (1..=4).map(socket).collect(),
        Model::Hub => vec![
            sensor("01", "T100", "Hall motion", json!({"detected": false})),
            sensor("02", "T110", "Front door", json!({"open": false})),
            sensor("03", "T300", "Washing machine", json!({"in_alarm": false, "water_leak_status": "normal"})),
            sensor(
                "04",
                "T315",
                "Cellar",
                json!({
                    "current_temp": 18.4, "current_temp_exception": 0.0, "current_humidity": 61, "current_humidity_exception": 0,
                    "temp_unit": "celsius", "battery_percentage": 80,
                }),
            ),
            sensor(
                "05",
                "KE100",
                "Radiator",
                json!({
                    "child_protection": false, "current_temp": 20.5, "frost_protection_on": false, "location": "",
                    "max_control_temp": 30, "min_control_temp": 5, "target_temp": 21.0, "temp_offset": 0,
                    "temp_unit": "celsius", "trv_states": ["heating"],
                }),
            ),
            sensor("06", "S200B", "Bedside button", json!({})),
            sensor("07", "S210", "Ceiling light", json!({"device_on": false})),
        ],
        _ => Vec::new(),
    }
}

fn socket(position: usize) -> Value {
    json!({
        "device_id": format!("8000000000000000000000000000000000000304{position:02}"),
        "device_on": false,
        "model": "P304M",
        "nickname": STANDARD.encode(format!("Socket {position}")),
        "position": position,
        "slot_number": 4,
        "type": "SMART.TAPOPLUG",
    })
}

fn sensor(id: &str, model: &str, name: &str, own: Value) -> Value {
    let mut common: Map<String, Value> = [
        ("at_low_battery", json!(false)),
        ("avatar", json!("")),
        ("bind_count", json!(1)),
        ("category", json!("subg.trigger")),
        ("device_id", json!(format!("802E0000000000000000000000000000000000{id}"))),
        ("fw_ver", json!("1.12.0 Build 230512 Rel.103040")),
        ("hw_id", json!("0123456789ABCDEF0123456789ABCDEF")),
        ("hw_ver", json!("1.0")),
        ("jamming_rssi", json!(-113)),
        ("jamming_signal_level", json!(1)),
        ("lastOnboardingTimestamp", json!(1_700_000_000)),
        ("mac", json!(format!("F0A7310000{id}"))),
        ("model", json!(model)),
        ("nickname", json!(STANDARD.encode(name))),
        ("oem_id", json!("FEDCBA9876543210FEDCBA9876543210")),
        ("parent_device_id", json!("8000000000000000000000000000000000000100")),
        ("region", json!("Europe/London")),
        ("report_interval", json!(16)),
        ("rssi", json!(-45)),
        ("signal_level", json!(3)),
        ("specs", json!("EU")),
        ("status", json!("online")),
        ("status_follow_edge", json!(false)),
        ("type", json!("SMART.TAPOSENSOR")),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    common.extend(own.as_object().cloned().unwrap_or_default());
    Value::Object(common)
}

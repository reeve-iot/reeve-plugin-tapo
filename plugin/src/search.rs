use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};

use if_addrs::IfAddr;
use serde_json::Value;
use tapo::{ApiClient, StreamExt as _};
use tokio::task::JoinSet;

use crate::config::Config;
use crate::session::Kind;
use crate::trouble::Trouble;

const MOST_ANSWERS: usize = 256;
const MOST_BROADCASTS: usize = 16;
const HTTP_PORT: u16 = 80;

#[cfg(not(test))]
const LISTENING_SECONDS: u64 = 7;
#[cfg(test)]
const LISTENING_SECONDS: u64 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub ip: IpAddr,
    pub address: String,
    pub kind: Kind,
    pub trouble: Option<Trouble>,
}

#[derive(Debug, Default)]
pub struct Search {
    pub found: Vec<Found>,
    pub troubles: Vec<String>,
}

pub async fn search(config: &Config) -> Search {
    let mut search = Search::default();
    let mut asked = JoinSet::new();
    let mut listed = Vec::new();
    for name in &config.addresses {
        match resolve(name).await {
            Some(ip) => listed.push(ip),
            None => search.troubles.push(format!("{name}: the name cannot be resolved.")),
        }
    }
    let broadcasts = if config.searches { broadcasts() } else { Vec::new() };
    for target in broadcasts.into_iter().map(IpAddr::V4).chain(listed.iter().copied()) {
        asked.spawn(ask(target));
    }
    let mut by_ip = BTreeMap::new();
    let mut is_cut_off = false;
    while let Some(answers) = asked.join_next().await {
        match answers {
            Ok(Ok(answers)) => {
                is_cut_off |= answers.len() >= MOST_ANSWERS;
                by_ip.extend(answers.into_iter().map(|found| (found.ip, found)));
            }
            Ok(Err(reason)) => search.troubles.push(format!("The search failed: {reason}.")),
            Err(_) => {}
        }
    }
    for ip in listed {
        let unannounced = Found { ip, address: ip.to_string(), kind: Kind::default(), trouble: None };
        by_ip.entry(ip).or_insert(unannounced);
    }
    if is_cut_off {
        search.troubles.push(format!("The search was cut off after {MOST_ANSWERS} answers; look for what sends them."));
    }
    search.found = by_ip.into_values().collect();
    search
}

async fn ask(target: IpAddr) -> Result<Vec<Found>, String> {
    let mut answers = ApiClient::discover_devices_raw(target.to_string(), LISTENING_SECONDS)
        .await
        .map_err(|_| format!("{target} cannot be asked"))?;
    let mut found = Vec::new();
    let mut count = 0;
    while let Some(answer) = answers.next().await {
        count += 1;
        found.extend(answer.ok().and_then(|answer| read(answer.ip, &answer.message)));
        if count == MOST_ANSWERS {
            break;
        }
    }
    Ok(found)
}

fn read(ip: IpAddr, message: &Value) -> Option<Found> {
    let result = &message["result"];
    let family = result["device_type"].as_str()?;
    let is_served = ["SMART.TAPOPLUG", "SMART.TAPOSWITCH", "SMART.TAPOBULB", "SMART.TAPOHUB"].contains(&family);
    let scheme = &result["mgt_encrypt_schm"];
    if !is_served || result["factory_default"] == true || scheme["is_support_https"] == true {
        return None;
    }
    let port = scheme["http_port"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0);
    let address = match port {
        Some(port) if port != HTTP_PORT => format!("{ip}:{port}"),
        _ => ip.to_string(),
    };
    let offers_only_the_old_login = scheme["encrypt_type"] == "AES";
    Some(Found {
        ip,
        address,
        kind: Kind::announced(family, result["device_model"].as_str().unwrap_or_default()),
        trouble: offers_only_the_old_login
            .then(|| Trouble::Unsupported("its firmware offers only the old login; update it in the Tapo app".to_owned())),
    })
}

async fn resolve(name: &str) -> Option<IpAddr> {
    if let Ok(ip) = name.parse() {
        return Some(ip);
    }
    let addresses = tokio::net::lookup_host((name, HTTP_PORT)).await.ok()?;
    addresses.map(|address| address.ip()).find(IpAddr::is_ipv4)
}

fn broadcasts() -> Vec<Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let mut broadcasts = vec![Ipv4Addr::BROADCAST];
    broadcasts.extend(interfaces.into_iter().filter(|interface| !interface.is_loopback()).filter_map(|interface| {
        match interface.addr {
            IfAddr::V4(address) => address.broadcast,
            IfAddr::V6(_) => None,
        }
    }));
    broadcasts.sort_unstable();
    broadcasts.dedup();
    broadcasts.reverse();
    broadcasts.truncate(MOST_BROADCASTS);
    broadcasts
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 30));

    fn announced(family: &str, model: &str, scheme: Value) -> Option<Found> {
        read(IP, &json!({"result": {"device_type": family, "device_model": model, "mgt_encrypt_schm": scheme}}))
    }

    #[test]
    fn an_announcement_names_the_kind_and_the_port() {
        let strip = announced("SMART.TAPOPLUG", "P304M(UK)", json!({"encrypt_type": "TPAP", "http_port": 80})).unwrap();
        assert_eq!((strip.kind, strip.address.as_str()), (Kind::Strip, "192.0.2.30"));

        let hub = announced("SMART.TAPOHUB", "H100(EU)", json!({"encrypt_type": "KLAP", "http_port": 8080})).unwrap();
        assert_eq!((hub.kind, hub.address.as_str()), (Kind::Hub, "192.0.2.30:8080"));
    }

    #[test]
    fn a_device_that_offers_only_the_old_login_is_named() {
        let plug = announced("SMART.TAPOPLUG", "P100(EU)", json!({"encrypt_type": "AES", "http_port": 80})).unwrap();

        assert!(matches!(plug.trouble, Some(Trouble::Unsupported(_))));
    }

    #[test]
    fn what_is_no_plug_switch_light_or_hub_is_left_alone() {
        assert_eq!(announced("SMART.IPCAMERA", "C220(EU)", json!({"is_support_https": true})), None);
        assert_eq!(announced("SMART.TAPOHUB", "H200(EU)", json!({"is_support_https": true})), None);
        assert_eq!(announced("IOT.SMARTPLUGSWITCH", "HS110(EU)", json!({"encrypt_type": "KLAP"})), None);
        assert_eq!(read(IP, &json!("junk")), None);
    }
}

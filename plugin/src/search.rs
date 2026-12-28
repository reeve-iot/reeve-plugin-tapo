use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::Arc;

use serde_json::Value;
use tapo::{ApiClient, StreamExt as _};
use tokio::task::JoinSet;

use crate::addresses::{Neighbourhood, may_be_a_device};
use crate::config::Config;
use crate::reading::bounded;
use crate::session::Kind;
use crate::trouble::Trouble;

const MOST_ANSWERS: usize = 256;
const MOST_BROADCASTS: usize = 16;
#[cfg(not(test))]
const HTTP_PORT: u16 = 80;
#[cfg(test)]
const HTTP_PORT: u16 = 8080;
const SERVED: [&str; 4] = ["SMART.TAPOPLUG", "SMART.TAPOSWITCH", "SMART.TAPOBULB", "SMART.TAPOHUB"];

#[cfg(not(test))]
const LISTENING_SECONDS: u64 = 7;
#[cfg(test)]
const LISTENING_SECONDS: u64 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub address: SocketAddrV4,
    pub kind: Kind,
    pub is_served: bool,
    pub has_answered: bool,
    pub trouble: Option<Trouble>,
}

#[derive(Debug, Default)]
pub struct Search {
    pub found: Vec<Found>,
    pub troubles: Vec<String>,
}

pub async fn search(config: &Config) -> Search {
    let mut search = Search::default();
    let neighbourhood = Arc::new(Neighbourhood::of_this_machine());
    let mut asked = JoinSet::new();
    let mut listed = Vec::new();
    for name in &config.addresses {
        match resolve(name).await {
            Some(ip) if may_be_a_device(ip) && !neighbourhood.names_a_whole_network(ip) => listed.push(ip),
            Some(_) => search.troubles.push(format!("{name}: this is an address that no device can have.")),
            None => search.troubles.push(format!("{name}: the name cannot be resolved.")),
        }
    }
    for ip in &listed {
        asked.spawn(ask(*ip, None));
    }
    if config.searches {
        for broadcast in broadcasts(&neighbourhood) {
            asked.spawn(ask(broadcast, Some(neighbourhood.clone())));
        }
    }
    let mut by_ip = BTreeMap::new();
    let mut is_cut_off = false;
    while let Some(answers) = asked.join_next().await {
        match answers {
            Ok(Ok((found, was_cut_off))) => {
                is_cut_off |= was_cut_off;
                by_ip.extend(found.into_iter().map(|found| (*found.address.ip(), found)));
            }
            Ok(Err(reason)) => search.troubles.push(format!("The search failed: {reason}.")),
            Err(_) => {}
        }
    }
    by_ip.retain(|ip, found| listed.contains(ip) || found.is_served);
    for ip in listed {
        let address = SocketAddrV4::new(ip, HTTP_PORT);
        let unannounced = Found { address, kind: Kind::default(), is_served: true, has_answered: false, trouble: None };
        by_ip.entry(ip).or_insert(unannounced);
    }
    if is_cut_off {
        search.troubles.push(format!("The search was cut off after {MOST_ANSWERS} answers; look for what sends them."));
    }
    search.found = by_ip.into_values().collect();
    search
}

async fn ask(target: Ipv4Addr, neighbourhood: Option<Arc<Neighbourhood>>) -> Result<(Vec<Found>, bool), String> {
    let mut answers = ApiClient::discover_devices_raw(target.to_string(), LISTENING_SECONDS)
        .await
        .map_err(|_| format!("{target} cannot be asked"))?;
    let mut found = Vec::new();
    let mut count = 0;
    while let Some(answer) = answers.next().await {
        count += 1;
        if let Ok(answer) = answer
            && let IpAddr::V4(ip) = answer.ip
            && may_be_a_device(ip)
            && neighbourhood.as_ref().map_or(ip == target, |own| own.holds(ip))
        {
            found.extend(read(ip, &answer.message));
        }
        if count == MOST_ANSWERS {
            return Ok((found, true));
        }
    }
    Ok((found, false))
}

fn read(ip: Ipv4Addr, message: &Value) -> Option<Found> {
    let result = &message["result"];
    let family = result["device_type"].as_str()?;
    let model = &bounded(result["device_model"].as_str().unwrap_or_default());
    let scheme = &result["mgt_encrypt_schm"];
    let number = |value: &Value| value.as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0);
    let port = number(&scheme["http_port"]).unwrap_or(HTTP_PORT);
    let is_served = SERVED.contains(&family) && scheme["is_support_https"] != true;
    let tpap = &result["tpap"];
    let is_other_tpap = tpap["tls"].as_u64().is_some_and(|tls| tls != 0) || number(&tpap["port"]).is_some_and(|own| own != port);
    let trouble = if let Some(foreign) = foreign(family, model) {
        Some(foreign)
    } else if !is_served {
        Some(not_served(model))
    } else if result["factory_default"] == true {
        Some(Trouble::Unsupported("it is not set up; set it up in the Tapo app".to_owned()))
    } else if scheme["encrypt_type"] == "AES" {
        Some(Trouble::Unsupported("its firmware offers only the old login; update it in the Tapo app".to_owned()))
    } else if scheme["encrypt_type"] == "TPAP" && is_other_tpap {
        Some(Trouble::Unsupported("it asks for a kind of TPAP login that is not supported".to_owned()))
    } else {
        None
    };
    let is_served = is_served && result["factory_default"] != true;
    Some(Found {
        address: SocketAddrV4::new(ip, port),
        kind: Kind::announced(family, model),
        is_served,
        has_answered: true,
        trouble,
    })
}

pub fn foreign(family: &str, model: &str) -> Option<Trouble> {
    if family.contains(".KASA") || family.starts_with("IOT.") {
        return Some(Trouble::OtherPlugin);
    }
    (!SERVED.contains(&family)).then(|| not_served(&bounded(model)))
}

fn not_served(model: &str) -> Trouble {
    Trouble::Unsupported(format!("it is a {model}, which is not a plug, switch, light or hub that this plugin serves"))
}

async fn resolve(name: &str) -> Option<Ipv4Addr> {
    if let Ok(ip) = name.parse() {
        return Some(ip);
    }
    let mut addresses = tokio::net::lookup_host((name, HTTP_PORT)).await.ok()?;
    addresses.find_map(|address| match address.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    })
}

fn broadcasts(neighbourhood: &Neighbourhood) -> Vec<Ipv4Addr> {
    let mut broadcasts = vec![Ipv4Addr::BROADCAST];
    broadcasts.extend(neighbourhood.broadcasts());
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

    const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 30);

    fn announced(family: &str, model: &str, scheme: Value) -> Option<Found> {
        read(IP, &json!({"result": {"device_type": family, "device_model": model, "mgt_encrypt_schm": scheme}}))
    }

    #[test]
    fn an_announcement_names_the_kind_and_the_port() {
        let strip = announced("SMART.TAPOPLUG", "P304M(UK)", json!({"encrypt_type": "TPAP", "http_port": 80})).unwrap();
        assert_eq!((strip.kind, strip.address.port()), (Kind::Strip, 80));

        let hub = announced("SMART.TAPOHUB", "H100(EU)", json!({"encrypt_type": "KLAP", "http_port": 8080})).unwrap();
        assert_eq!((hub.kind, hub.address.port()), (Kind::Hub, 8080));
    }

    #[test]
    fn a_device_that_offers_only_the_old_login_is_named() {
        let plug = announced("SMART.TAPOPLUG", "P100(EU)", json!({"encrypt_type": "AES", "http_port": 80})).unwrap();

        assert!(matches!(plug.trouble, Some(Trouble::Unsupported(_))));
    }

    #[test]
    fn what_this_plugin_does_not_serve_is_named() {
        let foreign = |family: &str, scheme: Value| announced(family, "X1", scheme).unwrap();
        for (family, scheme) in
            [("SMART.IPCAMERA", json!({"is_support_https": true})), ("SMART.TAPOHUB", json!({"is_support_https": true}))]
        {
            let found = foreign(family, scheme);
            assert!(matches!(found.trouble, Some(Trouble::Unsupported(_))) && !found.is_served, "{family}");
        }
        for family in ["IOT.SMARTPLUGSWITCH", "SMART.KASAPLUG"] {
            assert_eq!(foreign(family, json!({"encrypt_type": "KLAP"})).trouble, Some(Trouble::OtherPlugin));
        }
        assert_eq!(read(IP, &json!("junk")), None);
    }
}

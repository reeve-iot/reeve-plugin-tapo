use std::net::Ipv4Addr;

use if_addrs::IfAddr;

const PLATFORM_SERVICE: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);

pub fn may_be_a_device(ip: Ipv4Addr) -> bool {
    let [first, second, third, _] = ip.octets();
    let is_shared = first == 100 && (64..128).contains(&second);
    let is_reserved = first == 0 || first >= 224 || (first, second, third) == (192, 0, 0);
    is_simulated(ip) || !(ip.is_loopback() || ip.is_link_local() || is_shared || is_reserved || ip == PLATFORM_SERVICE)
}

#[cfg(not(test))]
fn is_simulated(_: Ipv4Addr) -> bool {
    false
}

#[cfg(test)]
pub fn is_simulated(ip: Ipv4Addr) -> bool {
    ip.is_loopback() && ip.octets()[1] >= 128
}

#[derive(Debug, Default)]
pub struct Neighbourhood(Vec<(Ipv4Addr, Ipv4Addr)>);

impl Neighbourhood {
    pub fn of_this_machine() -> Neighbourhood {
        let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
        let networks = interfaces.into_iter().filter_map(|interface| match interface.addr {
            IfAddr::V4(address) => Some((address.ip, address.netmask)),
            IfAddr::V6(_) => None,
        });
        Neighbourhood(networks.filter(|(ip, _)| !ip.is_loopback()).collect())
    }

    pub fn holds(&self, ip: Ipv4Addr) -> bool {
        let is_near = self.0.iter().any(|(own, mask)| own & mask == ip & mask);
        is_near && !self.0.iter().any(|(own, _)| *own == ip) && !self.names_a_whole_network(ip)
    }

    pub fn names_a_whole_network(&self, ip: Ipv4Addr) -> bool {
        self.broadcasts().any(|broadcast| broadcast == ip) || self.wide().any(|(own, mask)| own & mask == ip)
    }

    pub fn broadcasts(&self) -> impl Iterator<Item = Ipv4Addr> {
        self.wide().map(|(own, mask)| own | !mask)
    }

    fn wide(&self) -> impl Iterator<Item = (Ipv4Addr, Ipv4Addr)> {
        self.0.iter().copied().filter(|(_, mask)| mask.to_bits().count_zeros() > 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn only_addresses_of_a_local_network_may_be_devices() {
        for refused in [
            "127.0.0.1",
            "169.254.169.254",
            "169.254.1.1",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "224.0.0.251",
            "255.255.255.255",
            "192.0.0.192",
            "168.63.129.16",
        ] {
            assert!(!may_be_a_device(ip(refused)), "{refused}");
        }
        for allowed in ["192.0.2.30", "10.1.2.3", "172.16.0.9", "100.63.0.1", "100.128.0.1"] {
            assert!(may_be_a_device(ip(allowed)), "{allowed}");
        }
    }

    #[test]
    fn a_neighbour_is_a_single_address_of_an_own_network() {
        let own = Neighbourhood(vec![(ip("192.0.2.10"), ip("255.255.255.0")), (ip("10.0.0.5"), ip("255.255.255.255"))]);

        assert!(own.holds(ip("192.0.2.77")));
        for foreign in ["203.0.113.5", "192.0.2.10", "192.0.2.255", "192.0.2.0", "10.0.0.6"] {
            assert!(!own.holds(ip(foreign)), "{foreign}");
        }
        assert_eq!(own.broadcasts().collect::<Vec<_>>(), [ip("192.0.2.255")]);
    }
}

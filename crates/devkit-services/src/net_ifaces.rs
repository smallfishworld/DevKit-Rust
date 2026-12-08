use serde::Serialize;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};

#[derive(Debug, Clone, Serialize)]
pub struct LocalIpv4 {
    pub address: String,
    pub name: String,
    #[serde(skip_serializing)]
    pub is_loopback: bool,
}

fn is_link_local(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 169 && octets[1] == 254
}

fn ip_priority(ip: Ipv4Addr, is_loopback: bool) -> u8 {
    if is_loopback {
        return 3;
    }
    if is_link_local(ip) {
        return 2;
    }
    if ip.is_private() {
        return 0;
    }
    1
}

/// 枚举本机所有有效 IPv4 网卡地址（优先私有局域网 IP，末尾保留 127.0.0.1 Loopback）
pub fn list_local_ipv4() -> Vec<LocalIpv4> {
    let mut seen = HashSet::new();
    let mut items: Vec<(u8, LocalIpv4)> = Vec::new();

    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V4(v4) = iface.ip() {
                if v4.is_unspecified() {
                    continue;
                }
                let addr_str = v4.to_string();
                if !seen.insert(addr_str.clone()) {
                    continue;
                }
                let is_loopback = v4.is_loopback() || iface.is_loopback();
                let prio = ip_priority(v4, is_loopback);
                let name = if iface.name.trim().is_empty() {
                    if is_loopback {
                        "Loopback".to_string()
                    } else {
                        "LAN".to_string()
                    }
                } else {
                    iface.name
                };
                items.push((
                    prio,
                    LocalIpv4 {
                        address: addr_str,
                        name,
                        is_loopback,
                    },
                ));
            }
        }
    }

    if !seen.contains("127.0.0.1") {
        items.push((
            3,
            LocalIpv4 {
                address: "127.0.0.1".into(),
                name: "Loopback".into(),
                is_loopback: true,
            },
        ));
    }

    items.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.1.address.cmp(&b.1.address))
    });

    items.into_iter().map(|(_, item)| item).collect()
}

/// 探测本机默认出口局域网 IPv4（不发包，仅查系统路由表），不可用时回退首个非回环 IPv4
pub fn detect_egress_ipv4(ips: &[LocalIpv4]) -> String {
    for target in ["223.5.5.5:53", "8.8.8.8:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    if let IpAddr::V4(v4) = addr.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            return v4.to_string();
                        }
                    }
                }
            }
        }
    }
    ips.iter()
        .find(|ip| !ip.is_loopback)
        .map(|ip| ip.address.clone())
        .unwrap_or_else(|| "127.0.0.1".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_ipv4_with_loopback_last() {
        let ips = list_local_ipv4();
        assert!(!ips.is_empty());
        assert!(ips.iter().any(|ip| ip.address == "127.0.0.1"));
        if ips.len() > 1 {
            // 非回环网卡必须排在 Loopback 之前
            assert!(!ips[0].is_loopback);
        }
        let egress = detect_egress_ipv4(&ips);
        assert!(!egress.is_empty());
    }
}

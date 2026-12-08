//! Finds the computer's network connections (Ethernet, Wi-Fi, phone tethering...).

use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr};

#[derive(Clone, Debug, Serialize)]
pub struct Network {
    /// stable id (the system's adapter name)
    pub id: String,
    /// friendly name such as "Wi-Fi" or "Ethernet 2"
    pub name: String,
    pub ip: Ipv4Addr,
    /// "wifi", "ethernet", "phone", "other"
    pub kind: String,
    /// has a default gateway, so it can probably reach the internet
    pub internet: bool,
}

impl Network {
    pub fn ip_addr(&self) -> IpAddr {
        IpAddr::V4(self.ip)
    }
}

pub fn list_networks() -> Vec<Network> {
    let mut out = Vec::new();
    for iface in netdev::get_interfaces() {
        if iface.is_loopback() || !iface.is_up() {
            continue;
        }
        let name = iface
            .friendly_name
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| iface.name.clone());
        let lname = format!(
            "{} {}",
            name.to_lowercase(),
            iface.description.clone().unwrap_or_default().to_lowercase()
        );
        // skip virtual adapters that never reach the internet on their own
        if ["virtualbox", "vmware", "hyper-v", "vethernet", "loopback", "docker", "wsl", "bluetooth"]
            .iter()
            .any(|w| lname.contains(w))
        {
            continue;
        }
        let wireless = matches!(iface.if_type, netdev::interface::types::InterfaceType::Wireless80211);
        let kind = if !wireless
            && (lname.contains("rndis") || lname.contains("android") || lname.contains("iphone")
                || lname.contains("tether") || lname.contains("mobile") || lname.contains("usb"))
        {
            "phone"
        } else if wireless
            || lname.contains("wi-fi")
            || lname.contains("wifi")
            || lname.contains("wlan")
            || lname.contains("wireless")
        {
            "wifi"
        } else if lname.contains("ethernet") || lname.starts_with("eth") || lname.starts_with("en") {
            "ethernet"
        } else {
            "other"
        };
        for net in &iface.ipv4 {
            let ip = net.addr();
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
                continue;
            }
            out.push(Network {
                id: if iface.ipv4.len() > 1 { format!("{}#{}", iface.name, ip) } else { iface.name.clone() },
                name: name.clone(),
                ip,
                kind: kind.to_string(),
                internet: iface.gateway.is_some(),
            });
        }
    }
    out
}

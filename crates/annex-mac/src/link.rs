//! What kind of link reaches the PC: asks the routing table which interface
//! carries traffic to its address, then which hardware port that is.

use std::net::IpAddr;
use std::process::Command;

/// "Wi-Fi (en0)", "Ethernet (en7)"…, or `None` if macOS won't say.
pub fn link_type(peer: IpAddr) -> Option<String> {
    let route = Command::new("/sbin/route").args(["-n", "get", &peer.to_string()]).output().ok()?;
    let iface = route_interface(&String::from_utf8_lossy(&route.stdout))?;
    let ports = Command::new("/usr/sbin/networksetup").arg("-listallhardwareports").output().ok();
    let port = ports.and_then(|o| hardware_port(&String::from_utf8_lossy(&o.stdout), &iface));
    Some(format!("{} ({iface})", kind(port.as_deref())))
}

/// The `interface:` line of `route -n get`.
fn route_interface(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.trim().strip_prefix("interface:")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The hardware port whose device is `iface`, from `networksetup -listallhardwareports`.
fn hardware_port(text: &str, iface: &str) -> Option<String> {
    let mut port = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("Hardware Port:") {
            port = Some(p.trim().to_string());
        } else if let Some(d) = line.strip_prefix("Device:")
            && d.trim() == iface
        {
            return port;
        }
    }
    None
}

fn kind(port: Option<&str>) -> String {
    match port {
        Some(p) if p == "Wi-Fi" || p.contains("AirPort") => "Wi-Fi".into(),
        Some(p) if p.contains("Ethernet") || p.contains("LAN") => "Ethernet".into(),
        Some(p) => p.to_string(),
        None => "Unknown link".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_route_and_ports() {
        let route = "   route to: 192.168.1.20\ndestination: 192.168.1.0\n  interface: en7\n      flags: <UP,DONE>\n";
        assert_eq!(route_interface(route).as_deref(), Some("en7"));
        let ports = "\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: aa\n\nHardware Port: USB 10/100/1000 LAN\nDevice: en7\nEthernet Address: bb\n";
        assert_eq!(kind(hardware_port(ports, "en0").as_deref()), "Wi-Fi");
        assert_eq!(kind(hardware_port(ports, "en7").as_deref()), "Ethernet");
        assert_eq!(kind(hardware_port(ports, "en9").as_deref()), "Unknown link");
        assert_eq!(kind(Some("Thunderbolt Bridge")), "Thunderbolt Bridge");
    }
}

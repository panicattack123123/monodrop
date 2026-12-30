use std::net::{Ipv4Addr, UdpSocket};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

pub const MDNS_HOST: &str = "monodrop.local";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanInterface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub is_wifi: bool,
    pub has_gateway: bool,
    pub score: i32,
}

const VIRTUAL_MARKERS: &[&str] = &[
    "sing-box",
    "singbox",
    "wintun",
    "wireguard",
    "tailscale",
    "zerotier",
    "vethernet",
    "hyper-v",
    "wsl",
    "docker",
    "vmware",
    "virtualbox",
    "vbox",
    "radmin",
    "hamachi",
    "nordlynx",
    "proton",
    "clash",
    "xray",
    "openvpn",
    "tap-windows",
    "loopback",
    "bluetooth",
    "tun",
];

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
}

/// Ranks candidate LAN adapters so real Wi-Fi/Ethernet wins over `monovpn` TUN, WSL, Hyper-V, etc.
pub fn score_interface(name: &str, desc: &str, ip: Ipv4Addr, if_type: u32, has_gateway: bool) -> i32 {
    let lower = format!("{} {}", name, desc).to_ascii_lowercase();
    let [a, b, _, _] = ip.octets();

    let mut score = 0i32;
    if has_gateway {
        score += 100;
    }
    if is_rfc1918(ip) {
        score += 50;
    }
    if a == 192 && b == 168 {
        score += 20;
    }
    if if_type == IF_TYPE_IEEE80211 {
        score += 35;
    } else if if_type == IF_TYPE_ETHERNET_CSMACD {
        score += 30;
    }

    // Penalize benchmark/CGNAT/TUN ranges (198.18.x.x fake-ip, 100.64.x.x CGNAT/Tailscale)
    if (a == 198 && (b == 18 || b == 19)) || (a == 100 && (64..=127).contains(&b)) {
        score -= 180;
    }
    // Penalize common VPN/VM adapters
    if VIRTUAL_MARKERS.iter().any(|m| lower.contains(m)) {
        score -= 220;
    }
    score
}

unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 && len < 512 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// Enumerates active IPv4 LAN interfaces on Windows, sorted best-first.
pub fn list_lan_interfaces() -> Vec<LanInterface> {
    let mut out = enumerate_windows_adapters();
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.ip.cmp(&b.ip)));
    out.dedup_by(|a, b| a.ip == b.ip);

    if out.is_empty() {
        if let Some(ip) = fallback_udp_local_ip() {
            out.push(LanInterface {
                name: "LAN".to_string(),
                ip,
                is_wifi: false,
                has_gateway: true,
                score: 10,
            });
        }
    }
    out
}

fn enumerate_windows_adapters() -> Vec<LanInterface> {
    let mut buf_len: u32 = 32 * 1024;
    let mut buf: Vec<u8> = vec![0u8; buf_len as usize];

    let rc = unsafe {
        let mut res = GetAdaptersAddresses(
            AF_INET as u32,
            GAA_FLAG_INCLUDE_GATEWAYS,
            null_mut(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut buf_len,
        );
        if res == ERROR_BUFFER_OVERFLOW && buf_len <= 4 * 1024 * 1024 {
            buf.resize(buf_len as usize, 0);
            res = GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut buf_len,
            );
        }
        res
    };

    if rc != NO_ERROR {
        return Vec::new();
    }

    let mut result = Vec::new();
    unsafe {
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = &*adapter;
            // IfOperStatusUp == 1
            if a.OperStatus == 1 {
                let name = pwstr_to_string(a.FriendlyName);
                let desc = pwstr_to_string(a.Description);
                let has_gateway = !a.FirstGatewayAddress.is_null();
                let if_type = a.IfType;

                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = &*unicast;
                    let sa = u.Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let octets = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                        let ip = Ipv4Addr::from(octets);
                        if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                            let score = score_interface(&name, &desc, ip, if_type, has_gateway);
                            result.push(LanInterface {
                                name: if name.is_empty() { desc.clone() } else { name.clone() },
                                ip,
                                is_wifi: if_type == IF_TYPE_IEEE80211,
                                has_gateway,
                                score,
                            });
                        }
                    }
                    unicast = u.Next;
                }
            }
            adapter = a.Next;
        }
    }
    result
}

fn fallback_udp_local_ip() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if !v4.is_loopback() => Some(v4),
        _ => None,
    }
}

pub fn pick_active_ip(ifaces: &[LanInterface], preferred: Option<&str>) -> Option<Ipv4Addr> {
    if let Some(pref) = preferred {
        if let Ok(ip) = pref.parse::<Ipv4Addr>() {
            if ifaces.iter().any(|i| i.ip == ip) {
                return Some(ip);
            }
        }
    }
    ifaces.first().map(|i| i.ip)
}

/// Advertises `monodrop.local` over mDNS so Google Pixel can bookmark it permanently.
pub struct MdnsAdvertiser {
    daemon: mdns_sd::ServiceDaemon,
    fullname: String,
}

impl MdnsAdvertiser {
    pub fn start(ip: Ipv4Addr, port: u16) -> Result<Self, String> {
        let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS init: {}", e))?;
        let host_fqdn = format!("{}.", MDNS_HOST);
        let service_type = "_http._tcp.local.";
        let info = mdns_sd::ServiceInfo::new(
            service_type,
            "monodrop",
            &host_fqdn,
            ip.to_string().as_str(),
            port,
            None,
        )
        .map_err(|e| format!("mDNS ServiceInfo: {}", e))?;
        let fullname = info.get_fullname().to_string();
        daemon
            .register(info)
            .map_err(|e| format!("mDNS register: {}", e))?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_wifi_beats_singbox_tun_and_wsl() {
        let wifi = score_interface(
            "Wi-Fi",
            "Intel Wi-Fi 6 AX201",
            Ipv4Addr::new(192, 168, 1, 42),
            IF_TYPE_IEEE80211,
            true,
        );
        let tun = score_interface(
            "sing-box",
            "Wintun Userspace Tunnel",
            Ipv4Addr::new(172, 19, 0, 1),
            53,
            true,
        );
        let wsl = score_interface(
            "vEthernet (WSL (Hyper-V firewall))",
            "Hyper-V Virtual Ethernet Adapter",
            Ipv4Addr::new(172, 24, 160, 1),
            IF_TYPE_ETHERNET_CSMACD,
            false,
        );
        assert!(wifi > tun);
        assert!(wifi > wsl);
        assert!(tun < 0);
    }
}

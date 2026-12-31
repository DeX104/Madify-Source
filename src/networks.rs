//! The internet connections of this computer, as the Plexo page shows them, and the saved Wi-Fi networks each Wi-Fi
//! adapter can join.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::NetworkManagement::WiFi::*;
use windows::Win32::Networking::NetworkListManager::{INetworkListManager, NetworkListManager};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

/// Asked how long an answer takes over each network. Cloudflare's public DNS server.
const FAR: ([u8; 4], u16) = ([1, 1, 1, 1], 443);

/// A network with a way to the internet.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Net {
    /// Its number in Windows, which changes when it is plugged in again.
    #[serde(skip)]
    pub index: u32,
    /// The adapter's id, which stays.
    pub id: String,
    pub name: String,
    pub about: String,
    pub kind: &'static str,
    pub ip: String,
    pub gate: String,
}

fn kind(if_type: u32, about: &str) -> &'static str {
    let a = about.to_ascii_lowercase();
    match if_type {
        71 => "wifi",
        243 | 244 => "mobile",
        // Android shares as RNDIS or NCM, an iPhone through Apple's own driver.
        _ if ["ndis", "ncm", "apple mobile device"].iter().any(|w| a.contains(w)) => "usb",
        _ if a.contains("bluetooth") => "bluetooth",
        _ => "ethernet",
    }
}

fn ipv4(at: *const SOCKADDR) -> String {
    let Some(a) = (unsafe { at.as_ref() }).filter(|a| a.sa_family == AF_INET) else { return String::new() };
    let v4 = unsafe { &*(a as *const SOCKADDR as *const SOCKADDR_IN) };
    std::net::Ipv4Addr::from(unsafe { v4.sin_addr.S_un.S_addr }.to_ne_bytes()).to_string()
}

/// Networks that lead to the internet. shortcut: IPv4 only, add AF_INET6 when somebody has a network without it
pub fn networks() -> Vec<Net> {
    let mut size = 32_768u32;
    let mut out = Vec::new();
    for _ in 0..3 {
        // u64 for the alignment the structures need.
        let mut buf = vec![0u64; size as usize / 8 + 1];
        let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let code = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER, None, Some(first), &mut size) };
        if code == 111 {
            continue; // ERROR_BUFFER_OVERFLOW: `size` now holds what is needed
        }
        let mut at = if code == 0 { first } else { std::ptr::null_mut() };
        while let Some(a) = unsafe { at.as_ref() } {
            // 1 = up. 6, 71, 243 and 244 = Ethernet (a phone on USB as well), Wi-Fi and mobile; a VPN is none of these.
            if a.OperStatus.0 == 1 && matches!(a.IfType, 6 | 71 | 243 | 244) && !a.FirstGatewayAddress.is_null() {
                let text = |p: PWSTR| if p.is_null() { String::new() } else { unsafe { p.to_string() }.unwrap_or_default() };
                let about = text(a.Description);
                out.push(Net {
                    index: unsafe { a.Anonymous1.Anonymous.IfIndex },
                    id: unsafe { a.AdapterName.to_string() }.unwrap_or_default().trim_matches(['{', '}']).to_uppercase(),
                    name: text(a.FriendlyName),
                    kind: kind(a.IfType, &about),
                    about,
                    ip: unsafe { a.FirstUnicastAddress.as_ref() }.map(|u| ipv4(u.Address.lpSockaddr)).unwrap_or_default(),
                    gate: unsafe { a.FirstGatewayAddress.as_ref() }.map(|g| ipv4(g.Address.lpSockaddr)).unwrap_or_default(),
                });
            }
            at = a.Next;
        }
        break;
    }
    out
}

/// A Wi-Fi adapter and the networks saved in Windows for it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Radio {
    pub id: String,
    pub about: String,
    pub saved: Vec<String>,
}

fn wide(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}

/// Runs `f` with a connection to the Wi-Fi service. None when this computer has none.
fn wlan<T>(f: impl FnOnce(HANDLE) -> T) -> Option<T> {
    let (mut ver, mut h) = (0, HANDLE::default());
    if unsafe { WlanOpenHandle(2, None, &mut ver, &mut h) } != 0 {
        return None;
    }
    let r = f(h);
    unsafe { WlanCloseHandle(h, None) };
    Some(r)
}

fn radio_list(h: HANDLE) -> Vec<(GUID, Radio)> {
    let mut out = Vec::new();
    unsafe {
        let mut list = std::ptr::null_mut();
        if WlanEnumInterfaces(h, None, &mut list) != 0 {
            return out;
        }
        for i in std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), (*list).dwNumberOfItems as usize) {
            let mut saved = Vec::new();
            let mut p = std::ptr::null_mut();
            if WlanGetProfileList(h, &i.InterfaceGuid, None, &mut p) == 0 {
                saved.extend(std::slice::from_raw_parts((*p).ProfileInfo.as_ptr(), (*p).dwNumberOfItems as usize).iter().map(|p| wide(&p.strProfileName)));
                WlanFreeMemory(p as _);
            }
            out.push((i.InterfaceGuid, Radio { id: format!("{:?}", i.InterfaceGuid).to_uppercase(), about: wide(&i.strInterfaceDescription), saved }));
        }
        WlanFreeMemory(list as _);
    }
    out
}

/// Connect a Wi-Fi adapter to one of its saved networks. Windows knows the password.
pub fn join(id: &str, network: &str) -> bool {
    let go = |h| {
        let Some((guid, r)) = radio_list(h).into_iter().find(|r| r.0 == guid_of(id)) else { return false };
        let name = HSTRING::from(network);
        let how = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(name.as_ptr()),
            dot11BssType: dot11_BSS_type_any,
            ..Default::default()
        };
        r.saved.iter().any(|s| s == network) && unsafe { WlanConnect(h, &guid, &how, None) } == 0
    };
    let ok = wlan(go) == Some(true);
    if let Ok(mut s) = SEEN.lock() {
        s.at = None;
    }
    ok
}

fn guid_of(id: &str) -> GUID {
    GUID::try_from(id).unwrap_or_default()
}

/// Names of the networks the adapters are in, such as that of a Wi-Fi: adapter id, name.
fn names() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let mine = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        if let Ok(all) = CoCreateInstance::<_, INetworkListManager>(&NetworkListManager, None, CLSCTX_ALL).and_then(|m| m.GetNetworkConnections()) {
            loop {
                let (mut one, mut n) = ([None], 0);
                if all.Next(&mut one, Some(&mut n)).is_err() || n == 0 {
                    break;
                }
                let Some(c) = one[0].take() else { break };
                if let (Ok(id), Ok(name)) = (c.GetAdapterId(), c.GetNetwork().and_then(|n| n.GetName())) {
                    out.push((format!("{id:?}").to_uppercase(), name.to_string()));
                }
            }
        }
        if mine {
            CoUninitialize();
        }
    }
    out
}

#[derive(Clone, serde::Serialize)]
pub struct Seen {
    #[serde(flatten)]
    pub net: Net,
    pub network: String,
    /// Milliseconds until the first answer. None: no internet here right now.
    pub ping: Option<u32>,
}

/// What `glance` last found.
#[derive(Clone, Default, serde::Serialize)]
pub struct View {
    #[serde(skip)]
    at: Option<Instant>,
    pub nets: Vec<Seen>,
    pub radios: Vec<Radio>,
    /// Windows sends everything through something that is not one of these networks, such as a VPN.
    pub vpn: bool,
    pub known: bool,
}

static SEEN: Mutex<View> = Mutex::new(View { at: None, nets: Vec::new(), radios: Vec::new(), vpn: false, known: false });

/// The connections as they were a few seconds ago. Looks again in the background, but only while somebody asks.
pub fn glance() -> View {
    static BUSY: AtomicBool = AtomicBool::new(false);
    let v = SEEN.lock().map(|s| s.clone()).unwrap_or_default();
    if v.at.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) && !BUSY.swap(true, Relaxed) {
        std::thread::spawn(|| {
            let v = look();
            if let Ok(mut s) = SEEN.lock() {
                *s = v;
            }
            BUSY.store(false, Relaxed);
        });
    }
    v
}

/// Windows numbers a network it has seen before in another place: "Home 2" is the saved "Home".
fn plain(name: &str, saved: &[String]) -> String {
    let same = |s: &&String| name.strip_prefix(s.as_str()).is_some_and(|r| r.is_empty() || r.strip_prefix(' ').is_some_and(|n| n.parse::<u32>().is_ok()));
    saved.iter().find(|s| *s == name).or_else(|| saved.iter().find(same)).cloned().unwrap_or_else(|| name.into())
}

fn look() -> View {
    let (all, names, far) = (networks(), names(), SocketAddr::from(FAR));
    let ping = |n: &Net| {
        let at = Instant::now();
        super::plexo::dial(Some(n.index), &far, Duration::from_secs(2)).ok().map(|_| at.elapsed().as_millis() as u32)
    };
    let pings: Vec<Option<u32>> = std::thread::scope(|s| {
        let all: Vec<_> = all.iter().map(|n| s.spawn(move || ping(n))).collect();
        all.into_iter().map(|t| t.join().ok().flatten()).collect()
    });
    let vpn = !all.is_empty() && super::plexo::best(&far).is_some_and(|b| all.iter().all(|n| n.index != b));
    let radios: Vec<Radio> = wlan(radio_list).unwrap_or_default().into_iter().map(|r| r.1).collect();
    let nets = all.into_iter().zip(pings).map(|(net, ping)| {
        let network = names.iter().find(|x| x.0 == net.id).map(|x| x.1.clone()).unwrap_or_default();
        let network = radios.iter().find(|r| r.id == net.id).map_or(network.clone(), |r| plain(&network, &r.saved));
        Seen { net, network, ping }
    });
    View { at: Some(Instant::now()), nets: nets.collect(), radios, vpn, known: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(kind(71, "Realtek 8852CE WiFi 6E PCI-E NIC"), "wifi");
        assert_eq!(kind(6, "Remote NDIS based Internet Sharing Device #2"), "usb");
        assert_eq!(kind(6, "UsbNcm Host Device"), "usb");
        assert_eq!(kind(6, "Apple Mobile Device Ethernet"), "usb");
        assert_eq!(kind(6, "Bluetooth Device (Personal Area Network) #2"), "bluetooth");
        assert_eq!(kind(6, "Realtek Gaming 2.5GbE Family Controller"), "ethernet");
    }

    #[test]
    fn numbered_names() {
        let saved = ["Home".to_string(), "Home_5Ghz".into(), "Home 2".into()];
        assert_eq!(plain("Home_5Ghz 3", &saved), "Home_5Ghz");
        assert_eq!((plain("Home 2", &saved), plain("Home x", &saved)), ("Home 2".into(), "Home x".into()));
    }

    /// Reads this computer: `cargo test networks_live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn networks_live() {
        let v = look();
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
        assert!(v.nets.iter().any(|n| n.ping.is_some() && !n.net.ip.is_empty() && !n.net.gate.is_empty()));
    }
}

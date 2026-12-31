//! Downloads one file over every internet connection of the computer at once. The idea and the way work is shared out
//! come from Plexo by Anmol Kapil (https://github.com/anmolkapil/plexo, MIT License).
//!
//! WinHTTP cannot choose the network a connection leaves through, so this speaks HTTP/1.1 itself: Windows sockets tied
//! to one adapter, with Windows' own TLS.
use super::*;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::Networking::WinSock::*;

/// Smaller files are done before this pays off.
pub const LEAST: i64 = 8 << 20;
/// A part is only halved when both halves are at least this long: each one costs a new request.
const HALF: i64 = 1 << 20;
/// Connections per network, and altogether.
const EACH: usize = 4;
const MOST: usize = 12;

/// Programs stay with the web engine, which checks their reputation before it hands them over.
const PROGRAMS: &[&str] = &[
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "appinstaller", "bat", "cmd", "com", "scr", "pif", "cpl", "ps1", "vbs", "vbe", "js", "jse", "wsf", "hta",
    "lnk", "reg", "jar", "dll", "sys", "msc", "chm", "url", "application", "gadget", "msp", "inf", "scf",
];

/// A network with a way to the internet, by its number in Windows.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Net(u32);

/// Networks that lead to the internet. shortcut: IPv4 only, add AF_INET6 when somebody has a network without it
fn networks() -> Vec<Net> {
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
                out.push(Net(unsafe { a.Anonymous1.Anonymous.IfIndex }));
            }
            at = a.Next;
        }
        break;
    }
    out
}

/// The networks to use for a server. When Windows would go through something else, such as a VPN, the choice is left to
/// Windows: going around a VPN would show the user's own address.
fn ways(to: &SocketAddr) -> Vec<Option<Net>> {
    let SocketAddr::V4(v4) = to else { return vec![None] };
    let mut best = 0;
    let code = unsafe { GetBestInterface(u32::from_ne_bytes(v4.ip().octets()), &mut best) };
    let all = networks();
    if code != 0 || all.len() < 2 || !all.contains(&Net(best)) { vec![None] } else { all.into_iter().map(Some).collect() }
}

/// A proxy set by the user is respected, so such downloads stay with the web engine.
fn proxied() -> bool {
    let mut c = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut c) }.is_err() {
        return false;
    }
    let mut set = false;
    for p in [c.lpszProxy, c.lpszAutoConfigUrl, c.lpszProxyBypass] {
        if !p.is_null() {
            set |= p != c.lpszProxyBypass;
            unsafe { windows::Win32::Foundation::GlobalFree(Some(windows::Win32::Foundation::HGLOBAL(p.0 as _))) }.ok();
        }
    }
    set
}

fn dial(net: Option<Net>, to: &SocketAddr) -> Fallible<TcpStream> {
    let lost = |_| LOST;
    let wait = Duration::from_secs(10);
    let s = match (net, to) {
        (Some(net), SocketAddr::V4(v4)) => unsafe {
            let raw = WSASocketW(AF_INET.0 as i32, SOCK_STREAM.0, IPPROTO_TCP.0, None, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT).map_err(|_| LOST)?;
            let s = TcpStream::from_raw_socket(raw.0 as _); // closes the socket from here on
            // The number is in network byte order for IPv4.
            if setsockopt(raw, IPPROTO_IP.0, IP_UNICAST_IF, Some(&net.0.to_be_bytes())) != 0 {
                return Err(LOST);
            }
            let at = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: v4.port().to_be(),
                sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(v4.ip().octets()) } },
                ..Default::default()
            };
            // Without blocking, because Windows itself waits 21 seconds for a server that does not answer.
            s.set_nonblocking(true).map_err(lost)?;
            let raw = SOCKET(s.as_raw_socket() as _);
            if connect(raw, &at as *const _ as *const SOCKADDR, size_of::<SOCKADDR_IN>() as i32) != 0 && WSAGetLastError() != WSAEWOULDBLOCK {
                return Err(LOST);
            }
            let mut p = WSAPOLLFD { fd: raw, events: POLLOUT, revents: Default::default() };
            if WSAPoll(&mut p, 1, wait.as_millis() as i32) != 1 || p.revents != POLLOUT {
                return Err(LOST);
            }
            s.set_nonblocking(false).map_err(lost)?;
            s
        },
        _ => TcpStream::connect_timeout(to, wait).map_err(lost)?,
    };
    s.set_read_timeout(Some(Duration::from_secs(15))).and_then(|_| s.set_write_timeout(Some(wait))).map_err(lost)?;
    Ok(s)
}

trait Wire: Read + Write {}
impl<T: Read + Write> Wire for T {}

struct Reply {
    code: u32,
    heads: Vec<(String, String)>,
    wire: Box<dyn Wire>,
    /// The start of the body, which arrived together with the headers.
    early: Vec<u8>,
}

impl Reply {
    fn head(&self, name: &str) -> &str {
        self.heads.iter().find(|h| h.0 == name).map_or("", |h| &h.1)
    }
    fn read(&mut self, buf: &mut [u8]) -> Fallible<usize> {
        if self.early.is_empty() {
            return self.wire.read(buf).map_err(|_| LOST);
        }
        let n = self.early.len().min(buf.len());
        buf[..n].copy_from_slice(&self.early[..n]);
        self.early.drain(..n);
        Ok(n)
    }
}

/// Status and headers. None when the answer is not HTTP.
fn parse_head(raw: &str) -> Option<(u32, Vec<(String, String)>)> {
    let mut lines = raw.split("\r\n");
    let first = lines.next()?.strip_prefix("HTTP/1.")?;
    let code = first.split(' ').nth(1)?.parse().ok()?;
    Some((code, lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect()))
}

fn ask(net: Option<Net>, to: &SocketAddr, site: &Site, path: &str, src: &Source, range: (i64, i64)) -> Fallible<Reply> {
    let tcp = dial(net, to)?;
    let mut wire: Box<dyn Wire> = if site.0 {
        let cred = schannel::schannel_cred::SchannelCred::builder().acquire(schannel::schannel_cred::Direction::Outbound).map_err(|_| LOST)?;
        Box::new(schannel::tls_stream::Builder::new().domain(&site.1).connect(cred, tcp).map_err(|_| LOST)?)
    } else {
        Box::new(tcp)
    };
    let port = if site.2 == if site.0 { 443 } else { 80 } { String::new() } else { format!(":{}", site.2) };
    // Spaces and other letters would break the request line; the engine hands over addresses without them.
    if !path.bytes().all(|b| b.is_ascii_graphic()) || !site.1.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(REFUSED);
    }
    let ua = if src.ua.is_empty() { "Mozilla/5.0" } else { &src.ua };
    let head = format!("GET {path} HTTP/1.1\r\nHost: {}{port}\r\nUser-Agent: {ua}\r\nConnection: close\r\n{}\r\n", site.1, src.headers(site, Some((range.0, Some(range.1)))));
    wire.write_all(head.as_bytes()).and_then(|_| wire.flush()).map_err(|_| LOST)?;
    let (mut raw, mut buf) = (Vec::new(), [0u8; 8192]);
    loop {
        let n = wire.read(&mut buf).map_err(|_| LOST)?;
        raw.extend_from_slice(&buf[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let (code, heads) = parse_head(&String::from_utf8_lossy(&raw[..end])).ok_or(REFUSED)?;
            return Ok(Reply { code, heads, wire, early: raw.split_off(end + 4) });
        }
        if n == 0 || raw.len() > 65_536 {
            return Err(LOST);
        }
    }
}

/// First byte and full size from `bytes 0-99/1234`.
fn content_range(s: &str) -> Option<(i64, i64)> {
    let (at, size) = s.strip_prefix("bytes")?.trim().split_once('/')?;
    Some((at.split('-').next()?.trim().parse().ok()?, size.trim().parse().ok()?))
}

/// A file that can be fetched in parts.
pub struct Plan {
    src: Source,
    site: Site,
    path: String,
    to: SocketAddr,
    total: i64,
    etag: String,
    ways: Vec<Option<Net>>,
    pub url: String,
}

/// Whether a download the web engine has just started can be taken over. The server has to offer the same file, of the
/// same size, in parts; the answer to a form, for example, does not.
pub fn plan(url: &str, page: &str, ua: &str, cookie: &str, name: &Path, total: i64) -> Option<Plan> {
    let ext = name.extension()?.to_string_lossy().to_ascii_lowercase();
    if total < LEAST || PROGRAMS.contains(&ext.as_str()) || proxied() {
        return None;
    }
    let (site, _) = split_address(url).ok()?;
    let src = Source {
        ua: sanitize_hdr(ua), referer: sanitize_hdr(page), origin: String::new(), dest: "empty",
        cookie: (!cookie.is_empty()).then(|| (site, sanitize_hdr(cookie))),
    };
    let mut url = url.to_string();
    for _ in 0..8 {
        let (site, path) = split_address(&url).ok()?;
        let to = (site.1.as_str(), site.2).to_socket_addrs().ok()?.min_by_key(|a| a.is_ipv6())?;
        let r = ask(None, &to, &site, &path, &src, (0, 1)).ok()?;
        if matches!(r.code, 301 | 302 | 303 | 307 | 308) {
            let next = resolve_url(&url, r.head("location"));
            if site.0 && !next.to_ascii_lowercase().starts_with("https://") {
                return None;
            }
            url = next;
            continue;
        }
        if r.code != 206 || content_range(r.head("content-range")) != Some((0, total)) || !matches!(r.head("content-encoding"), "" | "identity") {
            return None;
        }
        return Some(Plan { ways: ways(&to), etag: r.head("etag").into(), src, site, path, to, total, url });
    }
    None
}

/// A stretch of the file: what is left of it, and whether somebody is fetching it.
#[derive(Clone, Debug, PartialEq)]
struct Part {
    at: i64,
    end: i64,
    busy: bool,
    /// The network that last failed on it. Others go first.
    shun: Option<usize>,
}

/// The next part for a connection of network `me`: one that waits, or else the back half of the longest one under way.
/// In this way a fast network takes over what a slow one has not reached yet, and nothing is fetched twice.
fn take(parts: &mut Vec<Part>, me: usize) -> Option<usize> {
    let waits = |p: &Part| !p.busy && p.at < p.end;
    let free = parts.iter().position(|p| waits(p) && p.shun != Some(me)).or_else(|| parts.iter().position(waits));
    if let Some(i) = free {
        parts[i].busy = true;
        return Some(i);
    }
    let i = (0..parts.len()).filter(|i| parts[*i].busy).max_by_key(|i| parts[*i].end - parts[*i].at)?;
    let left = parts[i].end - parts[i].at;
    if left < 2 * HALF {
        return None;
    }
    let mid = parts[i].at + left / 2;
    let back = Part { at: mid, end: parts[i].end, busy: true, shun: None };
    parts[i].end = mid;
    parts.push(back);
    Some(parts.len() - 1)
}

fn split(total: i64, n: usize) -> Vec<Part> {
    let n = n as i64;
    (0..n).map(|i| Part { at: total * i / n, end: total * (i + 1) / n, busy: false, shun: None }).collect()
}

/// Fetch part `i` until it ends, which can be earlier than it was at the start.
fn part(plan: &Plan, net: Option<Net>, parts: &Mutex<Vec<Part>>, i: usize, file: &File, job: &Job, buf: &mut [u8]) -> Fallible<()> {
    let (at, end) = parts.lock().map(|p| (p[i].at, p[i].end)).map_err(|_| FAILED)?;
    let mut r = ask(net, &plan.to, &plan.site, &plan.path, &plan.src, (at, end))?;
    match r.code {
        206 => {}
        408 | 429 | 500.. => return Err(LOST),
        _ => return Err(REFUSED),
    }
    // Another size or mark: the file on the server is no longer the one that was started.
    if content_range(r.head("content-range")) != Some((at, plan.total)) || r.head("etag") != plan.etag {
        return Err(REFUSED);
    }
    loop {
        if job.paused.load(Relaxed) || job.canceled.load(Relaxed) {
            return Ok(());
        }
        let got = r.read(buf)?;
        if got == 0 {
            return Err(LOST);
        }
        // Claimed before it is written, so that nobody else takes these bytes over.
        let (from, n, last) = {
            let mut p = parts.lock().map_err(|_| FAILED)?;
            let p = &mut p[i];
            let (from, n) = (p.at, (got as i64).min(p.end - p.at));
            p.at += n;
            (from, n as usize, p.at >= p.end)
        };
        let mut done = 0;
        while done < n {
            done += file.seek_write(&buf[done..n], from as u64 + done as u64).map_err(disk)?;
        }
        job.got.fetch_add(n as i64, Relaxed);
        if last {
            return Ok(());
        }
    }
}

/// One connection: takes parts until none are left. `Err`: it gave up, and others may go on without it.
fn worker(plan: &Plan, way: usize, parts: &Mutex<Vec<Part>>, file: &File, job: &Job) -> Fallible<()> {
    let mut buf = vec![0u8; 65_536];
    let mut fails = 0;
    loop {
        job.go_on()?;
        let Some(i) = take(&mut *parts.lock().map_err(|_| FAILED)?, way) else { return Ok(()) };
        let before = parts.lock().map_err(|_| FAILED)?[i].at;
        let end = part(plan, plan.ways[way], parts, i, file, job, &mut buf);
        {
            let mut p = parts.lock().map_err(|_| FAILED)?;
            p[i].busy = false;
            p[i].shun = end.is_err().then_some(way);
            if p[i].at > before {
                fails = 0;
            }
        }
        match end {
            Ok(()) => {}
            Err(LOST) if fails < 5 => {
                fails += 1;
                for _ in 0..fails * 5 {
                    job.go_on()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn run(plan: &Plan, file: &File, job: &Job) -> Fallible<()> {
    // Reserves the space first, so that a full disk shows at once.
    file.set_len(plan.total as u64).map_err(disk)?;
    let n = (plan.ways.len() * EACH).clamp(EACH, MOST);
    let parts = Mutex::new(split(plan.total, n));
    let mut why = LOST;
    std::thread::scope(|s| {
        let all: Vec<_> = (0..n).map(|i| s.spawn({ let parts = &parts; move || worker(plan, i % plan.ways.len(), parts, file, job) })).collect();
        for t in all {
            if let Ok(Err(e)) = t.join() {
                why = e;
            }
        }
    });
    job.go_on()?;
    let done = parts.lock().is_ok_and(|p| p.iter().all(|p| p.at >= p.end));
    if done { file.sync_all().map_err(disk) } else { Err(why) }
}

/// Download `plan` to `to`.
pub fn start(plan: Plan, to: &Path) -> Arc<Job> {
    let dir = to.parent().map(Path::to_path_buf).unwrap_or_default();
    let ext = to.extension().unwrap_or_default().to_string_lossy().into_owned();
    let stem = to.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let host = crate::store::host_of(&plan.url).to_string();
    launch(dir, stem, ext.clone(), host, plan.total, move |file, job| {
        let first = job.parts.lock().ok().and_then(|p| p.first().cloned()).ok_or(FAILED)?;
        run(&plan, &file, job)?;
        Ok((first, ext))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn sharing_out() {
        let mut p = split(10 * HALF, 2);
        assert_eq!((take(&mut p, 0), take(&mut p, 1)), (Some(0), Some(1)));
        p[0].at = 4 * HALF; // the first is nearly done, so the second is halved
        assert_eq!(take(&mut p, 0), Some(2));
        assert_eq!((p[1].end, p[2].at, p[2].end), (7 * HALF + HALF / 2, 7 * HALF + HALF / 2, 10 * HALF));
        // A part that failed on this network is left to another while there is something else.
        let mut p = split(4 * HALF, 2);
        p[0].shun = Some(0);
        assert_eq!((take(&mut p, 0), take(&mut p, 0)), (Some(1), Some(0)));
        // Too short to halve.
        assert_eq!(take(&mut split(HALF, 1), 0), Some(0));
        let mut p = vec![Part { at: 0, end: HALF, busy: true, shun: None }];
        assert_eq!(take(&mut p, 0), None);
    }

    #[test]
    fn answers() {
        let (code, h) = parse_head("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/100\r\nETag: \"a:b\"").unwrap();
        assert_eq!((code, h[1].1.as_str()), (206, "\"a:b\""));
        assert_eq!(content_range(&h[0].1), Some((5, 100)));
        assert!(content_range("bytes 0-1/*").is_none() && parse_head("<html>").is_none());
    }

    /// A server for `data` that hangs up in the middle of every third answer.
    fn server(data: Arc<Vec<u8>>, ranges: bool) -> (u16, Arc<AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, count) = (l.local_addr().unwrap().port(), Arc::new(AtomicUsize::new(0)));
        let seen = count.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let (mut c, data) = (c.unwrap(), data.clone());
                let n = seen.fetch_add(1, Relaxed);
                std::thread::spawn(move || {
                    let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
                    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = c.read(&mut buf).unwrap();
                        raw.extend_from_slice(&buf[..n]);
                    }
                    let raw = String::from_utf8(raw).unwrap();
                    let (a, b) = raw.split("Range: bytes=").nth(1).unwrap().split("\r\n").next().unwrap().split_once('-').unwrap();
                    let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse::<usize>().unwrap() + 1);
                    let _ = if ranges {
                        write!(c, "HTTP/1.1 206 OK\r\nContent-Range: bytes {a}-{}/{}\r\nETag: \"1\"\r\n\r\n", b - 1, data.len())
                    } else {
                        write!(c, "HTTP/1.1 200 OK\r\n\r\n")
                    };
                    let end = if n % 3 == 2 { a + (b - a) / 2 } else { b };
                    let _ = c.write_all(&data[a..end]);
                });
            }
        });
        (port, count)
    }

    #[test]
    fn whole_file() {
        let data: Arc<Vec<u8>> = Arc::new((0..LEAST as u32 + 12_345).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect());
        let (port, count) = server(data.clone(), true);
        let dir = std::env::temp_dir().join(format!("madify-plexo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("http://127.0.0.1:{port}/a.zip");
        let get = |name: &str, total| plan(&url, "", "", "", Path::new(name), total);
        assert!(get("a.zip", LEAST).is_none(), "another size");
        assert!(get("a.exe", data.len() as i64).is_none(), "a program");
        let mut p = get("a.zip", data.len() as i64).unwrap();
        // Two ways, as with two networks.
        p.ways = vec![None, None];
        let job = start(p, &dir.join("a.zip"));
        let end = Instant::now() + Duration::from_secs(30);
        while job.state.load(Relaxed) != DONE && job.state.load(Relaxed) != STOPPED && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!((job.state.load(Relaxed), job.why()), (DONE, ""));
        assert!(std::fs::read(job.path()).unwrap() == *data);
        assert!(count.load(Relaxed) > 8);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing left behind");
        std::fs::remove_dir_all(&dir).unwrap();
        let (port, _) = server(data.clone(), false);
        assert!(plan(&format!("http://127.0.0.1:{port}/a.zip"), "", "", "", Path::new("a.zip"), data.len() as i64).is_none(), "no ranges");
    }

    /// Needs the internet: `cargo test --release plexo_live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn plexo_live() {
        let (url, total) = (std::env::var("PLEXO_URL").unwrap(), std::env::var("PLEXO_SIZE").unwrap().parse().unwrap());
        println!("networks: {}", networks().len());
        let dir = std::env::temp_dir();
        let mut p = plan(&url, "", "", "", Path::new("plexo-live.bin"), total).unwrap();
        // Ties every connection to its adapter, even when there is only one.
        p.ways = networks().into_iter().map(Some).collect();
        let at = Instant::now();
        let job = start(p, &dir.join("plexo-live.bin"));
        while job.state.load(Relaxed) != DONE && job.state.load(Relaxed) != STOPPED {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!((job.state.load(Relaxed), job.why()), (DONE, ""));
        let raw = std::fs::read(job.path()).unwrap();
        let sha: String = crate::google::sha256(&raw).iter().map(|b| format!("{b:02x}")).collect();
        println!("{} bytes in {:?}, sha256 {sha}", raw.len(), at.elapsed());
        std::fs::remove_file(job.path()).unwrap();
    }
}

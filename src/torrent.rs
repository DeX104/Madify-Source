//! Torrents for the Plexo page, with the engine of rqbit (https://github.com/ikatson/rqbit, Apache License 2.0).
//!
//! The engine cannot tie a connection to a network on Windows, but it can use a SOCKS proxy. So it gets one that lives
//! in here and spreads the peers over the networks, most of them over the quick ones. As in Plexo, only what goes over TCP is spread; the search for
//! peers (DHT) uses the network Windows picks. Nothing is shared any more once the download is complete.
use super::plexo::{dial, ways, Track, Way};
use super::*;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig, Magnet, Session, SessionOptions};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::AtomicU32;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const NOTHING: &str = "Torrent ini tidak bisa dibaca";
const BROKEN: &str = "Torrent berhenti karena galat";

#[derive(Clone)]
pub enum Seed {
    Magnet(String),
    File(Vec<u8>),
}

/// Download a torrent into `dir`. Stopped by closing Madify, it goes on from there when it is added again.
pub fn start(seed: Seed, title: &str, dir: &Path) -> Arc<Job> {
    networks::glance(); // measures the networks before the first peer is there
    let track = Track::new(ways(&SocketAddr::from(([1, 1, 1, 1], 443))), true);
    let job = Arc::new(Job {
        got: AtomicI64::new(0),
        total: AtomicI64::new(0),
        state: AtomicU8::new(RUN),
        paused: AtomicBool::new(false),
        canceled: AtomicBool::new(false),
        host: "torrent".into(),
        track: Some(track.clone()),
        path: Mutex::new(dir.join(sanitize_filename(title))),
        parts: Mutex::new(Vec::new()),
        why: Mutex::new(""),
    });
    if let Ok(mut r) = RUNNING.lock() {
        r.push(job.clone());
    }
    let (mine, dir) = (job.clone(), dir.to_path_buf());
    std::thread::spawn(move || {
        let job = mine;
        let end = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|_| FAILED).and_then(|rt| {
            let end = rt.block_on(fetch(seed, &dir, &track, &job));
            rt.shutdown_timeout(Duration::from_secs(2)); // lets go of the files
            end
        });
        match end.and_then(|(work, name)| land(&work, &dir, &name)) {
            Ok(path) => {
                mark(&path);
                job.got.store(job.total.load(Relaxed), Relaxed);
                if let Ok(mut p) = job.path.lock() {
                    *p = path;
                }
                job.state.store(DONE, Relaxed);
            }
            Err(why) => {
                if let Ok(mut w) = job.why.lock() {
                    *w = why;
                }
                job.state.store(STOPPED, Relaxed);
            }
        }
        if let Ok(mut r) = RUNNING.lock() {
            r.retain(|j| !Arc::ptr_eq(j, &job));
        }
    });
    job
}

/// Move the finished files from the work folder to a free name: the only file, or else the folder itself.
fn land(work: &Path, dir: &Path, name: &str) -> Fallible<PathBuf> {
    let one = std::fs::read_dir(work).map_err(disk)?.flatten().collect::<Vec<_>>();
    let file = one.first().filter(|f| one.len() == 1 && f.path().is_file()).map(|f| f.path());
    let name = sanitize_filename(name);
    let to = if file.is_some() {
        let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
        let free = |n| if ext.is_empty() { free_dir(dir, &name, n) } else { numbered(dir, stem, n, ext) };
        (0..1000).map(free).find(|p| !p.exists())
    } else {
        (0..1000).map(|n| free_dir(dir, &name, n)).find(|p| !p.exists())
    };
    let to = to.ok_or("Berkas gagal ditulis")?;
    std::fs::rename(file.as_deref().unwrap_or(work), &to).map_err(disk)?;
    if file.is_some() {
        let _ = std::fs::remove_dir(work);
    }
    Ok(to)
}

fn free_dir(dir: &Path, name: &str, n: u32) -> PathBuf {
    dir.join(if n == 0 { name.to_string() } else { format!("{name} ({n})") })
}

/// Mark everything as coming from the internet, so that Windows checks a program before it runs.
fn mark(path: &Path) {
    if path.is_dir() {
        std::fs::read_dir(path).into_iter().flatten().flatten().for_each(|e| mark(&e.path()));
    } else {
        crate::app::dl::mark_web(path, "torrent");
    }
}

/// Wait for `f`, unless the download is canceled first.
async fn or_stop<T>(job: &Job, f: impl std::future::Future<Output = T>) -> Fallible<T> {
    let mut f = std::pin::pin!(f);
    loop {
        if let Ok(v) = tokio::time::timeout(Duration::from_millis(200), &mut f).await {
            return Ok(v);
        }
        if job.canceled.load(Relaxed) {
            return Err(CANCELED);
        }
    }
}

/// The folder with the finished files, and the name of the torrent.
async fn fetch(seed: Seed, dir: &Path, track: &Arc<Track>, job: &Job) -> Fallible<(PathBuf, String)> {
    let opts = SessionOptions {
        dht: Some(DhtSessionConfig { persistence: None, ..Default::default() }),
        connect: Some(ConnectionOptions { proxy_url: Some(proxy(track.clone()).await?), ..Default::default() }),
        disable_local_service_discovery: true,
        ..Default::default()
    };
    let session = or_stop(job, Session::new_with_opts(dir.to_path_buf(), opts)).await?.map_err(|_| FAILED)?;
    let end = download(&session, seed, dir, track, job).await;
    session.stop().await;
    if let (Err(_), Some(work), false) = (&end.1, &end.0, CLOSING.load(Relaxed)) {
        if job.canceled.load(Relaxed) {
            tokio::time::sleep(Duration::from_millis(300)).await; // the engine is letting go of the files
            let _ = std::fs::remove_dir_all(work);
        }
    }
    let name = end.1?;
    Ok((end.0.ok_or(FAILED)?, name))
}

/// The work folder once it is known, and the name of the torrent when everything is there.
async fn download(session: &Arc<Session>, seed: Seed, dir: &Path, track: &Track, job: &Job) -> (Option<PathBuf>, Fallible<String>) {
    let mut work = None;
    let end = async {
        // A magnet link only says which torrent it is; its trackers would otherwise be lost here.
        let (from, trackers) = match seed {
            Seed::Magnet(m) => {
                let t = Magnet::parse(&m).map_err(|_| NOTHING)?.trackers;
                (AddTorrent::from_url(m), Some(t))
            }
            Seed::File(b) => (AddTorrent::from_bytes(b), None),
        };
        let look = AddTorrentOptions { list_only: true, ..Default::default() };
        let AddTorrentResponse::ListOnly(l) = or_stop(job, session.add_torrent(from, Some(look))).await?.map_err(|_| NOTHING)? else { return Err(NOTHING) };
        // Named after the content, so the same torrent finds its unfinished files again; each part is checked first.
        let at = &*work.insert(dir.join(format!("{}.part", l.info_hash.as_string())));
        let opts = AddTorrentOptions {
            output_folder: Some(at.display().to_string()), overwrite: true, trackers, initial_peers: Some(l.seen_peers), ..Default::default()
        };
        let t = or_stop(job, session.add_torrent(AddTorrent::from_bytes(l.torrent_bytes), Some(opts))).await?.map_err(|_| BROKEN)?.into_handle().ok_or(BROKEN)?;
        let name = t.name().unwrap_or_else(|| "torrent".into());
        if let Ok(mut p) = job.path.lock() {
            *p = dir.join(sanitize_filename(&name));
        }
        loop {
            let s = t.stats();
            job.got.store(s.progress_bytes as i64, Relaxed);
            job.total.store(s.total_bytes as i64, Relaxed);
            track.peers.store(s.live.as_ref().map_or(0, |l| l.snapshot.peer_stats.live as u32), Relaxed);
            if s.error.is_some() {
                return Err(BROKEN);
            }
            if s.finished {
                return Ok(name);
            }
            if job.canceled.load(Relaxed) {
                return Err(CANCELED);
            }
            // Refused while the engine is still checking what is there: asked again on the next round.
            match (job.paused.load(Relaxed), t.is_paused()) {
                (true, false) => drop(session.pause(&t).await),
                (false, true) => drop(session.unpause(&t).await),
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let end = end.await;
    (work, end)
}

/// Start a SOCKS5 proxy that only the engine can use: it asks for a password. Returns its address.
async fn proxy(track: Arc<Track>) -> Fallible<String> {
    let (user, pass) = (crate::google::random().map_err(|_| FAILED)?, crate::google::random().map_err(|_| FAILED)?);
    let l = TcpListener::bind("127.0.0.1:0").await.map_err(|_| FAILED)?;
    let port = l.local_addr().map_err(|_| FAILED)?.port();
    let url = format!("socks5h://{user}:{pass}@127.0.0.1:{port}");
    tokio::spawn(async move {
        let load = Load(Arc::new(track.ways.iter().map(|_| AtomicU32::new(0)).collect()));
        while let Ok((c, _)) = l.accept().await {
            tokio::spawn(relay(c, track.clone(), load.clone(), user.clone(), pass.clone()));
        }
    });
    Ok(url)
}

/// Connections on each way of a torrent.
#[derive(Clone)]
struct Load(Arc<Vec<AtomicU32>>);

/// One of them, until it is dropped.
struct Spot(Load, usize);

impl Drop for Spot {
    fn drop(&mut self) {
        self.0.0[self.1].fetch_sub(1, Relaxed);
    }
}

/// The way for the next peer. A torrent often has few good peers, and one that lands on a slow network stays slow: a
/// network that answers in 10 ms gets ten connections for each one of a network that takes 100 ms.
fn next(open: &[(usize, Option<u32>, u32)]) -> Option<usize> {
    open.iter().min_by_key(|(_, ping, busy)| (*busy as u64 + 1) * ping.unwrap_or(1000).max(1) as u64).map(|o| o.0)
}

async fn relay(mut c: TcpStream, track: Arc<Track>, load: Load, user: String, pass: String) -> std::io::Result<()> {
    let bad = || std::io::Error::other("socks");
    let at = tokio::time::timeout(Duration::from_secs(10), greet(&mut c, &user, &pass)).await.map_err(|_| bad())??;
    let mine = track.clone();
    let dialed = tokio::task::spawn_blocking(move || {
        let to = at.to_socket_addrs().ok()?.min_by_key(|a| a.is_ipv6())?;
        // Asked every time: a VPN may have come up since the start.
        let now = ways(&to);
        let seen = networks::glance().nets;
        let ping = |w: &Way| seen.iter().find(|n| n.net.id == w.id).and_then(|n| n.ping);
        let open: Vec<_> = mine.ways.iter().enumerate().filter(|(_, w)| now.contains(w)).map(|(i, w)| (i, ping(w), load.0[i].load(Relaxed))).collect();
        // Networks that came after the start are not in the list; what they bring counts for the first one.
        let i = next(&open).unwrap_or(0);
        load.0[i].fetch_add(1, Relaxed);
        let spot = Spot(load, i);
        let way = now.iter().find(|w| **w == mine.ways[i]).or(now.first())?;
        Some((dial(way.number(), &to, Duration::from_secs(8)).ok()?, i, spot))
    });
    let Some((s, i, _spot)) = dialed.await.map_err(|_| bad())? else {
        return c.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    };
    s.set_nonblocking(true)?;
    let s = TcpStream::from_std(s)?;
    c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let ((from_peer, to_peer), (from_us, to_us)) = (s.into_split(), c.into_split());
    let up = tokio::spawn(copy(from_us, to_peer, None));
    let end = copy(from_peer, to_us, Some((track, i))).await;
    up.abort();
    end
}

async fn copy(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, count: Option<(Arc<Track>, usize)>) -> std::io::Result<()> {
    let mut buf = vec![0u8; 32_768];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        if let Some((t, i)) = &count {
            t.got[*i].fetch_add(n as i64, Relaxed);
        }
        to.write_all(&buf[..n]).await?;
    }
}

/// The SOCKS5 greeting, password and request (RFC 1928 and 1929). Returns where to connect.
async fn greet(c: &mut (impl AsyncRead + AsyncWrite + Unpin), user: &str, pass: &str) -> std::io::Result<(String, u16)> {
    let bad = || std::io::Error::other("socks");
    let (ver, n) = (c.read_u8().await?, c.read_u8().await?);
    let mut how = vec![0; n as usize];
    c.read_exact(&mut how).await?;
    if ver != 5 || !how.contains(&2) {
        return Err(bad());
    }
    c.write_all(&[5, 2]).await?;
    c.read_u8().await?;
    let (mut u, mut p) = (vec![0; c.read_u8().await? as usize], Vec::new());
    c.read_exact(&mut u).await?;
    p.resize(c.read_u8().await? as usize, 0);
    c.read_exact(&mut p).await?;
    let ok = u == user.as_bytes() && p == pass.as_bytes();
    c.write_all(&[1, !ok as u8]).await?;
    let mut head = [0; 4];
    c.read_exact(&mut head).await?;
    if !ok || head[..2] != [5, 1] {
        return Err(bad());
    }
    let host = match head[3] {
        1 => std::net::Ipv4Addr::from(c.read_u32().await?).to_string(),
        4 => std::net::Ipv6Addr::from(c.read_u128().await?).to_string(),
        3 => {
            let mut name = vec![0; c.read_u8().await? as usize];
            c.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| bad())?
        }
        _ => return Err(bad()),
    };
    Ok((host, c.read_u16().await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socks() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ask = |pass: &'static str| rt.block_on(async move {
            let (mut us, mut them) = tokio::io::duplex(256);
            let mut say = vec![5, 1, 2, 1, 2, b'm', b'e', pass.len() as u8];
            say.extend(pass.as_bytes());
            say.extend([5, 1, 0, 3, 5]);
            say.extend(b"a.com\x1a\xe1");
            us.write_all(&say).await.unwrap();
            greet(&mut them, "me", "key").await
        });
        assert_eq!(ask("key").unwrap(), ("a.com".to_string(), 6881));
        assert!(ask("bad").is_err());
    }

    #[test]
    fn quick_network_first() {
        let share = |pings: [Option<u32>; 2], peers: usize| {
            let mut busy = [0, 0];
            (0..peers).for_each(|_| busy[next(&[(0, pings[0], busy[0]), (1, pings[1], busy[1])]).unwrap()] += 1);
            busy
        };
        assert_eq!(share([Some(111), Some(6)], 4), [0, 4]);
        assert_eq!(share([Some(100), Some(10)], 44), [4, 40]);
        assert_eq!(share([None, None], 10), [5, 5]);
        assert_eq!(share([None, Some(20)], 40), [0, 40]);
        assert_eq!(next(&[]), None);
    }

    #[test]
    fn landing() {
        let dir = std::env::temp_dir().join(format!("madify-torrent-{}", std::process::id()));
        let work = dir.join("x.part");
        let fill = |names: &[&str]| {
            std::fs::create_dir_all(&work).unwrap();
            names.iter().for_each(|n| std::fs::write(work.join(n), b"a").unwrap());
        };
        for want in ["a.mkv", "a (1).mkv"] {
            fill(&["a.mkv"]);
            assert_eq!(land(&work, &dir, "a.mkv").unwrap(), dir.join(want));
            assert!(dir.join(want).is_file() && !work.exists());
        }
        for want in ["set 1.0", "set 1.0 (1)"] {
            fill(&["a", "b"]);
            assert_eq!(land(&work, &dir, "set 1.0").unwrap(), dir.join(want));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Needs the internet: `TORRENT=file-or-magnet cargo test --release torrent_live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn torrent_live() {
        let from = std::env::var("TORRENT").unwrap();
        let seed = if from.starts_with("magnet:") { Seed::Magnet(from) } else { Seed::File(std::fs::read(from).unwrap()) };
        let dir = std::env::temp_dir().join("madify-torrent-live");
        std::fs::create_dir_all(&dir).unwrap();
        let (at, job) = (Instant::now(), start(seed, "test", &dir));
        let mut shown = Instant::now();
        while job.state.load(Relaxed) != DONE && job.state.load(Relaxed) != STOPPED && at.elapsed() < Duration::from_secs(100) {
            std::thread::sleep(Duration::from_millis(100));
            if shown.elapsed() > Duration::from_secs(5) {
                shown = Instant::now();
                println!("{:?} {}/{} {}", at.elapsed(), job.got.load(Relaxed), job.total.load(Relaxed), job.track.as_ref().unwrap().json());
            }
        }
        println!("{:?} {:?} state {} {}", at.elapsed(), job.path(), job.state.load(Relaxed), job.why());
        assert_eq!(job.state.load(Relaxed), DONE);
        assert!(!dir.read_dir().unwrap().flatten().any(|f| f.path().extension().is_some_and(|e| e == "part")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

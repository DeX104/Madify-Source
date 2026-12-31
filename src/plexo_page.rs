//! The Plexo page (`madify://plexo`): a web page of our own, in `assets/plexo`, that asks for the state once a second
//! and sends what the user clicks. Only messages from its own address get here; see `engine::PLEXO`.
use super::*;
use crate::media::torrent::{self, Seed};

pub const NAME: &str = "madify://plexo";
/// Torrent files are small; anything larger is something else.
const LARGEST: u64 = 10 << 20;

/// The address the engine opens for `madify://plexo`. Others stay as they are.
pub fn real(url: &str) -> &str {
    if url.trim_end_matches('/').eq_ignore_ascii_case(NAME) { engine::PLEXO } else { url }
}

impl App {
    pub(super) fn plexo_open(&mut self) {
        match self.tabs.iter().position(|t| t.page == Page::Web && engine::is_plexo(&t.url)) {
            Some(i) => self.activate(i),
            None if self.cur().page == Page::Home && self.cur().view.is_none() && self.cur().burn.is_none() => self.navigate(NAME),
            None => self.open_new(NAME),
        }
    }

    /// Show the page with a torrent that starts once the user agrees.
    pub(super) fn plexo_offer(&mut self, name: String, seed: Seed) {
        self.seed = Some((name, seed));
        self.plexo_open();
        self.plexo_all();
    }

    pub(super) fn plexo_file(&mut self, name: String, path: &std::path::Path) {
        let small = std::fs::metadata(path).is_ok_and(|m| m.len() <= LARGEST);
        match std::fs::read(path).ok().filter(|_| small) {
            Some(b) => self.plexo_offer(name, Seed::File(b)),
            None => self.modals.push(Modal::Msg(tr("Torrent ini tidak bisa dibaca").into())),
        }
    }

    fn plexo_post(&self, tab: u64, v: serde_json::Value) {
        // The tab may show another site by now, which must not learn about the downloads.
        if let Some(v8) = self.index(tab).and_then(|i| self.tabs[i].view.as_ref()).filter(|v| engine::is_plexo(&v.source())) {
            v8.post_msg(&serde_json::json!({ "plexo": v }).to_string());
        }
    }

    pub(super) fn plexo_say(&self, tab: u64, text: &str) {
        self.plexo_post(tab, serde_json::json!({ "say": text }));
    }

    fn plexo_state(&mut self, tab: u64) {
        self.dl_poll();
        let mut v = serde_json::json!(crate::media::networks::glance());
        v["off"] = serde_json::json!(self.set.plexo_off);
        v["streams"] = self.set.plexo_streams.into();
        v["auto"] = self.set.split_dl.into();
        v["folder"] = crate::media::target_dir(&self.set.downloads).display().to_string().into();
        v["pending"] = self.seed.as_ref().map(|s| s.0.clone()).into();
        v["jobs"] = self.dl_tracks().into();
        self.plexo_post(tab, v);
    }

    /// Bring every open Plexo page up to date at once.
    pub(super) fn plexo_all(&mut self) {
        let ids: Vec<u64> = self.tabs.iter().filter(|t| engine::is_plexo(&t.url)).map(|t| t.id).collect();
        ids.into_iter().for_each(|id| self.plexo_state(id));
    }

    fn plexo_torrent(&mut self, tab: u64, name: &str, seed: Seed) {
        let dir = crate::media::target_dir(&self.set.downloads);
        let keep = self.dl_keep(tab);
        self.dl_job(torrent::start(seed, name, &dir), keep);
        self.plexo_say(tab, "");
    }

    pub(super) fn plexo_msg(&mut self, tab: u64, msg: &str) {
        let m: serde_json::Value = serde_json::from_str(msg).unwrap_or_default();
        let m = &m["plexo"];
        let text = |k: &str| m[k].as_str().unwrap_or_default().to_string();
        let on = m["on"].as_bool().unwrap_or(false);
        match m["c"].as_str().unwrap_or_default() {
            "add" => {
                let url = text("url");
                match url.get(..7).map(str::to_ascii_lowercase).as_deref() {
                    Some("magnet:") => self.plexo_torrent(tab, "torrent", Seed::Magnet(url)),
                    Some("http://" | "https:/") => self.dl_add(tab, url),
                    _ => {}
                }
            }
            "file" => {
                use base64::Engine as _;
                match base64::engine::general_purpose::STANDARD.decode(text("data")) {
                    Ok(b) if !b.is_empty() && b.len() as u64 <= LARGEST => self.plexo_torrent(tab, &text("name"), Seed::File(b)),
                    _ => self.plexo_say(tab, "This torrent cannot be read."),
                }
            }
            "take" => {
                if let Some((name, seed)) = self.seed.take() {
                    let name = if matches!(seed, Seed::Magnet(_)) { "torrent" } else { name.trim_end_matches(".torrent") };
                    self.plexo_torrent(tab, name, seed);
                }
            }
            "leave" => self.seed = None,
            "act" => {
                let what = match text("what").as_str() { "open" => 0, "pause" => 1, "cancel" => 2, "show" => 3, "drop" => 4, _ => return };
                self.dl_track_act(m["id"].as_u64().unwrap_or(0), what);
            }
            "net" => {
                let id = text("id");
                self.set.plexo_off.retain(|o| *o != id);
                if !on && self.set.plexo_off.len() < 50 {
                    self.set.plexo_off.push(id);
                }
                self.plexo_setup();
            }
            "streams" => {
                self.set.plexo_streams = m["n"].as_u64().unwrap_or(4).clamp(1, 8) as usize;
                self.plexo_setup();
            }
            "auto" => {
                self.set.split_dl = on;
                engine::SPLIT.set(on);
                self.save_settings();
            }
            "folder" => self.modals.push(Modal::DownloadDir),
            "wifi" => {
                let ok = crate::media::networks::join(&text("id"), &text("network"));
                self.plexo_say(tab, if ok { "Connecting… The list above changes in a few seconds." } else { "Windows could not connect to this network." });
            }
            _ => {}
        }
        self.plexo_state(tab);
    }

    fn plexo_setup(&mut self) {
        crate::media::plexo::setup(self.set.plexo_streams, &self.set.plexo_off);
        self.save_settings();
    }
}

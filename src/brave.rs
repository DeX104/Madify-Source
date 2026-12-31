//! Brave's ad blocker: the `adblock` crate from brave/adblock-rust, with the filter lists that Brave turns on by itself.
//! The lists are downloaded from their own publishers and kept in the data folder. Until they are there, the package in
//! `blocker.rs` works alone.
use crate::google::http_max;
use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use adblock::resources::{PermissionMask, Resource};
use adblock::Engine;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

const CATALOG: &str = "https://raw.githubusercontent.com/brave/adblock-resources/master/filter_lists/list_catalog.json";
const RESOURCES: &str = "https://raw.githubusercontent.com/brave/adblock-resources/master/dist/resources.json";
/// Scriptlets of uBlock Origin, made by `tools/scriptlets.mjs`.
const UBLOCK: &[u8] = include_bytes!("../assets/ublock.json");
const DAY: Duration = Duration::from_secs(24 * 3600);

static ENGINE: RwLock<Option<Arc<Engine>>> = RwLock::new(None);

fn engine() -> Option<Arc<Engine>> {
    ENGINE.read().ok()?.clone()
}

/// The lists are loaded.
pub fn ready() -> bool {
    ENGINE.read().is_ok_and(|e| e.is_some())
}

/// Load the saved lists, then keep them up to date in the background. Only the first call does anything.
pub fn start(dir: &Path) {
    static ONCE: OnceLock<()> = OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    let home = dir.join("brave");
    if let Some(e) = stored(&home) {
        put(e);
    }
    std::thread::spawn(move || loop {
        let fresh = std::fs::metadata(home.join("engine.dat")).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a < DAY));
        let mut wait = 3600;
        if !fresh || !ready() {
            match update(&home) {
                Some(e) => put(e),
                None => wait = 600,
            }
        }
        std::thread::sleep(Duration::from_secs(wait));
    });
}

fn put(e: Engine) {
    if let Ok(mut now) = ENGINE.write() {
        *now = Some(Arc::new(e));
    }
}

fn resources(brave: &[u8]) -> Option<Vec<Resource>> {
    let mut all: Vec<Resource> = serde_json::from_slice(brave).ok()?;
    all.extend(serde_json::from_slice::<Vec<Resource>>(UBLOCK).ok()?);
    Some(all)
}

/// The engine as it was last saved. None as well when another version of the crate wrote it.
fn stored(home: &Path) -> Option<Engine> {
    let mut e = Engine::default();
    e.deserialize(&std::fs::read(home.join("engine.dat")).ok()?).ok()?;
    e.use_resources(resources(&std::fs::read(home.join("resources.json")).ok()?)?);
    Some(e)
}

/// Another window of Madify may read the file at the same moment, so it is replaced in one step.
fn save(file: PathBuf, data: &[u8]) -> Option<()> {
    let part = file.with_extension(format!("{}.part", std::process::id()));
    std::fs::write(&part, data).and_then(|_| std::fs::rename(&part, &file)).ok()
}

fn get(url: &str) -> Option<Vec<u8>> {
    url.starts_with("https://").then(|| http_max("GET", url, "", &[], 40_000_000).ok()).flatten()
}

/// Addresses of the lists that Brave turns on by itself on Windows, with the permissions of each.
fn defaults(catalog: &[u8]) -> Option<Vec<(String, u8)>> {
    let v: serde_json::Value = serde_json::from_slice(catalog).ok()?;
    let ours = |l: &&serde_json::Value| {
        l["default_enabled"] == true && l["platforms"].as_array().is_none_or(|p| p.is_empty() || p.iter().any(|p| p == "WINDOWS"))
    };
    let of = |l: &serde_json::Value| {
        let mask = l["permission_mask"].as_u64().unwrap_or(0) as u8;
        l["sources"].as_array().into_iter().flatten().filter_map(|s| s["url"].as_str()).map(|u| (u.to_string(), mask)).collect::<Vec<_>>()
    };
    Some(v.as_array()?.iter().filter(ours).flat_map(of).collect())
}

fn update(home: &Path) -> Option<Engine> {
    let sources = defaults(&get(CATALOG)?)?;
    let brave = get(RESOURCES)?;
    let all = resources(&brave)?;
    let mut set = FilterSet::new(false);
    let mut got = 0;
    for (url, mask) in &sources {
        let Some(raw) = get(url) else { continue };
        got += 1;
        set.add_filter_list(for_chromium(&String::from_utf8_lossy(&raw)), ParseOptions { permissions: PermissionMask::from_bits(*mask), ..Default::default() });
    }
    // One publisher that is away must not stop the others, but half a set must not replace a whole one.
    if got == 0 || got * 4 < sources.len() * 3 {
        return None;
    }
    let mut e = Engine::new_with_filter_set(set);
    std::fs::create_dir_all(home).ok()?;
    // Not saved, for example on a full disk: the lists still work until Madify closes.
    let _ = save(home.join("resources.json"), &brave).and_then(|_| save(home.join("engine.dat"), &e.serialize()));
    e.use_resources(all);
    Some(e)
}

/// Leave out the parts of a list meant for other browsers: `!#if env_firefox` … `!#else` … `!#endif`.
fn for_chromium(list: &str) -> String {
    let term = |t: &str| {
        let t = t.trim();
        let name = t.trim_start_matches('!');
        matches!(name, "true" | "env_chromium" | "ext_ublock" | "cap_user_stylesheet") != t.starts_with('!')
    };
    let mut open: Vec<bool> = Vec::new();
    let mut out = String::with_capacity(list.len());
    for l in list.lines() {
        if let Some(c) = l.strip_prefix("!#if ") {
            open.push(c.replace(['(', ')'], "").split("||").any(|any| any.split("&&").all(term)));
        } else if l.starts_with("!#else") {
            if let Some(o) = open.last_mut() {
                *o = !*o;
            }
        } else if l.starts_with("!#endif") {
            open.pop();
        } else if open.iter().all(|o| *o) {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Block,
    /// Answer with this harmless file, so that the page does not notice: type and content.
    Swap(String, Vec<u8>),
}

/// What to do with a request from `page`. `kind` is a resource type as filter lists name it.
pub fn check(url: &str, page: &str, kind: &str) -> Verdict {
    engine().map_or(Verdict::Allow, |e| judge(&e, url, page, kind))
}

fn judge(e: &Engine, url: &str, page: &str, kind: &str) -> Verdict {
    let Ok(r) = Request::new(url, page, kind, "GET") else { return Verdict::Allow };
    let r = e.check_network_request(&r);
    if !r.should_block() {
        return Verdict::Allow;
    }
    r.redirect.as_deref().and_then(data_url).map_or(Verdict::Block, |(mime, body)| Verdict::Swap(mime, body))
}

fn data_url(s: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine as _;
    let (mime, body) = s.strip_prefix("data:")?.split_once(";base64,")?;
    Some((mime.into(), base64::engine::general_purpose::STANDARD.decode(body).ok()?))
}

/// Script for the page at `url`: hides its ads, and runs the scriptlets its filters ask for. It has to be there before
/// the scripts of the page.
pub fn page_script(url: &str) -> Option<String> {
    script(&*engine()?, url)
}

fn script(e: &Engine, url: &str) -> Option<String> {
    let r = e.url_cosmetic_resources(url);
    let mut css = String::new();
    for s in &r.hide_selectors {
        css += &format!("{s}{{display:none!important}}\n");
    }
    // The package of `blocker.rs` may hide these.
    for s in &r.exceptions {
        css += &format!("{s}{{display:revert!important}}\n");
    }
    for a in &r.procedural_actions {
        css += &plain_css(a).unwrap_or_default();
    }
    if css.is_empty() && r.injected_script.is_empty() {
        return None;
    }
    let host = serde_json::to_string(crate::store::host_of(url)).ok()?;
    let css = serde_json::to_string(&css).ok()?;
    // The script stays registered until the next navigation, so other sites and frames are told apart by their address.
    Some(format!(
        "if(window===top&&location.host==={host}){{try{{const s=new CSSStyleSheet();s.replaceSync({css});document.adoptedStyleSheets=[...document.adoptedStyleSheets,s]}}catch(e){{}}\
         (function(){{const scriptletGlobals={{}};let deAmpEnabled=false;\n{}\n}})()}}",
        r.injected_script
    ))
}

/// A rule that needs no more than CSS: one plain selector that is styled or removed.
/// shortcut: rules such as `:has-text()` are skipped, port Brave's content_cosmetic.ts when sites need them
fn plain_css(action: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(action).ok()?;
    let [one] = v["selector"].as_array()?.as_slice() else { return None };
    let sel = (one["type"] == "css-selector").then(|| one["arg"].as_str()).flatten()?;
    match v["action"]["type"].as_str()? {
        "style" => Some(format!("{sel}{{{}}}\n", v["action"]["arg"].as_str()?)),
        "remove" => Some(format!("{sel}{{display:none!important}}\n")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(list: &str) -> Engine {
        let mut set = FilterSet::new(false);
        set.add_filter_list(for_chromium(list), ParseOptions { permissions: PermissionMask::from_bits(1), ..Default::default() });
        let mut e = Engine::new_with_filter_set(set);
        e.use_resources(resources(b"[]").unwrap());
        e
    }

    #[test]
    fn requests() {
        let e = made("||ads.com^\n@@||ads.com/ok.js\n||swap.com/a.js$script,redirect=noop.js\n");
        let ask = |url| judge(&e, url, "https://news.com/", "script");
        assert_eq!(ask("https://ads.com/x.js"), Verdict::Block);
        assert_eq!(ask("https://ads.com/ok.js"), Verdict::Allow);
        assert_eq!(ask("https://news.com/x.js"), Verdict::Allow);
        assert!(matches!(ask("https://swap.com/a.js"), Verdict::Swap(m, b) if m.contains("javascript") && !b.is_empty()));
    }

    #[test]
    fn pages() {
        let e = made("news.com###ad\nnews.com##+js(set-constant, adsOn, false)\nnews.com##body:style(overflow:auto!important)\n");
        let s = script(&e, "https://news.com/a").unwrap();
        assert!(s.contains("#ad{display:none!important}") && s.contains("adsOn") && s.contains("overflow:auto!important") && s.contains(r#"location.host==="news.com""#));
        assert!(script(&e, "https://other.com/").is_none());
    }

    #[test]
    fn survives_saving() {
        let mut e = Engine::default();
        e.deserialize(&made("||ads.com^\n").serialize()).unwrap();
        assert_eq!(judge(&e, "https://ads.com/x.js", "https://news.com/", "script"), Verdict::Block);
    }

    #[test]
    fn parts_for_other_browsers() {
        let l = "a\n!#if env_firefox\nb\n!#else\nc\n!#endif\n!#if !env_firefox && env_chromium\nd\n!#if env_safari\ne\n!#endif\n!#endif\nf\n";
        assert_eq!(for_chromium(l), "a\nc\nd\nf\n");
    }

    #[test]
    fn catalog() {
        let c = br#"[{"default_enabled":true,"permission_mask":1,"sources":[{"url":"https://a/"}]},
            {"default_enabled":true,"platforms":["IOS"],"sources":[{"url":"https://b/"}]},
            {"default_enabled":false,"sources":[{"url":"https://c/"}]}]"#;
        assert_eq!(defaults(c), Some(vec![("https://a/".into(), 1)]));
    }

    /// Needs the internet: `cargo test --release brave_live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn brave_live() {
        let dir = std::env::temp_dir().join(format!("madify-brave-{}", std::process::id()));
        let at = std::time::Instant::now();
        let e = update(&dir).unwrap();
        println!("built in {:?}", at.elapsed());
        let at = std::time::Instant::now();
        assert!(stored(&dir).is_some());
        println!("loaded in {:?}, {} bytes", at.elapsed(), std::fs::metadata(dir.join("engine.dat")).unwrap().len());
        for (url, page) in [("https://securepubads.g.doubleclick.net/tag/js/gpt.js", "https://www.repubblica.it/"), ("https://www.google-analytics.com/analytics.js", "https://example.com/"), ("https://static.criteo.net/js/ld/publishertag.js", "https://example.com/"), ("https://c.amazon-adsystem.com/aax2/apstag.js", "https://example.com/")] {
            let r = e.check_network_request(&Request::new(url, page, "script", "GET").unwrap());
            println!("{url}: block {}, swapped {}", r.should_block(), r.redirect.is_some());
            assert!(r.should_block());
        }
        assert_eq!(judge(&e, "https://www.wikipedia.org/portal/x.js", "https://www.wikipedia.org/", "script"), Verdict::Allow);
        let yt = e.url_cosmetic_resources("https://www.youtube.com/watch?v=1");
        let none = e.url_cosmetic_resources("https://madify.invalid/");
        println!("youtube: {} bytes of scriptlets, {} selectors; any site: {} selectors", yt.injected_script.len(), yt.hide_selectors.len(), none.hide_selectors.len());
        assert!(yt.injected_script.len() > 1000);
        let at = std::time::Instant::now();
        (0..1000).for_each(|i| { judge(&e, &format!("https://cdn.example.com/lib/{i}.js"), "https://news.com/", "script"); });
        println!("1000 checks in {:?}", at.elapsed());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

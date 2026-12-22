//! Never download what you already have. When a link points to a new version of something whose
//! old version is on this computer, fetch a tiny ready-made patch and rebuild the new one here.
//!
//! Patches and a list of them live on an ordinary web page (`UNDERTOW_UPDATES`, meant to be a
//! GitHub release filled by a scheduled GitHub job: see `undertow update make`). The list is one
//! line per patch, tab-separated: `link  old-fingerprint  patch-file  patch-sha256  patch-bytes`.
//!
//! Nothing here needs trusting blindly: before a patch is used, the table of contents of the
//! real file is read from its own site (a few hundred KB at most), and what gets rebuilt has to
//! match it. If anything at all doesn't fit, the file is simply downloaded the normal way.

use crate::args::Args;
use crate::get::{self, Outcome, Progress};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;
use ut_delta::archive;

/// Where patches are published: a release of this project filled daily by a GitHub job.
const HOME: &str = "https://github.com/mroppandoro-del/undertow/releases/download/updates";

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn plain_link(url: &str) -> &str { url.split(['?', '#']).next().unwrap_or(url) }

fn fetch(url: &str, limit: u64, extra: &[&str]) -> Result<Vec<u8>, String> {
    let o = Command::new(get::curl()).args(["-sS", "-L", "--fail", "--connect-timeout", "5", "--speed-limit", "1", "--speed-time", "10", "--max-filesize", &limit.to_string()]).args(extra).arg(url).output().map_err(|e| e.to_string())?;
    if !o.status.success() { return Err(String::from_utf8_lossy(&o.stderr).trim().to_string()); }
    Ok(o.stdout)
}

/// Zip-like files in a folder, newest first.
fn archives(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| {
        let p = e.path();
        let ext = p.extension()?.to_string_lossy().to_ascii_lowercase();
        if !["zip", "jar", "whl", "vsix", "msix", "nupkg", "apk"].contains(&&*ext) { return None; }
        Some((e.metadata().ok()?.modified().ok()?, p))
    }).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().take(300).map(|x| x.1).collect()
}

/// Get `url` as an update of something already here. None: not possible, download it normally.
pub fn try_update(url: &str, out: &str, quiet: bool, progress: &Progress) -> Option<Outcome> {
    let home = std::env::var("UNDERTOW_UPDATES").unwrap_or_else(|_| HOME.into());
    if home.is_empty() { return None; }
    match update_from(&home, url, Path::new(out), progress) {
        Ok(o) => o,
        Err(e) => { if !quiet { eprintln!("(no shortcut this time: {e})"); } progress.got.store(0, Relaxed); None }
    }
}

fn update_from(home: &str, url: &str, out: &Path, progress: &Progress) -> Result<Option<Outcome>, String> {
    let t0 = Instant::now();
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let here = archives(dir);
    if here.is_empty() { return Ok(None); } // nothing to start from, so nothing to ask about
    // No list to be had (offline, blocked, none yet) is nothing to report: just download.
    let Ok(list) = fetch(&format!("{home}/updates.tsv"), 20 << 20, &["--compressed"]) else { return Ok(None) };
    let list = String::from_utf8(list).map_err(|e| e.to_string())?;
    let mut offers: Vec<Vec<&str>> = list.lines().map(|l| l.split('\t').collect::<Vec<_>>()).filter(|l| l.len() == 5 && l[0] == plain_link(url)).collect();
    if offers.is_empty() { return Ok(None); }
    offers.sort_by_key(|o| o[4].parse::<u64>().unwrap_or(u64::MAX)); // smallest patch first
    // Do we have one of the versions these start from?
    let have: Vec<(String, PathBuf)> = here.into_iter().filter_map(|p| Some((hex(&archive::fingerprint(&archive::contents(&p).ok()?)), p))).collect();
    let Some((offer, old)) = offers.iter().find_map(|o| have.iter().find(|h| h.0 == o[1]).map(|h| (o, &h.1))) else { return Ok(None) };

    // What the real file holds, from its own site.
    let p = get::probe(url, None)?;
    let (Some(size), true) = (p.size, p.ranges) else { return Ok(None) };
    progress.total.store(size, Relaxed);
    let mut fetched = list.len() as u64;
    let real = archive::contents_of(size, |at, n| {
        let b = fetch(&p.url, n as u64 + 1, &["-r", &format!("{at}-{}", at + n as u64 - 1)])?;
        fetched += b.len() as u64;
        if b.len() == n { Ok(b) } else { Err("the site sent something else".into()) }
    })?;

    let name = offer[2];
    if name.contains(['/', '\\', '?', '#']) || name.starts_with('.') { return Err("odd patch name".into()); }
    let bytes = fetch(&format!("{home}/{name}"), offer[4].parse::<u64>().map_err(|e| e.to_string())?, &[])?;
    fetched += bytes.len() as u64;
    if hex(&ut_delta::sha256(&bytes)) != offer[3] { return Err("the patch arrived damaged".into()); }
    progress.got.store(fetched, Relaxed);
    let (patch, part) = (PathBuf::from(format!("{}.patch", out.display())), PathBuf::from(format!("{}.part", out.display())));
    let _ = std::fs::remove_file(&part);
    std::fs::write(&patch, bytes).map_err(|e| e.to_string())?;
    let r = archive::rebuild(old, &patch, &part).and_then(|_| {
        if archive::fingerprint(&archive::contents(&part)?) != archive::fingerprint(&real) { return Err("the site has a different version by now".into()); }
        std::fs::rename(&part, out).map_err(|e| e.to_string())
    });
    let _ = std::fs::remove_file(&patch);
    if let Err(e) = r { let _ = std::fs::remove_file(&part); return Err(e); }
    progress.got.store(size, Relaxed);
    Ok(Some(Outcome { bytes: size, fetched, secs: t0.elapsed().as_secs_f64(), per_route: vec![fetched], raced: 0 }))
}

pub fn run(a: &Args) -> Result<(), String> {
    let usage = "usage: undertow update make OLD.zip NEW.zip --url LINK-TO-NEW --dir DIR | undertow update apply OLD.zip PATCH NEW.zip";
    let p = |i: usize| a.pos.get(i).map(|s| Path::new(s.as_str())).ok_or(usage);
    match a.pos.get(1).map(|s| s.as_str()) {
        Some("apply") => archive::rebuild(p(2)?, p(3)?, p(4)?).map(|r| println!("rebuilt {} files, every one checked", r.files)),
        Some("make") => {
            let (url, dir) = (a.get("url").ok_or(usage)?, Path::new(a.get("dir").ok_or(usage)?));
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let old = hex(&archive::fingerprint(&archive::contents(p(2)?)?));
            let new = hex(&archive::fingerprint(&archive::contents(p(3)?)?));
            let name = format!("{}-{}.utp", &old[..16], &new[..16]);
            let r = archive::make(p(2)?, p(3)?, &dir.join(&name))?;
            let full = p(3)?.metadata().map_err(|e| e.to_string())?.len();
            if r.patch_bytes > full / 2 {
                let _ = std::fs::remove_file(dir.join(&name));
                println!("{name}: not worth it, {:.1} of {:.1} MB", r.patch_bytes as f64 / 1e6, full as f64 / 1e6);
                return Ok(());
            }
            let sum = hex(&ut_delta::sha256(&std::fs::read(dir.join(&name)).map_err(|e| e.to_string())?));
            let list = dir.join("updates.tsv");
            let mut text: String = std::fs::read_to_string(&list).unwrap_or_default().lines().filter(|l| !l.contains(&name)).map(|l| format!("{l}\n")).collect();
            text.push_str(&format!("{}\t{old}\t{name}\t{sum}\t{}\n", plain_link(url), r.patch_bytes));
            std::fs::write(&list, text).map_err(|e| e.to_string())?;
            println!("{name}: {} files the same, {} patched, {} new; {:.3} MB", r.same, r.patched, r.fresh, r.patch_bytes as f64 / 1e6);
            Ok(())
        }
        _ => Err(usage.into()),
    }
}

//! "Test my internet": open well-known sites with and without Undertow, each pair at the same
//! moment so both see the same line, and say plainly which was better, if either.
//!
//! Kept fair: random order, both sides use the same tool, Undertow's habit prediction is off (a
//! fixed list of sites is exactly the kind of habit it would learn), and "better" is only said
//! when luck is an unlikely explanation. Only the headers of each front page are fetched.

use crate::get;
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use ut_tunnel::Hub;

const SITES: &str = "www.wikipedia.org github.com www.python.org www.rust-lang.org www.debian.org www.mozilla.org www.w3.org
www.kernel.org www.bbc.com www.lemonde.fr www.nytimes.com stackoverflow.com www.reddit.com www.apple.com www.wikimedia.org
www.amazon.com www.ebay.com www.netflix.com www.spotify.com www.twitch.tv store.steampowered.com www.imdb.com www.cnn.com
www.nasa.gov www.mit.edu www.cam.ac.uk www.ietf.org nodejs.org www.php.net www.postgresql.org www.microsoft.com
www.docker.com www.cloudflare.com www.adobe.com www.dropbox.com www.paypal.com www.booking.com www.airbnb.com archive.org www.google.com";
const ROUNDS: usize = 2;
/// Longer than this and a page feels stuck.
pub const STUCK_MS: f64 = 1000.0;
const GIVE_UP_MS: f64 = 10_000.0;

/// Milliseconds until each site answered: without Undertow, and with it.
pub type Pair = [Option<f64>; 2];

#[derive(Default, Clone)]
pub struct Test { pub pairs: Vec<Pair>, pub verdict: Option<Verdict> }

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict { pub kind: &'static str, pub title: String, pub text: String }

/// A door into the proxy for the test alone: shares what `hub` knows about the line, but neither
/// predicts nor learns habits. Opened once.
fn door(hub: &Arc<Hub>) -> Result<u16, String> {
    static PORT: OnceLock<u16> = OnceLock::new();
    if let Some(p) = PORT.get() { return Ok(*p); }
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot open a local port: {e}"))?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    let hub = hub.clone();
    std::thread::spawn(move || ut_tunnel::run_local_unpredicted(l, hub));
    Ok(*PORT.get_or_init(|| port))
}

fn open(site: &str, proxy: Option<u16>) -> f64 {
    let mut c = Command::new(get::curl());
    c.args(["-s", "-I", "-o", if cfg!(windows) { "NUL" } else { "/dev/null" }, "-w", "%{time_starttransfer} %{http_code}", "--max-time", "10", "-A", concat!("Undertow/", env!("CARGO_PKG_VERSION"), " line test")]);
    // Browsers don't wait for this Windows-only extra check either. Certificates are still verified.
    if cfg!(windows) { c.arg("--ssl-no-revoke"); }
    match proxy { Some(p) => c.args(["--noproxy", "", "-x", &format!("http://127.0.0.1:{p}")]), None => c.args(["--noproxy", "*"]) };
    let out = c.arg(format!("https://{site}/")).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    match out.split_once(' ') { Some((t, code)) if code.trim() != "000" => t.replace(',', ".").parse::<f64>().map_or(GIVE_UP_MS, |t| t * 1e3), _ => GIVE_UP_MS }
}

fn shuffle<T>(v: &mut [T]) {
    use std::hash::{BuildHasher, Hasher};
    for i in (1..v.len()).rev() { let r = std::collections::hash_map::RandomState::new().build_hasher().finish(); v.swap(i, (r % (i as u64 + 1)) as usize); }
}

/// Run the test, filling in `out` as answers arrive. About 40 seconds.
pub fn run_into(hub: &Arc<Hub>, out: &Arc<Mutex<Test>>) -> Result<(), String> {
    let port = door(hub)?;
    let mut order = Vec::new();
    for _ in 0..ROUNDS { let mut s: Vec<&'static str> = SITES.split_whitespace().collect(); shuffle(&mut s); order.extend(s); }
    *out.lock().unwrap() = Test { pairs: vec![[None; 2]; order.len()], verdict: None };
    let mut jobs = Vec::new();
    let t0 = Instant::now();
    for (i, site) in order.into_iter().enumerate() {
        let mut sides = [0, 1];
        shuffle(&mut sides);
        for k in sides {
            let out = out.clone();
            jobs.push(std::thread::spawn(move || { let ms = open(site, (k == 1).then_some(port)); out.lock().unwrap().pairs[i][k] = Some(ms); }));
        }
        std::thread::sleep((t0 + Duration::from_millis(400) * (i as u32 + 1)).saturating_duration_since(Instant::now()));
    }
    for j in jobs { let _ = j.join(); }
    let mut o = out.lock().unwrap();
    o.verdict = Some(verdict(&o.pairs));
    Ok(())
}

pub fn stuck(p: &[Pair], side: usize) -> usize { p.iter().filter(|x| x[side].is_some_and(|m| m > STUCK_MS)).count() }
pub fn average(p: &[Pair], side: usize) -> f64 { let v: Vec<f64> = p.iter().filter_map(|x| x[side]).collect(); v.iter().sum::<f64>() / v.len().max(1) as f64 }

/// Is `a` more than `b` by more than luck? About 1 chance in 100 of being fooled (two standard
/// deviations and a bit of a fair coin).
fn clearly_more(a: usize, b: usize) -> bool { a > b && (a - b) as f64 >= 2.3 * ((a + b) as f64).sqrt() }

pub fn verdict(p: &[Pair]) -> Verdict {
    let n = p.len();
    let v = |kind, title: String, text: &str| Verdict { kind, title, text: text.into() };
    let dead = |side: usize| p.iter().filter(|x| x[side].is_none_or(|m| m >= GIVE_UP_MS)).count();
    if dead(0) * 10 > n * 9 && dead(1) * 10 > n * 9 { return v("none", "Couldn't reach the internet".into(), "Almost no site answered, with or without Undertow. Check your connection and try again."); }
    let (s, avg) = ([stuck(p, 0), stuck(p, 1)], [average(p, 0), average(p, 1)]);
    // Pairs where one side was noticeably quicker.
    let ahead = |a: usize, b: usize| p.iter().filter(|x| matches!((x[a], x[b]), (Some(m), Some(o)) if o - m > 30f64.max(0.15 * m))).count();
    let (won, lost) = (ahead(1, 0), ahead(0, 1));
    // Stuck on one side only: when a site is slow for both, that says nothing.
    let only = |a: usize, b: usize| p.iter().filter(|x| matches!((x[a], x[b]), (Some(m), Some(o)) if m > STUCK_MS && o <= STUCK_MS)).count();
    if clearly_more(only(0, 1), only(1, 0)) { return v("better", format!("Without Undertow, {} of {n} pages got stuck. With it, {}.", s[0], s[1]), "It helps on your line."); }
    if clearly_more(only(1, 0), only(0, 1)) || (clearly_more(lost, won) && avg[1] > avg[0] * 1.05) { return v("worse", "Undertow made pages slower just now".into(), "Turn it off for now. Sharing this result as an issue on the project's page helps fix it."); }
    if clearly_more(won, lost) && avg[1] < avg[0] * 0.95 { return v("better", format!("Pages answered {:.0}% sooner with Undertow", (1.0 - avg[1] / avg[0]) * 100.0), if avg[1] > avg[0] * 0.8 { "A small win. The difference is bigger when the line is busy or weak." } else { "It helps on your line." }); }
    if s[0] <= 2 { return v("same", "Your line is fine right now".into(), "Undertow made no clear difference. Try again when your internet feels bad: in the evening, during a big download, or far from the router."); }
    v("same", "No clear difference this time".into(), "Some pages got stuck, but about as often with Undertow as without. Try once more: a bad line changes from minute to minute.")
}

/// `undertow test [--plain]`. Plain: with everything clever switched off, to test the test. It
/// should then find no difference.
pub fn run(a: &crate::args::Args) -> Result<(), String> {
    let clever = !a.has("plain");
    if !clever { std::env::set_var("UNDERTOW_NO_RACE", "1"); }
    if let Some(ip) = crate::wifi::default_gateway() { ut_tunnel::dns::use_router(ip); }
    let out = Arc::new(Mutex::new(Test::default()));
    println!("Opening {} well-known sites {ROUNDS} times, with and without Undertow at the same moment. About 40 seconds...", SITES.split_whitespace().count());
    run_into(&Hub::new(clever, clever), &out)?;
    let t = out.lock().unwrap();
    for (k, name) in ["without Undertow", "with Undertow"].iter().enumerate() { println!("  {name:<18}{:>3} of {} stuck (over 1 s), average {:.0} ms", stuck(&t.pairs, k), t.pairs.len(), average(&t.pairs, k)); }
    if let Some(v) = &t.verdict { println!("\n{}. {}", v.title.trim_end_matches('.'), v.text); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pairs(f: impl Fn(usize) -> (f64, f64)) -> Vec<Pair> { (0..80).map(|i| { let (a, b) = f(i); [Some(a), Some(b)] }).collect() }

    #[test]
    fn says_better_only_when_it_is() {
        assert_eq!(verdict(&pairs(|i| (if i < 11 { 1500.0 } else { 200.0 }, if i == 40 { 1200.0 } else { 190.0 }))).title, "Without Undertow, 11 of 80 pages got stuck. With it, 1.");
        assert_eq!(verdict(&pairs(|_| (300.0, 200.0))).title, "Pages answered 33% sooner with Undertow");
        assert_eq!(verdict(&pairs(|_| (200.0, 300.0))).kind, "worse");
        assert_eq!(verdict(&pairs(|i| (200.0, if i < 9 { 1800.0 } else { 200.0 }))).kind, "worse");
        assert_eq!(verdict(&pairs(|_| (200.0, 199.0))).kind, "same");
        // Two or three lucky pages prove nothing, and a site slow for both is the site's fault.
        assert_eq!(verdict(&pairs(|i| (if i < 3 { 1500.0 } else { 200.0 }, 200.0))).kind, "same");
        assert_eq!(verdict(&pairs(|i| if i < 20 { (1500.0, 1500.0) } else { (200.0, 200.0) })).kind, "same");
        assert_eq!(verdict(&pairs(|_| (GIVE_UP_MS, GIVE_UP_MS))).kind, "none");
    }

    #[test]
    fn luck_alone_is_rarely_called_a_win() {
        let mut s = 99u64;
        let mut r = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 11) as f64 / (1u64 << 53) as f64 };
        // Both sides drawn from the same bad line, 2000 times over.
        let wrong = (0..2000).filter(|_| {
            let mut one = || 100.0 + 200.0 * r() + if r() < 0.12 { 1000.0 + 1500.0 * r() } else { 0.0 };
            let p: Vec<Pair> = (0..80).map(|_| [Some(one()), Some(one())]).collect();
            verdict(&p).kind != "same"
        }).count();
        assert!(wrong < 2000 * 5 / 100, "{wrong} of 2000");
    }
}

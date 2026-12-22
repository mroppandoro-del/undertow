//! `undertow on` / `undertow off`: point this computer's proxy setting at Undertow, and put it
//! back exactly as it was. Browsers and most apps follow it. `on` refuses unless an Undertow
//! proxy is already listening, so the internet never breaks because the proxy isn't running.
//! `--dry-run` prints the commands only.
//!
//! - Windows: the per-user setting (HKCU, via `reg`), no admin.
//! - macOS: every enabled network service (Wi-Fi, Ethernet...) via `networksetup`: web, secure
//!   web and SOCKS proxy plus the bypass list. macOS may ask for your password once.
//! - Linux: no system-wide switch; set `http_proxy`/`https_proxy`/`all_proxy` or the desktop's
//!   proxy setting by hand.

use crate::args::Args;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
/// Local and home-network addresses always bypass the proxy.
const BYPASS: &str = "<local>;localhost;127.*;10.*;192.168.*;172.16.*;169.254.*";
const MAC_BYPASS: [&str; 8] = ["*.local", "localhost", "127.0.0.1", "10.0.0.0/8", "192.168.0.0/16", "172.16.0.0/12", "169.254.0.0/16", "::1"];
/// macOS proxy kinds: (name used in `-get<kind>` / `-set<kind>` / `-set<kind>state`).
const MAC_KINDS: [&str; 3] = ["webproxy", "securewebproxy", "socksfirewallproxy"];

fn backup_path() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library").join("Application Support")).unwrap_or_else(std::env::temp_dir)
    } else {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")).unwrap_or_else(std::env::temp_dir)
    };
    base.join("Undertow").join("proxy-before.txt")
}

// ---------------------------------------------------------------- Windows

/// The value of `name` in `reg query` output (language-independent: "name  TYPE  value").
pub fn reg_value(output: &str, name: &str) -> Option<String> {
    output.lines().find_map(|l| {
        let t: Vec<&str> = l.split_whitespace().collect();
        if t.len() >= 2 && t[0].eq_ignore_ascii_case(name) && t[1].starts_with("REG_") { Some(t[2..].join(" ")) } else { None }
    })
}

/// `reg` command lines that set a proxy (`Some(server)`) or restore saved values.
pub fn set_commands(enable: bool, server: Option<&str>, bypass: Option<&str>) -> Vec<Vec<String>> {
    let mut v = vec![vec!["add".into(), KEY.into(), "/v".into(), "ProxyEnable".into(), "/t".into(), "REG_DWORD".into(), "/d".into(), if enable { "1" } else { "0" }.into(), "/f".into()]];
    for (name, val) in [("ProxyServer", server), ("ProxyOverride", bypass)] {
        match val {
            Some(x) => v.push(vec!["add".into(), KEY.into(), "/v".into(), name.into(), "/t".into(), "REG_SZ".into(), "/d".into(), x.into(), "/f".into()]),
            None => v.push(vec!["delete".into(), KEY.into(), "/v".into(), name.into(), "/f".into()]),
        }
    }
    v
}

fn reg_query(name: &str) -> Option<String> {
    let o = Command::new("reg").args(["query", KEY, "/v", name]).output().ok()?;
    reg_value(&String::from_utf8_lossy(&o.stdout), name)
}

// ---------------------------------------------------------------- macOS

/// Enabled network services from `networksetup -listallnetworkservices` (the first line is an
/// explanation; disabled services start with `*`).
pub fn mac_services(out: &str) -> Vec<String> {
    out.lines().skip(1).map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('*')).map(String::from).collect()
}

/// (enabled, server, port) from `networksetup -getwebproxy SERVICE` (and the other kinds).
pub fn mac_proxy(out: &str) -> (bool, String, u16) {
    let get = |k: &str| out.lines().find_map(|l| l.split_once(':').filter(|(a, _)| a.trim() == k).map(|(_, v)| v.trim().to_string())).unwrap_or_default();
    (get("Enabled").eq_ignore_ascii_case("yes"), get("Server"), get("Port").parse().unwrap_or(0))
}

/// Bypass domains from `networksetup -getproxybypassdomains SERVICE` (empty when none are set).
pub fn mac_bypass(out: &str) -> Vec<String> {
    if out.contains("aren't any") || out.contains("are not any") { return vec![]; }
    out.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// One saved service setting, as a line of the backup file (tab-separated).
#[derive(Debug, Clone, PartialEq)]
pub enum MacSaved { Proxy { service: String, kind: String, enabled: bool, server: String, port: u16 }, Bypass { service: String, domains: Vec<String> } }

impl MacSaved {
    pub fn to_line(&self) -> String {
        match self {
            MacSaved::Proxy { service, kind, enabled, server, port } => format!("{service}\t{kind}\t{}\t{server}\t{port}", if *enabled { 1 } else { 0 }),
            MacSaved::Bypass { service, domains } => format!("{service}\tbypass\t{}", domains.join(" ")),
        }
    }
    pub fn from_line(l: &str) -> Option<MacSaved> {
        let t: Vec<&str> = l.split('\t').collect();
        match t.as_slice() {
            [s, "bypass", d] => Some(MacSaved::Bypass { service: s.to_string(), domains: d.split_whitespace().map(String::from).collect() }),
            [s, k, e, srv, p] => Some(MacSaved::Proxy { service: s.to_string(), kind: k.to_string(), enabled: *e == "1", server: srv.to_string(), port: p.parse().ok()? }),
            _ => None,
        }
    }
    /// `networksetup` command lines that put this setting back.
    pub fn restore(&self) -> Vec<Vec<String>> {
        match self {
            MacSaved::Proxy { service, kind, enabled, server, port } => {
                let mut v = Vec::new();
                if !server.is_empty() { v.push(vec![format!("-set{kind}"), service.clone(), server.clone(), port.to_string()]); }
                if !enabled || server.is_empty() { v.push(vec![format!("-set{kind}state"), service.clone(), if *enabled { "on" } else { "off" }.into()]); }
                v
            }
            MacSaved::Bypass { service, domains } => {
                let mut c = vec!["-setproxybypassdomains".to_string(), service.clone()];
                if domains.is_empty() { c.push("Empty".into()); } else { c.extend(domains.iter().cloned()); }
                vec![c]
            }
        }
    }
}

/// `networksetup` command lines that point `service` at the Undertow proxy.
pub fn mac_set_commands(service: &str, ip: &str, port: u16) -> Vec<Vec<String>> {
    let mut v: Vec<Vec<String>> = MAC_KINDS.iter().map(|k| vec![format!("-set{k}"), service.into(), ip.into(), port.to_string()]).collect();
    let mut b = vec!["-setproxybypassdomains".to_string(), service.into()];
    b.extend(MAC_BYPASS.iter().map(|s| s.to_string()));
    v.push(b);
    v
}

fn networksetup(args: &[&str]) -> String {
    Command::new("networksetup").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------- shared

fn apply(program: &str, cmds: &[Vec<String>], dry: bool) -> Result<(), String> {
    for c in cmds {
        if dry { println!("  {program} {}", c.iter().map(|x| if x.contains(' ') || x.contains(';') || x.contains('*') { format!("\"{x}\"") } else { x.clone() }).collect::<Vec<_>>().join(" ")); continue; }
        let ok = Command::new(program).args(c).output().map(|o| o.status.success() || c[0] == "delete").unwrap_or(false);
        if !ok { return Err(format!("{program} {} failed", c.join(" "))); }
    }
    Ok(())
}

fn save(bp: &PathBuf, text: &str, dry: bool) -> Result<(), String> {
    if dry { println!("would save the current setting to {}:\n{text}", bp.display()); return Ok(()); }
    std::fs::create_dir_all(bp.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(bp, text).map_err(|e| format!("saving the current setting: {e}"))
}

pub fn on(a: &Args) -> Result<(), String> {
    let listen: SocketAddr = a.get("listen").unwrap_or("127.0.0.1:1080").parse().map_err(|e| format!("--listen: {e}"))?;
    let dry = a.has("dry-run");
    let mac = cfg!(target_os = "macos") || a.get("os") == Some("macos");
    if !cfg!(windows) && !mac {
        return Err(format!("no system proxy switch on this OS. Set it by hand:\n  export http_proxy=http://{listen} https_proxy=http://{listen} all_proxy=socks5h://{listen}\nor in your desktop's network/proxy settings"));
    }
    if !dry && TcpStream::connect_timeout(&listen, Duration::from_millis(500)).is_err() {
        return Err(format!("nothing is listening on {listen}. Start `undertow proxy` (no server) or `undertow tunnel client ...` first, then run `undertow on`"));
    }
    let bp = backup_path();
    let server = listen.to_string();
    if mac {
        let services = mac_services(&networksetup(&["-listallnetworkservices"]));
        let services = if services.is_empty() && dry { vec!["Wi-Fi".to_string()] } else { services };
        if services.is_empty() { return Err("networksetup found no network services".into()); }
        if !bp.exists() {
            let mut saved = Vec::new();
            for s in &services {
                for k in MAC_KINDS {
                    let (enabled, srv, port) = mac_proxy(&networksetup(&[&format!("-get{k}"), s]));
                    saved.push(MacSaved::Proxy { service: s.clone(), kind: k.into(), enabled, server: srv, port });
                }
                saved.push(MacSaved::Bypass { service: s.clone(), domains: mac_bypass(&networksetup(&["-getproxybypassdomains", s])) });
            }
            save(&bp, &saved.iter().map(|x| x.to_line() + "\n").collect::<String>(), dry)?;
        }
        if dry { println!("would run:"); }
        let ip = listen.ip().to_string();
        for s in &services { apply("networksetup", &mac_set_commands(s, &ip, listen.port()), dry)?; }
        if !dry { println!("Done: {} now go through Undertow ({server}).\nUndo any time with: undertow off   (restores your previous settings exactly)", services.join(", ")); }
        return Ok(());
    }
    if !bp.exists() {
        let before = format!("ProxyEnable={}\nProxyServer={}\nProxyOverride={}\n",
            reg_query("ProxyEnable").unwrap_or_else(|| "0x0".into()), reg_query("ProxyServer").unwrap_or_default(), reg_query("ProxyOverride").unwrap_or_default());
        save(&bp, &before, dry)?;
    }
    if dry { println!("would run:"); }
    apply("reg", &set_commands(true, Some(&server), Some(BYPASS)), dry)?;
    if !dry { println!("Done: browsers and apps that follow the Windows proxy setting now go through Undertow ({server}).\nUndo any time with: undertow off   (restores your previous setting exactly)"); }
    Ok(())
}

pub fn off(a: &Args) -> Result<(), String> {
    let dry = a.has("dry-run");
    let mac = cfg!(target_os = "macos") || a.get("os") == Some("macos");
    if !cfg!(windows) && !mac { return Err("no system proxy switch on this OS: unset http_proxy/https_proxy/all_proxy".into()); }
    let bp = backup_path();
    let saved = std::fs::read_to_string(&bp).unwrap_or_default();
    if dry { println!("would run:"); }
    if mac {
        let items: Vec<MacSaved> = saved.lines().filter_map(MacSaved::from_line).collect();
        if items.is_empty() {
            // No saved copy: just switch Undertow's proxies off everywhere.
            for s in mac_services(&networksetup(&["-listallnetworkservices"])) {
                apply("networksetup", &MAC_KINDS.iter().map(|k| vec![format!("-set{k}state"), s.clone(), "off".into()]).collect::<Vec<_>>(), dry)?;
            }
        }
        for it in &items { apply("networksetup", &it.restore(), dry)?; }
    } else {
        let get = |k: &str| saved.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let enable = get("ProxyEnable").is_some_and(|v| v != "0x0" && v != "0");
        apply("reg", &set_commands(enable, get("ProxyServer").as_deref(), get("ProxyOverride").as_deref()), dry)?;
    }
    if !dry {
        let _ = std::fs::remove_file(&bp);
        println!("Done: your proxy setting is back to how it was{}.", if saved.is_empty() { " (no saved copy found, so the proxy is simply switched off)" } else { "" });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_reg_output_and_builds_commands() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\r\n    ProxyEnable    REG_DWORD    0x0\r\n    ProxyOverride    REG_SZ    <local>;*.corp\r\n";
        assert_eq!(reg_value(out, "ProxyEnable").as_deref(), Some("0x0"));
        assert_eq!(reg_value(out, "ProxyOverride").as_deref(), Some("<local>;*.corp"));
        assert_eq!(reg_value(out, "ProxyServer"), None);
        let c = set_commands(true, Some("127.0.0.1:1080"), None);
        assert_eq!(c[0][7], "1");
        assert_eq!(c[1][7], "127.0.0.1:1080");
        assert_eq!(c[2][0], "delete"); // restoring "no bypass list" removes the value
    }

    #[test]
    fn mac_networksetup_round_trip() {
        let list = "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nThunderbolt Bridge\n*USB 10/100/1000 LAN\niPhone USB\n";
        assert_eq!(mac_services(list), vec!["Wi-Fi", "Thunderbolt Bridge", "iPhone USB"]);
        assert_eq!(mac_proxy("Enabled: No\nServer: \nPort: 0\nAuthenticated Proxy Enabled: 0\n"), (false, String::new(), 0));
        assert_eq!(mac_proxy("Enabled: Yes\nServer: proxy.corp\nPort: 8080\nAuthenticated Proxy Enabled: 0\n"), (true, "proxy.corp".into(), 8080));
        assert!(mac_bypass("There aren't any bypass domains set on Wi-Fi.\n").is_empty());
        assert_eq!(mac_bypass("*.local\n169.254/16\n"), vec!["*.local", "169.254/16"]);
        // Saved settings survive the backup file and restore exactly.
        let corp = MacSaved::Proxy { service: "Wi-Fi".into(), kind: "webproxy".into(), enabled: true, server: "proxy.corp".into(), port: 8080 };
        let off = MacSaved::Proxy { service: "Wi-Fi".into(), kind: "socksfirewallproxy".into(), enabled: false, server: String::new(), port: 0 };
        let byp = MacSaved::Bypass { service: "Wi-Fi".into(), domains: vec![] };
        for s in [&corp, &off, &byp] { assert_eq!(MacSaved::from_line(&s.to_line()).as_ref(), Some(s)); }
        assert_eq!(corp.restore(), vec![vec!["-setwebproxy", "Wi-Fi", "proxy.corp", "8080"]]);
        assert_eq!(off.restore(), vec![vec!["-setsocksfirewallproxystate", "Wi-Fi", "off"]]);
        assert_eq!(byp.restore(), vec![vec!["-setproxybypassdomains", "Wi-Fi", "Empty"]]);
        let set = mac_set_commands("Wi-Fi", "127.0.0.1", 1080);
        assert_eq!(set[0], vec!["-setwebproxy", "Wi-Fi", "127.0.0.1", "1080"]);
        assert_eq!(set[2][0], "-setsocksfirewallproxy");
        assert!(set[3].contains(&"*.local".to_string()));
    }
}

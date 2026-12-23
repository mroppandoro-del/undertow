//! Switches the computer's *automatic* proxy setting to Undertow and back.
//!
//! The setting points at a tiny script (PAC) served by Undertow itself, which says "use
//! Undertow, and if it doesn't answer, go direct". So if Undertow is killed or the PC loses
//! power, browsers simply go direct: the internet keeps working. An existing proxy (a work or
//! school one) is never replaced; switching on is refused instead.

use std::process::Command;

pub const PAC_PATH: &str = "/undertow.pac";
#[cfg(windows)]
const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

/// The proxy script. Several ports share the load because browsers cap connections per proxy.
pub fn pac(ports: &[u16]) -> String {
    let list = ports.iter().map(|p| format!("\"127.0.0.1:{p}\"")).collect::<Vec<_>>().join(",");
    format!(r#"function FindProxyForURL(url, host) {{
  host = host.toLowerCase();
  if (isPlainHostName(host) || host == "localhost" || shExpMatch(host, "*.local") || shExpMatch(host, "*.lan")
      || /^(127|10|169\.254|192\.168|172\.(1[6-9]|2[0-9]|3[01]))\.[0-9.]+$/.test(host) || host.indexOf(":") >= 0) return "DIRECT";
  var p = [{list}], h = 0;
  for (var i = 0; i < host.length; i++) h = (h * 31 + host.charCodeAt(i)) % 65521;
  return "PROXY " + p[h % p.length] + "; DIRECT";
}}
"#)
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    if !o.status.success() { return Err(format!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim())); }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// What to do on a desktop whose proxy setting we can't switch. The part after `?` changes every
/// run, so it's left out: the address given here keeps working next time.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn by_hand(url: &str) -> String {
    let url = url.split('?').next().unwrap_or(url);
    format!("this desktop has no proxy setting Undertow can switch (it knows GNOME's). To use it in Firefox: Settings, Network Settings, Automatic proxy configuration URL, and paste {url}")
}

fn ours(url: &str) -> bool { url.contains("127.0.0.1") && url.contains(PAC_PATH) }

const BUSY: &str = "this computer already uses a proxy (often set by work, school or a VPN), so Undertow left it alone";

#[cfg(windows)]
mod os {
    use super::*;
    use crate::sysproxy::reg_value;

    fn get(name: &str) -> Option<String> { run("reg", &["query", KEY, "/v", name]).ok().and_then(|o| reg_value(&o, name)).filter(|v| !v.is_empty()) }

    /// Tell running programs the setting changed, so they pick it up without a restart.
    fn announce() {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" { fn LoadLibraryA(name: *const u8) -> *mut c_void; fn GetProcAddress(lib: *mut c_void, name: *const u8) -> *mut c_void; }
        type SetOption = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32;
        // SAFETY: both names are NUL-terminated; the function is only called if found, with its
        // documented signature; SETTINGS_CHANGED (39) and REFRESH (37) take no handle or buffer.
        unsafe {
            let lib = LoadLibraryA(c"wininet.dll".as_ptr().cast());
            if lib.is_null() { return; }
            let f = GetProcAddress(lib, c"InternetSetOptionW".as_ptr().cast());
            if f.is_null() { return; }
            let set: SetOption = std::mem::transmute(f);
            set(std::ptr::null_mut(), 39, std::ptr::null_mut(), 0);
            set(std::ptr::null_mut(), 37, std::ptr::null_mut(), 0);
        }
    }

    pub fn current() -> Option<String> { get("AutoConfigURL") }
    pub fn on(url: &str) -> Result<(), String> {
        if get("ProxyEnable").is_some_and(|v| v != "0x0") || current().is_some_and(|u| !ours(&u)) { return Err(BUSY.into()); }
        run("reg", &["add", KEY, "/v", "AutoConfigURL", "/t", "REG_SZ", "/d", url, "/f"])?;
        announce();
        Ok(())
    }
    pub fn clear() -> Result<(), String> { run("reg", &["delete", KEY, "/v", "AutoConfigURL", "/f"])?; announce(); Ok(()) }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use crate::sysproxy::{mac_proxy, mac_services};

    fn services() -> Vec<String> { run("networksetup", &["-listallnetworkservices"]).map(|o| mac_services(&o)).unwrap_or_default() }
    fn auto(service: &str) -> Option<String> { run("networksetup", &["-getautoproxyurl", service]).ok().and_then(|o| mac_auto(&o)) }

    pub fn current() -> Option<String> { services().iter().find_map(|s| auto(s)) }
    pub fn on(url: &str) -> Result<(), String> {
        let all = services();
        for s in &all {
            let manual = ["-getwebproxy", "-getsecurewebproxy", "-getsocksfirewallproxy"].iter().any(|k| run("networksetup", &[k, s]).is_ok_and(|o| mac_proxy(&o).0));
            if manual || auto(s).is_some_and(|u| !ours(&u)) { return Err(BUSY.into()); }
        }
        for s in &all { run("networksetup", &["-setautoproxyurl", s, url])?; }
        Ok(())
    }
    pub fn clear() -> Result<(), String> {
        for s in services() { if auto(&s).is_some_and(|u| ours(&u)) { run("networksetup", &["-setautoproxystate", &s, "off"])?; } }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use super::*;
    const S: &str = "org.gnome.system.proxy";
    fn get(k: &str) -> Option<String> { run("gsettings", &["get", S, k]).ok().map(|o| o.trim().trim_matches('\'').to_string()) }

    pub fn current() -> Option<String> { if get("mode")? == "auto" { get("autoconfig-url") } else { None } }
    pub fn on(url: &str) -> Result<(), String> {
        let mode = get("mode").ok_or_else(|| by_hand(url))?;
        if mode == "manual" || current().is_some_and(|u| !ours(&u)) { return Err(BUSY.into()); }
        run("gsettings", &["set", S, "autoconfig-url", url])?;
        run("gsettings", &["set", S, "mode", "auto"]).map(|_| ())
    }
    pub fn clear() -> Result<(), String> { run("gsettings", &["set", S, "mode", "none"]).map(|_| ()) }
}

/// The active script address in `networksetup -getautoproxyurl` output.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
pub fn mac_auto(out: &str) -> Option<String> {
    let get = |k: &str| out.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim().to_string());
    if !get("Enabled:")?.eq_ignore_ascii_case("yes") { return None; }
    get("URL:").filter(|u| !u.is_empty() && u != "(null)")
}

pub fn on(url: &str) -> Result<(), String> { os::on(url) }

/// Switch off, but only if the setting is Undertow's (and, with `only`, exactly that one, so a
/// newer Undertow's setting is never undone by an old one's clean-up).
pub fn off(only: Option<&str>) -> Result<(), String> {
    match os::current() {
        Some(u) if ours(&u) && only.map_or(true, |o| o == u) => os::clear(),
        _ => Ok(()),
    }
}

pub fn is_on(url: &str) -> bool { os::current().as_deref() == Some(url) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn by_hand_gives_an_address_that_lasts() {
        let m = by_hand("http://127.0.0.1:10800/undertow.pac?abcd1234");
        assert!(m.ends_with("paste http://127.0.0.1:10800/undertow.pac"), "{m}");
    }
    #[test]
    fn script_falls_back_to_direct_and_settings_parse() {
        let p = pac(&[1080, 1081]);
        assert!(p.contains("; DIRECT") && p.contains("\"127.0.0.1:1080\",\"127.0.0.1:1081\"") && !p.contains("{{"));
        assert_eq!(mac_auto("URL: http://127.0.0.1:1/undertow.pac\nEnabled: Yes\n").as_deref(), Some("http://127.0.0.1:1/undertow.pac"));
        assert_eq!(mac_auto("URL: (null)\nEnabled: No\n"), None);
        assert!(ours("http://127.0.0.1:9/undertow.pac?1") && !ours("http://proxy.work/proxy.pac"));
    }
}

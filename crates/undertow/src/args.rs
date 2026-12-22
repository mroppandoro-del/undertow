//! Tiny hand-written argument parser: positionals plus `--flag value` / `--switch`.
use std::collections::HashMap;

pub struct Args { pub pos: Vec<String>, flags: HashMap<String, String> }

impl Args {
    pub fn parse(raw: &[String]) -> Args {
        let mut pos = Vec::new();
        let mut flags = HashMap::new();
        let mut i = 0;
        while i < raw.len() {
            let short = raw[i].len() == 2 && raw[i].starts_with('-') && raw[i].as_bytes()[1].is_ascii_alphabetic();
            if let Some(k) = raw[i].strip_prefix("--").or(if short { raw[i].strip_prefix('-') } else { None }) {
                if let Some((k, v)) = k.split_once('=') { flags.insert(k.to_string(), v.to_string()); }
                else if i + 1 < raw.len() && !raw[i + 1].starts_with("--") { flags.insert(k.to_string(), raw[i + 1].clone()); i += 1; }
                else { flags.insert(k.to_string(), String::new()); }
            } else { pos.push(raw[i].clone()); }
            i += 1;
        }
        Args { pos, flags }
    }
    pub fn has(&self, k: &str) -> bool { self.flags.contains_key(k) }
    pub fn get(&self, k: &str) -> Option<&str> { self.flags.get(k).map(|s| s.as_str()) }
    fn num(&self, k: &str, suffixes: &[&str]) -> Result<Option<f64>, String> {
        let Some(v) = self.get(k) else { return Ok(None) };
        let mut t = v.trim().to_ascii_lowercase();
        for s in suffixes { if let Some(x) = t.strip_suffix(s) { t = x.to_string(); break; } }
        t.trim().parse::<f64>().map(Some).map_err(|_| format!("--{k}: cannot read '{v}' as a number"))
    }
    /// Milliseconds ("25ms" or "25").
    pub fn ms(&self, k: &str, d: f64) -> Result<f64, String> { Ok(self.num(k, &["ms"])?.unwrap_or(d)) }
    /// Mbit/s ("20mbit" or "20").
    pub fn mbit(&self, k: &str, d: f64) -> Result<f64, String> { Ok(self.num(k, &["mbit/s", "mbit", "mbps", "m"])?.unwrap_or(d)) }
    /// Percent ("5%" or "5").
    pub fn pct(&self, k: &str, d: f64) -> Result<f64, String> { Ok(self.num(k, &["%"])?.unwrap_or(d)) }
    pub fn float(&self, k: &str, d: f64) -> Result<f64, String> { Ok(self.num(k, &[])?.unwrap_or(d)) }
    pub fn addr(&self, k: &str) -> Result<std::net::SocketAddr, String> {
        let v = self.get(k).ok_or(format!("missing --{k} ADDR (for example 127.0.0.1:9000)"))?;
        use std::net::ToSocketAddrs;
        v.to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or(format!("--{k}: cannot resolve '{v}'"))
    }
}

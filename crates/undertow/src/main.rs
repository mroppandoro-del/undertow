//! `undertow`: the Undertow command-line tool.
mod app;
mod args;
mod autoproxy;
mod bench;
mod compare;
mod dash;
mod demo;
mod filexfer;
mod get;
mod probe;
mod relay_cmd;
mod selftest;
mod sysproxy;
mod update;
mod wifi;

const USAGE: &str = "undertow: send data as equations instead of numbered packets

usage:
  undertow                                       just run it: switches on, opens its page (same as a double-click)
  undertow start [--no-open]  |  undertow stop
  undertow test                                  open 40 sites with and without Undertow: does it help on this line?
  undertow demo   [--port 8080]                  live side-by-side dashboard (simulated link)
  undertow bench  [--quick] [--multipath] [--out FILE.csv]   A/B sweep in the simulator
  undertow send   FILE --to ADDR[,ADDR] [--via LOCAL_IP[,LOCAL_IP]] [--mode fountain|arq]
                                                 several --to/--via = use several routes at once
                                                 --twin DIR: send only what the receiver's twin can't rebuild
  undertow recv   --listen ADDR --out FILE [--mode fountain|arq] [--twin DIR]
  undertow relay  --listen ADDR --to ADDR [--loss PCT] [--burst N] [--delay MS] [--jitter MS] [--rate MBIT] [--one-way]
  undertow tunnel server --listen ADDR --key KEY       far end: carries tunnelled connections out
  undertow tunnel client --listen 127.0.0.1:1080 --server ADDR[,ADDR] [--via LOCAL_IP[,..]] --key KEY
                                                 near end: a SOCKS5 proxy any app can use
  undertow probe  server --listen ADDR | client --to ADDR [--secs 10] [--pps 100]
                                                 measure a real path and say if coding would help
  undertow get    URL [-o FILE] [--conns 8] [--via IP1,IP2] [--compare]
                                                 no server needed: many connections + routes at once, slow pieces raced
  undertow update make OLD.zip NEW.zip --url URL --dir DIR     make a patch and list it for everyone
  undertow update apply OLD.zip PATCH NEW.zip                  rebuild by hand
  undertow proxy  [--listen 127.0.0.1:1080]     no server needed: SOCKS5 + HTTP proxy that pre-warms and races connections
  undertow on     [--listen 127.0.0.1:1080] [--dry-run]   point this user's Windows proxy setting at Undertow
  undertow off    [--dry-run]                    put the proxy setting back exactly as it was
  undertow wifi   [--secs 20] [--router IP | --peer ADDR]   is the Wi-Fi itself dropping packets?
  undertow wifi echo [--listen 0.0.0.0:9302]     helper for --peer, on a device wired to the router
  undertow selftest
";

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let a = args::Args::parse(&raw);
    let res = match a.pos.first().map(|s| s.as_str()) {
        Some("demo") => a.float("port", 8080.0).and_then(|p| dash::serve(p as u16)),
        Some("bench") => bench::run_bench(&a),
        Some("send") => filexfer::send(&a),
        Some("recv") => filexfer::recv(&a),
        Some("relay") => relay_cmd::run(&a),
        Some("selftest") => { if selftest::run_all() { Ok(()) } else { std::process::exit(1) } }
        Some("tunnel") => tunnel(&a),
        Some("probe") => probe::run(&a),
        Some("test") => compare::run(&a),
        Some("wifi") => wifi::run(&a),
        Some("proxy") => {
            let listen: std::net::SocketAddr = a.get("listen").unwrap_or("127.0.0.1:1080").parse().map_err(|e| format!("--listen: {e}")).unwrap_or_else(|e: String| { eprintln!("undertow: {e}"); std::process::exit(2) });
            if let Some(ip) = wifi::default_gateway() { ut_tunnel::dns::use_router(ip); }
            println!("Undertow proxy on {listen} (SOCKS5 and HTTP, no server). Point apps at it, or run `undertow on`.");
            ut_tunnel::run_local(listen).map_err(|e| format!("{listen}: {e}"))
        }
        Some("get") => get::run(&a),
        Some("update") => update::run(&a),
        Some("on") => sysproxy::on(&a),
        Some("off") => sysproxy::off(&a),
        None if raw.is_empty() => app::start(true),
        Some("start") => app::start(!a.has("no-open")),
        Some("stop") => app::stop(),
        Some("guard") => app::guard(a.pos.get(1).map_or("", |s| s.as_str())),
        None if a.has("help") => { print!("{USAGE}"); Ok(()) }
        _ => Err(format!("unknown command\n\n{USAGE}")),
    };
    if let Err(e) = res { eprintln!("undertow: {e}"); if raw.is_empty() { eprintln!("Press Enter to close."); let _ = std::io::stdin().read_line(&mut String::new()); } std::process::exit(2); }
}

fn tunnel(a: &args::Args) -> Result<(), String> {
    let usage = "usage: undertow tunnel server --listen ADDR --key KEY | undertow tunnel client --listen 127.0.0.1:1080 --server ADDR --key KEY";
    let key = a.get("key").filter(|k| !k.is_empty()).ok_or(usage)?.as_bytes().to_vec();
    if key.len() < 8 { return Err("--key must be at least 8 characters".into()); }
    let listen = a.addr("listen")?;
    match a.pos.get(1).map(|s| s.as_str()) {
        Some("server") => {
            println!("tunnel server on {listen} (UDP). Traffic is encrypted; only holders of the key can use it.");
            ut_tunnel::run_server(listen, &key).map_err(|e| format!("{listen}: {e}"))
        }
        Some("client") => {
            use std::net::ToSocketAddrs;
            let servers_raw = a.get("server").ok_or(usage)?;
            let servers: Vec<std::net::SocketAddr> = servers_raw.split(',').map(|t| t.trim().to_socket_addrs().ok().and_then(|mut x| x.next()).ok_or(format!("--server: cannot resolve '{t}'"))).collect::<Result<_, _>>()?;
            let vias: Vec<std::net::IpAddr> = match a.get("via") { Some(v) => v.split(',').map(|x| x.trim().parse().map_err(|_| format!("--via: '{x}' is not an IP address"))).collect::<Result<_, _>>()?, None => vec![] };
            let n = servers.len().max(vias.len()).max(1);
            let paths: Vec<_> = (0..n).map(|i| (vias.get(i).copied(), servers[i.min(servers.len() - 1)])).collect();
            if !listen.ip().is_loopback() { eprintln!("warning: SOCKS5 proxy on {listen} is reachable from other machines"); }
            println!("SOCKS5 + HTTP proxy on {listen} -> encrypted undertow tunnel over {} path(s):", paths.len());
            for (i, (via, srv)) in paths.iter().enumerate() { println!("  path {i}: {} -> {srv}", via.map(|v| v.to_string()).unwrap_or_else(|| "default adapter".into())); }
            ut_tunnel::run_client_multi(listen, &paths, &key).map_err(|e| format!("{listen}: {e}"))
        }
        _ => Err(usage.into()),
    }
}

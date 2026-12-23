# Undertow

**Download it, run it, and pages stop hanging.** No setup, no account, no admin rights.

![A result of the built-in test on a busy home line: pages answered 39% sooner, 2 stuck pages became 0](docs/test-result.png)

*Its built-in test on a real home line with big downloads running. Press **Test my internet** and
see what it does on yours: if it doesn't help, it says so.*

## Get it

| | Download | Then |
|---|---|---|
| Windows | [**Undertow.exe**](https://github.com/mroppandoro-del/undertow/releases/latest/download/Undertow.exe) | double-click it |
| Mac | [**Undertow-Mac.tar.gz**](https://github.com/mroppandoro-del/undertow/releases/latest/download/Undertow-Mac.tar.gz) | open it, then double-click `Undertow` |
| Linux | [**Undertow-Linux.tar.gz**](https://github.com/mroppandoro-del/undertow/releases/latest/download/Undertow-Linux.tar.gz) | unpack it, run `./Undertow` |

Or in a terminal:

```
curl -L https://github.com/mroppandoro-del/undertow/releases/latest/download/Undertow-Mac.tar.gz | tar xz && ./Undertow      # Mac
curl -L https://github.com/mroppandoro-del/undertow/releases/latest/download/Undertow-Linux.tar.gz | tar xz && ./Undertow    # Linux
```

It switches itself on and opens a small page with live numbers and an off switch. Close the
window and everything is back the way it was.

**The first time, your computer will warn you**, because Undertow isn't signed with a paid
certificate. Windows: *More info*, then *Run anyway*. Mac: *System Settings, Privacy & Security,
Open Anyway*. You can also read the code and build it yourself (below), or check your download
against [SHA256SUMS.txt](https://github.com/mroppandoro-del/undertow/releases/latest/download/SHA256SUMS.txt).

**Worth trying if** pages sometimes hang for a second or more, your Wi-Fi or mobile connection
drops packets, or everything crawls while something big downloads. **Probably not worth it if**
your line is already fast and quiet: the gain there is small.

**Is it safe?** It runs on your computer and has no account and no tracking. Secure pages stay
encrypted between your browser and the site, so Undertow can't read them. It does see which sites
you connect to, as any proxy must, and it doesn't send that anywhere. For update patches it
downloads a list from this repository.

**Did it help? Did it not?** Either answer is useful:
[share your test result](https://github.com/mroppandoro-del/undertow/issues/new?template=test-result.yml).

## What it does for you

Opening secure pages, each one directly and through Undertow at the same moment:

| | | average | slowest 5% | took over 1 s |
|---|---|---|---|---|
| **Bad line** (13% of packets lost; lab simulation) | without | 732 ms | 3,138 ms | 74 of 240 |
| | **with Undertow** | **358 ms** | **967 ms** | **9 of 240** |
| **So-so line** (5% lost; lab simulation) | without | 315 ms | 1,143 ms | 23 of 240 |
| | **with Undertow** | **215 ms** | **449 ms** | **1 of 240** |
| **Busy line** (real home line, big download running, 40 real sites) | without | 430 ms | 1,231 ms | 11 of 140 |
| | **with Undertow** | **320 ms** | **857 ms** | **2 of 140** |
| **Quiet line** (real home line, 40 real sites) | without | 247 ms | 571 ms | 1 of 100 |
| | **with Undertow** | **206 ms** | **533 ms** | **0 of 100** |

(`python bench/lab_pages.py` and `python bench/live_pages.py` repeat these. The lab is a real
encrypted web server behind a simulated line; 13% is the loss once measured on a full home line.)

- **Handshake racing.** Opening a secure site takes several round trips, and one lost packet in
  any of them can cost a second or more. Your browser's first message to a site is sent in the
  open and commits it to nothing, so Undertow can send it over up to four connections and keep
  whichever answer arrives *whole* first. The site needs no change, and the encryption stays
  between your browser and the site: Undertow never sees inside it. A first message that carries
  a real request (0-RTT) is never sent twice. Extra lanes are used only when an answer is late
  or the line is having trouble, so healthy lines don't bother sites with extra connections.
- **No waiting on lost look-ups.** If finding a site's address stalls, your router is asked again
  directly after a tenth of a second instead of a full one.
- **Lag shield.** Big downloads are held just under the point where they make everything else lag
  (it costs them about 6% of their speed).
- **Never downloads what you already have.** Got last month's version of a program in your
  Downloads folder? The new one is mostly the same data, shifted around. Undertow fetches a tiny
  patch and rebuilds the new version on your PC. Measured on a real ~65-90 Mbit/s line:

  | update | full size | actually downloaded | normal download | with Undertow |
  |---|---|---|---|---|
  | VSCodium 1.143.17183 to 1.143.17232 | 231.4 MB | **0.81 MB** | 22.5 s | **5.9 s** |
  | VS Code 1.95.1 to 1.95.2 | 144.7 MB | **0.69 MB** | 18.7 s | **3.9 s** |
  | VS Code 1.95.1 to 1.96.0 (big release) | 147.2 MB | **14.4 MB** | 18.8 s | **4.9 s** |
  | Node 22.10 to 22.11 | 34.2 MB | **2.07 MB** | 3.8 s | **1.9 s** |

  Every file inside is identical to the official one, checked by SHA-256 and against the table of
  contents on the program's own site. The archive around them is packed again, so a checksum
  published for the whole .zip won't match. Works for .zip and formats built on it, for the
  programs in [`updates/watch.json`](updates/watch.json): a GitHub job makes new patches every
  day. (VSCodium's patch came
  from there; for the other rows the patches came from the same PC.) How much it saves depends on
  the program: Node 26.15.0 to 26.15.1 took 5.6 MB instead of 41.4 but was no quicker on this
  line, and Godot 4.7 to 4.8 changed so much that no patch is worth making.
- **Opens connections before you ask**, once it has learned which ones usually come next.
- **Faster big downloads.** Paste a link on its page: 8 connections at once, resuming if one breaks.
- **"Test my internet."** Opens 40 well-known sites twice, with and without Undertow at the same
  moment, and says plainly which was better, if either. It's built to be fair: random order,
  guessing ahead switched off, and a win is only called when luck is an unlikely explanation.
  (`undertow test --plain` tests the test: everything clever off, so it should find no win.)
- **"Is it my Wi-Fi?"** A 10 second check with a plain answer.

What it doesn't do: raise your line's top speed, or help once a page is already open and
loading. Browsers use HTTP/2 instead of HTTP/3 through it. Most games ignore the system's proxy
setting, so they don't pass through it, though they benefit when the lag shield holds a download back.

**If it crashes**, your internet keeps working: the setting tells apps to go direct when
Undertow doesn't answer, and a helper process puts it back. If you already use a work, school or
VPN proxy, Undertow leaves it alone and says so.

---

# Under the hood, and the advanced tools

Send data as **equations instead of numbered packets**.

Normal sending numbers each packet. When one is lost, the receiver asks for that exact packet again,
everything behind it waits a round trip, and TCP slows down as if the network were congested.
Undertow sends the data plus random mixtures of recent packets (random linear network coding
over GF(256)). The receiver doesn't care *which* packets arrive, only *how many*: once it has
enough, it solves for the original data. Nothing is ever resent by number, and random loss never
makes the sender slow down. Real congestion (growing queues) still does.

It is an ordinary program: no admin rights, no drivers. It's all in this repository except one small
open-source library that reads and writes zip compression (`miniz_oxide`). The only setting it touches is your proxy setting, put back when it closes.

## Every scenario, what Undertow does, and what was measured

| scenario | what Undertow does | measured | needs a far-end server? |
|---|---|---|---|
| big download, lossy link or per-connection-capped server | `undertow get`: many connections and several routes at once, split on demand, slow pieces raced | 6.7x faster (local test: 8 Mbit/s cap per connection, 8 connections, 2 routes). Real internet, one 10 MB file: 1.2x (8.4 -> 10.3 Mbit/s), too small a test to say much; file identical to a plain download | **no** |
| any download/upload on a lossy link | tunnel: equations instead of resends | 7x at 2% loss, 14x at 5% vs TCP-style (simulator) | yes |
| Wi-Fi + phone at once | multipath tunnel, survives one route dying | 22.6 vs 17.7 Mbit/s, ~0.5 s pause on failover | yes |
| resending/syncing files you've sent before | twin brain | 151x (edited code), 2239x (same again) | yes (the other end) |
| browsers and most apps, no per-app setup | `undertow on`: Windows proxy setting -> Undertow, `off` restores it exactly | tried live: HTTPS and HTTP pages loaded through it; setting restored byte-for-byte | **no** |
| opening connections / web pages | optimistic connect, pre-warming, address racing | first byte 67 ms instead of 138 ms (60 ms round trip) | pre-warming and racing: **no** |
| online games, voice | game mode: copies of earlier packets in every packet, all routes | lost round trips 8.3% -> 0.4% (one route), 0 (two routes) | yes |
| cloud gaming, video calls, live video | video mode: coded repair sized to measured loss | lost round trips 9.7% -> 0 of 6000, for 1.29x bytes | yes |
| video freezes (simulated player) | the above | cloud gaming at 5% loss: 8 freezes -> 0 in 20 s | yes |
| "is it my Wi-Fi?" | `undertow wifi`: one device, plain-language verdict | | **no** |

Honest limits: nothing here makes a clean, uncapped link faster than its raw speed, and data
that is new and random (video, encrypted files) can't be shrunk. The 10x cases are lossy links,
capped connections, repeated data and laggy round trips, which is where most real slowness is.

## Getting apps in

One port speaks **SOCKS5 and HTTP proxy** (CONNECT for HTTPS and everything else, plain
`GET http://...` too). The Windows proxy setting is an HTTP proxy, so `undertow on` puts every
browser and most apps through Undertow with no per-app setup. It refuses to switch on unless an
Undertow proxy is actually running (so the internet never breaks), saves your old setting first,
and `undertow off` puts it back exactly. `--dry-run` shows what it would change.

No server? `undertow proxy` runs the same front door with direct connections: it pre-opens the
connections you usually make next (the habit predictor) and races a site's first two addresses.
`undertow get URL` downloads one file over many connections and routes with no server at all,
using the `curl.exe` that comes with Windows for transport (so HTTPS just works).

## What it can and cannot do

- **Cannot** make a radio carry more than its channel allows. On a clean link (like a strong Wi-Fi
  signal right next to the router) it gives about nothing.
- **Can** recover the throughput and latency that normal sending throws away on a lossy path. In
  the simulator on a 20 Mbit/s link it is about 7x faster than TCP-style sending at 2% loss and
  about 14x at 5%. Against a resend sender that *also* ignores random loss, bulk speed is about
  equal; the coding mostly helps live streams and tail latency, and costs a few percent of extra
  data. Run `undertow bench` to see every row, including the ones where it loses.

## Inventions on top of plain network coding

- **Spare-capacity coding for live streams.** A 60 fps stream uses a sliver of the link. When
  loss has been seen recently, the sender fills idle slots with equations, priced against the
  link's spare capacity (stream plus repairs stay under a quarter of the measured rate). A lost
  frame is rebuilt from the next packet, with no round trip: at 10% loss, late frames drop from
  7.5% to 0.5% and the slowest 1% arrive in 88 ms instead of 222 ms (40 ms one-way link). The
  price is 2-4x the stream's own (small) bandwidth; it switches itself off on clean links.
- **Multipath.** One coded stream spread over several routes at once (Wi-Fi + phone tether +
  Ethernet...). Resend-style protocols choke on multipath because packets from different
  routes arrive out of order and look lost; equations don't care which route a packet took.
  The scheduler learns each route's speed and real round trip from per-path receiver reports,
  drops a dead route within ~4 of its round trips, and immediately re-covers the packets that
  were stranded on it. Simulated Wi-Fi (20 Mbit/s, 3% loss) + phone (10 Mbit/s): 22.6 Mbit/s
  together vs 17.7 Wi-Fi alone; resend over the same pair manages 8.8. Kill Wi-Fi mid-transfer
  and the file still arrives, with a ~0.5 s pause.
  The `demo` page has a "Two routes at once" panel with an **Unplug Wi-Fi** button to watch
  this live.

- **Twin brain (`--twin`).** Both ends keep an identical memory of everything already
  exchanged plus a predictor that keeps learning from your traffic. Only what the receiver's
  twin cannot rebuild crosses the link. Measured with `python bench/twin_compare.py` (ratio =
  original size / bytes sent):

  | data | zip | xz | twin |
  |---|---|---|---|
  | code, first time | 4.0x | 4.3x | 4.4x |
  | same code sent again | 4.0x | 4.3x | 2239x |
  | edited files (1% of lines) | 4.1x | 4.6x | 151x |
  | big text document | 4.7x | 6.4x | 5.6x |
  | program (.exe) | 4.2x | 6.0x | 4.8x |
  | already compressed / random / encrypted | 1.0x | 1.0x | 1.0x |

  Over a 20 Mbit/s link with 2% loss, a 4 MB edited code bundle took 23 KB and arrived at an
  effective 342 Mbit/s. It cannot shrink data that is new and random (video, encrypted traffic,
  archives); that is a law of information, not a missing feature. Twin memory is saved in the
  `--twin DIR` folder on each side; the sender saves only after delivery is confirmed.
- **Optimistic connect + learned pre-warming (tunnel).** A new connection is reported as open
  immediately instead of after a round trip to the far end (first byte after 67 ms instead of
  138 ms on a 60 ms round-trip link). The client also learns which connection usually follows
  which and asks the server to open those in advance, saving the far side's connect time on the
  real internet (not measurable on one PC, where that time is ~0).
- **Game mode (UDP through the tunnel).** Games, voice and video calls speak UDP, where a lost
  packet is a glitch or a lag spike and a resend arrives too late to matter. The tunnel accepts
  SOCKS5 UDP ASSOCIATE; every game packet carries backup copies of the packets sent 1, 3 and 6
  before it, so a lost one is rebuilt from the next ones with no round trip and no waiting. With
  several routes, every packet goes over all of them and the first copy wins. Measured end to
  end (`cargo test -p ut-tunnel game -- --nocapture`), 1500 small updates over a route losing
  5% each way in bursts: **8.3% of round trips lost plain, 0.4% through the tunnel (20x fewer),
  0 of 1500 over two such routes.** Game packets are small, so the copies cost little.
- **Video mode (big UDP streams: cloud gaming, video calls).** Copies would cost 4x on a
  10-75 Mbit/s stream, and full-size packets have no room for them anyway. So a flow that's
  sending fast, or sending full-size packets, switches itself to coded repair: each packet goes
  once, plus repair packets that are random mixes of the last 32-128 packets and can rebuild
  any of them. The receiver reports the loss it sees every 100 ms and the repair rate follows
  it (about 6% extra on a clean link, ~20% at 5% loss). Nothing waits: whatever arrives or gets
  rebuilt is delivered at once. Measured end to end through the tunnel, ~10 Mbit/s of
  1200-byte packets each way over a route losing 5% in bursts: **9.7% of round trips lost
  plain, 0 of 6000 lost through the tunnel, for 1.29x the bytes (encryption included).** Small
  game traffic on the same tunnel keeps the instant copies.
- **Fewer video freezes.** `cargo run --release -p ut-net --example video` plays 20 s of
  4 Mbit/s video through a player with a buffer over a 20 Mbit/s link and counts freezes:

  | link | buffer | TCP-style (Reno) | smart resend | fountain |
  |---|---|---|---|---|
  | 1% loss | 2 s (Netflix-like) | 7 freezes, 11.9 s | 0 | 0 |
  | 5% bursty, far server | 2 s | 10 freezes, 45.6 s | 0 | 0 |
  | 5% bursty | 0.3 s (live / calls) | 76 freezes, 29.2 s | 0 | 0 |
  | 2% loss | 150 ms (cloud gaming) | 144 freezes, 45.4 s | 3 | 0 |
  | 5% bursty | 150 ms | 129 freezes, 47.4 s | 8 | 0 |
  | 10% bursty | 150 ms | 92 freezes, 51.9 s | 4 | 1 |

  Honest reading: loss-based TCP can't hold 4 Mbit/s on a lossy link at all, so anything with
  a delay-based controller (our "smart resend" or Fountain) fixes big-buffer streaming. The
  part only Fountain fixes is tight-deadline video (cloud gaming, calls), where even one resend
  round trip is too late.

## Commands

```
undertow demo   [--port 8080]                  live side-by-side dashboard (simulated link)
undertow bench  [--quick] [--multipath] [--out FILE.csv]   A/B sweep in the simulator
undertow probe  server --listen ADDR | client --to ADDR    is this path lossy enough to help?
undertow send   FILE --to ADDR[,ADDR] [--via LOCAL_IP[,LOCAL_IP]] [--twin DIR] [--mode fountain|arq]
undertow recv   --listen ADDR --out FILE [--twin DIR]
undertow relay  --listen ADDR --to ADDR --loss 5 --burst 3 --delay 20    a bad link on purpose
undertow tunnel server --listen ADDR --key KEY
undertow tunnel client --listen 127.0.0.1:1080 --server ADDR --key KEY   SOCKS5 proxy for any app
undertow wifi   [--secs 20] [--router IP | --peer ADDR]   is the Wi-Fi itself dropping packets?
undertow wifi echo [--listen 0.0.0.0:9302]     helper for --peer, on a device wired to the router
undertow selftest
```

## Is it the Wi-Fi?

`undertow wifi` needs one device and changes nothing. It times a steady stream of small
packets to the router (home routers answer DNS lookups, which cross only the Wi-Fi hop), reads
the signal, band and channel Windows reports (`netsh wlan show interfaces`, read-only), and
says in plain words whether the Wi-Fi is dropping packets or spiking in delay, how many
hiccups a minute that means for a game or a stream, and what to try first (5 GHz, getting
closer, a cable). If it says the Wi-Fi is clean, the lag comes from further out: the internet
provider or the route to the game's servers. If the router doesn't answer DNS, run
`undertow wifi echo` on a device wired to the router and check with `--peer ADDR`.

Build: `cargo build --release --offline`, then run `target/release/undertow`.

### On a Mac (or Linux)

Same code, no changes needed:

1. Install Rust once: `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
2. In this folder: `cargo build --release`
3. Run `./target/release/undertow selftest`, then use it exactly as above.

What's different on a Mac:
- `undertow on` / `off` switch the proxy on every enabled network service (Wi-Fi, Ethernet,
  iPhone USB...) with `networksetup`, saving each one's old web, secure-web and SOCKS proxy
  and bypass list first, so `off` restores them exactly. macOS may ask for your password.
  `undertow on --dry-run --os macos` previews the commands from any computer.
- `undertow wifi` reads signal, band, channel and link speed from `system_profiler` (no admin).
  The first time, macOS may ask to let Terminal "find devices on your local network": allow it,
  since that is how the checker reaches the router.
- `undertow get` uses the `curl` that comes with macOS.
- Linux: running it switches the GNOME-style desktop proxy setting. On other desktops, paste
  `http://127.0.0.1:10800/undertow.pac` into your browser's automatic proxy configuration (in
  Firefox: Settings, Network Settings). No Wi-Fi details.

Status: the test suite runs on Windows, Linux and an Intel Mac for every change. The Mac download
also contains an Apple Silicon build, which is compiled but not tested automatically.

## Using the tunnel for real

1. On a machine on the far side of the bad link (a PC wired to your router, or a small rented
   server), run `undertow tunnel server --listen 0.0.0.0:9301 --key <long secret>` and allow UDP
   port 9301 in its firewall.
2. On your PC: `undertow tunnel client --listen 127.0.0.1:1080 --server <that machine>:9301 --key <same secret>`.
3. Run `undertow on` to send browsers and most apps through it (undo: `undertow off`), or point
   one app's SOCKS5 or HTTP proxy setting at `127.0.0.1:1080` (curl: `-x http://127.0.0.1:1080`).

Every packet is **encrypted and authenticated** with ChaCha20-Poly1305 (RFC 8439, implemented
from scratch and checked against the RFC's test vectors) under a per-session key derived from
your `--key`. Forged, altered and replayed packets are dropped (1024-packet replay window), so
only someone with the key can use the server or read the traffic. Use a long random key: it is a
shared password, so anyone who learns it can use your server. There is no forward secrecy (a
leaked key exposes recorded sessions).

Game mode: apps that support a SOCKS5 proxy **with UDP** use it automatically through the same
client. Browsers don't send UDP through SOCKS, and most games have no proxy setting, so they
need a helper that forces an app through a proxy; that part isn't built in.

Several routes at once: `--server A,B` (two server addresses) or `--via IP1,IP2` (the local IPs
of two network adapters, e.g. Wi-Fi and a phone tether) gives one tunnel that spreads traffic
over both and keeps going if one drops.

Run `undertow probe` across the link first: if it says the path is clean, the tunnel can't help.

## Layout

- `crates/ut-core`: GF(256) math, coefficient generator, sliding-window encoder/decoder, wire format
- `crates/ut-impair`: the deliberately bad link (loss, bursts, delay, jitter, bottleneck) and UDP relay
- `crates/ut-net`: sender/receiver state machines (fountain and resend), congestion control,
  deterministic simulator, UDP driver
- `crates/ut-tunnel`: SOCKS5 tunnel (TCP streams + game-mode UDP), ChaCha20-Poly1305, SHA-256/HMAC
- `crates/ut-twin`: the twin-brain codec (shared memory + adaptive range coder)
- `crates/ut-delta`: patches between versions of programs and archives
- `crates/undertow`: the command-line tool and the dashboard (`assets/dash.html`)
- `SPEC.md`: the full design contract

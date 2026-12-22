"""Real-line test: open real HTTPS sites while downloads keep the line busy, each site directly
and through Undertow at the same moment, so both see exactly the same line.
  python bench/live_pages.py [name=path-to-exe[,ENV=1...] ...]      default: undertow=
Env: SECS=40, LOAD=0 for a quiet line. Load is one ordinary download from each of several public
test-file servers, carried by the first Undertow listed (so it knows the line is busy)."""
import os, random, subprocess, sys, threading, time
EXE = os.path.join("target", "release", "undertow" + (".exe" if os.name == "nt" else ""))
LOADS = """https://nbg1-speed.hetzner.com/1GB.bin https://fsn1-speed.hetzner.com/1GB.bin https://hel1-speed.hetzner.com/1GB.bin
https://ash-speed.hetzner.com/1GB.bin https://geo.mirror.pkgbuild.com/iso/latest/archlinux-x86_64.iso
https://ftp.halifax.rwth-aachen.de/archlinux/iso/latest/archlinux-x86_64.iso https://mirror.init7.net/archlinux/iso/latest/archlinux-x86_64.iso""".split()
SITES = """www.wikipedia.org github.com www.python.org www.rust-lang.org www.debian.org www.mozilla.org www.w3.org curl.se
www.kernel.org www.bbc.com www.lemonde.fr www.nytimes.com stackoverflow.com www.reddit.com www.apple.com www.wikimedia.org
www.amazon.com www.ebay.com www.netflix.com www.spotify.com www.twitch.tv store.steampowered.com www.imdb.com www.cnn.com
www.nasa.gov www.mit.edu www.cam.ac.uk www.ietf.org nodejs.org www.php.net www.postgresql.org sqlite.org
www.docker.com www.cloudflare.com www.adobe.com www.dropbox.com www.paypal.com www.booking.com www.airbnb.com archive.org""".split()
FMT = "%{time_namelookup} %{time_connect} %{time_appconnect} %{time_starttransfer} %{http_code}"

def load(host, port, out):
    a = ["curl", "-s", "-o", os.devnull, "-w", FMT, "--max-time", "12", "-A", "Mozilla/5.0"] + (["--ssl-no-revoke"] if os.name == "nt" else []) + (["-x", f"http://127.0.0.1:{port}"] if port else []) + [f"https://{host}/"]
    try: n, c, s, f, code = subprocess.run(a, capture_output=True, text=True).stdout.split()
    except ValueError: return
    n, c, s, f = (float(x) * 1000 for x in (n, c, s, f))
    out.append((host, n, max(0, c - n), max(0, s - c), max(0, f - s), f if code != "000" else 12000.0))

if os.environ.get("LOADS"): LOADS = os.environ["LOADS"].split()
SECS = int(os.environ.get("SECS", "40"))
cfgs, procs = [("direct", 0)], []
for k, a in enumerate(sys.argv[1:] or ["undertow="]):
    name, rest = a.split("=", 1)
    exe, *env = rest.split(",")
    cfgs.append((name, 18300 + k))
    procs.append(subprocess.Popen([exe or EXE, "proxy", "--listen", f"127.0.0.1:{18300 + k}"], stdout=subprocess.DEVNULL, env={**os.environ, **dict(e.split("=") for e in env)}))
time.sleep(1)
if os.name == "nt": subprocess.run(["ipconfig", "/flushdns"], capture_output=True)
loads, res, ts = [], {n: [] for n, _ in cfgs}, []
try:
    if os.environ.get("LOAD") != "0":
        loads = [subprocess.Popen(["curl", "-sL", "-o", os.devnull, "-w", "%{size_download}", "--max-time", str(SECS + 6), "-x", "http://127.0.0.1:18300", u], stdout=subprocess.PIPE, text=True) for u in LOADS]
        time.sleep(5)
    end, sites = time.time() + SECS, []
    while time.time() < end:
        if not sites: sites = random.sample(SITES, len(SITES))
        h = sites.pop()
        for n, port in random.sample(cfgs, len(cfgs)):
            t = threading.Thread(target=load, args=(h, port, res[n])); t.start(); ts.append(t)
        time.sleep(0.3)
    for t in ts: t.join()
    mbit = sum(int(p.communicate()[0] or 0) for p in loads) * 8 / (SECS + 6) / 1e6
finally:
    for p in procs + loads: p.kill()
q = lambda v, p: sorted(v)[min(len(v) - 1, int(len(v) * p))]
print(f"downloads running alongside: {mbit:.0f} Mbit/s\n{'first byte of a page':<22}{'usual':>9}{'slowest 10%':>13}{'slowest 5%':>12}{'slowest 1%':>12}{'over 1 s':>13}{'average':>10}")
for n, v in res.items():
    f = [x[5] for x in v]
    print(f"{n:<22}{q(f,.5):>6.0f} ms{q(f,.9):>10.0f} ms{q(f,.95):>9.0f} ms{q(f,.99):>9.0f} ms{sum(x > 1000 for x in f):>5} of {len(f):<4}{sum(f) / len(f):>6.0f} ms")
for n, v in res.items():
    bad = sorted({x[0] for x in v if x[5] >= 12000})
    if bad: print(f"  failed, {n}: {', '.join(bad)}")
print("\nstep by step, direct   usual / slowest 5% / worst (ms)")
for i, s in enumerate(["find the address", "connect", "encryption set-up", "wait for first byte"], 1):
    c = [x[i] for x in res["direct"]]; print(f"  {s:<20}{q(c,.5):>6.0f} {q(c,.95):>6.0f} {max(c):>6.0f}")

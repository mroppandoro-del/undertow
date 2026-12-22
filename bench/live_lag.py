"""Real-line test: how long new connections take while big downloads run, with and without
Undertow. Uses the internet (roughly 60 MB per run at 80 Mbit/s).  python bench/live_lag.py [rounds]"""
import os, socket, subprocess, sys, threading, time
EXE = os.path.join("target", "release", "undertow" + (".exe" if os.name == "nt" else ""))
URL, NULL, LOAD = os.environ.get("LAG_URL", "https://nbg1-speed.hetzner.com/1GB.bin"), os.devnull, 7
CFG = [("no Undertow", None), ("early retry only", {"UNDERTOW_NO_SHIELD": "1"}), ("lag shield only", {"UNDERTOW_NO_HEDGE": "1"}), ("both", {})]
if os.environ.get("ONLY"): CFG = [c for c in CFG if c[0] in os.environ["ONLY"].split(",")]

def connect_ms(port, out):
    t = time.perf_counter()
    try:
        s = socket.create_connection(("127.0.0.1", port) if port else ("1.1.1.1", 443), timeout=5)
        if port:
            s.sendall(b"CONNECT 1.1.1.1:443 HTTP/1.1\r\n\r\n")
            if b" 200 " not in s.recv(200): raise OSError
        s.close(); out.append((time.perf_counter() - t) * 1000)
    except OSError: out.append(5000.0)

def run(port):
    ps = [subprocess.Popen(["curl", "-s", "-o", NULL, "-w", "%{size_download}", "--max-time", str(LOAD + 3)] + (["-x", f"http://127.0.0.1:{port}"] if port else []) + [URL], stdout=subprocess.PIPE, text=True) for _ in range(4)]
    time.sleep(3)
    out, ts, end = [], [], time.time() + LOAD - 0.5
    while time.time() < end:
        t = threading.Thread(target=connect_ms, args=(port, out)); t.start(); ts.append(t); time.sleep(0.08)
    got = sum(int(p.communicate()[0] or 0) for p in ps)
    for t in ts: t.join()
    return out, got * 8 / (LOAD + 3) / 1e6

res = {n: ([], []) for n, _ in CFG}
for r in range(int(sys.argv[1]) if len(sys.argv) > 1 else 1):
    for k, (name, env) in enumerate(CFG if r % 2 == 0 else CFG[::-1]):
        port, proc = 0, None
        if env is not None:
            port = 18080 + r * 10 + k
            proc = subprocess.Popen([EXE, "proxy", "--listen", f"127.0.0.1:{port}"], env={**os.environ, **env}, stdout=subprocess.DEVNULL)
            time.sleep(0.8)
        try: ms, speed = run(port)
        finally:
            if proc: proc.kill()
        res[name][0].extend(ms); res[name][1].append(speed); time.sleep(1)
print(f"{'':<18}{'usual':>9}{'slowest 5%':>12}{'worst':>9}{'over 500 ms':>13}{'download':>14}")
for n, (ms, sp) in res.items():
    ms.sort(); q = lambda p: ms[min(len(ms) - 1, int(len(ms) * p))]
    print(f"{n:<18}{q(.5):>6.0f} ms{q(.95):>9.0f} ms{ms[-1]:>6.0f} ms{sum(m > 500 for m in ms):>6} of {len(ms):<4}{sum(sp) / len(sp):>7.0f} Mbit/s{'   <- download failed, ignore this row' if min(sp) < 1 else ''}")

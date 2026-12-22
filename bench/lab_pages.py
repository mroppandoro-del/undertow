"""Lab test: a real TLS server on this computer behind a simulated lossy line, opened directly
and through Undertow at the same moment.  python bench/lab_pages.py

Connection prediction is off: opening the same sites over and over would flatter it.
The line is a model of TCP on a 40 ms round trip, not a real network: every packet is lost with
the given chance, and recovery takes what common systems take (lost first packet: 1 s, then
doubling; lost end of a message: 300 ms from the visitor, a probe after two round trips and then
240 ms from the server, doubling; lost in the middle: one round trip)."""
import os, queue, random, socket, ssl, subprocess, sys, tempfile, threading, time
EXE = os.path.join("target", "release", "undertow" + (".exe" if os.name == "nt" else ""))
RTT, N, SEG = 0.040, int(os.environ.get("N", "240")), 1400
rnd = random.Random(7)

d = tempfile.mkdtemp(); crt, key = d + "/c.pem", d + "/k.pem"
names = ",".join(f"DNS:some-rather-long-name-{i}.example.com" for i in range(60))  # a realistic ~3.5 KB answer
subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", crt, "-days", "2", "-subj", "/CN=lab", "-addext", f"subjectAltName={names}"], check=True, capture_output=True, env={**os.environ, "MSYS_NO_PATHCONV": "1"})
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(crt, key)

def serve(c):
    try:
        with ctx.wrap_socket(c, server_side=True) as s:
            s.recv(4096); s.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi")
    except OSError: pass
def listen(addr, fn):
    l = socket.create_server(addr, backlog=512)
    def loop():
        while True: threading.Thread(target=fn, args=(l.accept()[0],), daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()
    return l.getsockname()

def pump(a, b, p, visitor):
    # Reading and delivering are separate, so messages sent back to back travel side by side.
    q = queue.SimpleQueue()
    def deliver():
        try:
            while (item := q.get())[1]:
                time.sleep(max(0, item[0] - time.perf_counter())); b.sendall(item[1])
            b.shutdown(socket.SHUT_WR)
        except OSError: pass
    threading.Thread(target=deliver, daemon=True).start()
    ready = 0.0
    try:
        while data := a.recv(65536):
            now, segs = time.perf_counter(), [data[i:i + SEG] for i in range(0, len(data), SEG)]
            for i, s in enumerate(segs):
                late = 0.0
                if rnd.random() < p:
                    if i + 1 < len(segs) and rnd.random() >= p: late = RTT
                    elif visitor: late, w = 0.3, 0.6
                    else: late, w = 2 * RTT, 0.24
                    while late != RTT and rnd.random() < p: late += w; w *= 2
                ready = max(ready, now + RTT / 2 + late); q.put((ready, s))
    except OSError: pass
    q.put((0, b""))
def line(p, back):
    def on(c):
        wait, w = RTT, 1.0
        while rnd.random() < 1 - (1 - p) ** 2: wait += w; w *= 2  # request or its answer lost
        time.sleep(wait)
        s = socket.create_connection(back)
        for x in (c, s): x.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        threading.Thread(target=pump, args=(s, c, p, False), daemon=True).start(); pump(c, s, p, True)
    return on

back = listen(("127.0.0.1", 0), serve)
WAYS = {"direct": 0, "Undertow": 18400, "always 2 lanes": 18401}
uts = [subprocess.Popen([EXE, "proxy", "--listen", f"127.0.0.1:{port}"], stdout=subprocess.DEVNULL, env={**os.environ, "UNDERTOW_NO_PREDICT": "1", **e}) for port, e in ((18400, {}), (18401, {"UNDERTOW_BUSY": "1"}))]; time.sleep(0.8)
LOSS = [0.01, 0.05, 0.13]
res = {(p, w): [] for p in LOSS for w in WAYS}
def get(host, port, out):
    a = ["curl", "-sk", "-o", os.devnull, "-w", "%{time_starttransfer} %{http_code}", "--max-time", "15"] + (["-x", f"http://127.0.0.1:{port}"] if port else []) + [f"https://{host}/"]
    t, code = subprocess.run(a, capture_output=True, text=True).stdout.split(); out.append(float(t) * 1000 if code == "200" else 15000.0)
ts = []
try:
    for i, p in enumerate(LOSS): listen((f"127.0.0.{i + 2}", 443), line(p, back))
    for _ in range(N):
        for i, p in enumerate(LOSS):
            for w in random.sample(list(WAYS), 3):
                t = threading.Thread(target=get, args=(f"127.0.0.{i + 2}", WAYS[w], res[p, w])); t.start(); ts.append(t)
        time.sleep(0.13)
    for t in ts: t.join()
finally:
    for u in uts: u.kill()
q = lambda v, p: sorted(v)[min(len(v) - 1, int(len(v) * p))]
print(f"{'packets lost':<14}{'':<15}{'usual':>9}{'average':>10}{'slowest 10%':>13}{'slowest 5%':>12}{'slowest 1%':>12}{'over 1 s':>13}")
for (p, w), f in res.items():
    print(f"{p:<14.0%}{w:<15}{q(f,.5):>6.0f} ms{sum(f)/len(f):>7.0f} ms{q(f,.9):>10.0f} ms{q(f,.95):>9.0f} ms{q(f,.99):>9.0f} ms{sum(x > 1000 for x in f):>6} of {len(f)}")

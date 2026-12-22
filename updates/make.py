"""Makes the patches Undertow uses to rebuild new versions from old ones. Run every day by
.github/workflows/updates.yml.   python updates/make.py UNDERTOW-EXE OUT-DIR [only-this-name]

For every program in watch.json it finds the newest versions and makes a patch from each of the
few before it to the newest one. Patches carry pieces of the programs, so only list programs
whose licence lets anyone pass them on. Patches already in OUT-DIR/updates.tsv are kept."""
import json, os, re, subprocess, sys, tempfile, threading, urllib.request
from concurrent.futures import ThreadPoolExecutor

EXE, OUT, ONLY = os.path.abspath(sys.argv[1]), sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else None
STEPS = int(os.environ.get("STEPS", "3"))  # how many older versions can jump straight to the newest

def get(url):
    h = {"User-Agent": "undertow-updates"}
    if os.environ.get("GH_TOKEN") and url.startswith("https://api.github.com/"): h["Authorization"] = "Bearer " + os.environ["GH_TOKEN"]
    with urllib.request.urlopen(urllib.request.Request(url, headers=h), timeout=60) as r: return r.read()

def versions(w):
    """Links to the newest versions, newest first. Only one release line at a time."""
    if w["from"] == "node":
        v = [x["version"] for x in json.loads(get("https://nodejs.org/dist/index.json")) if "-" not in x["version"]]  # no alphas or betas
        line = v[0].split(".")[0]
        return [f"https://nodejs.org/dist/{x}/" + w["file"].format(v=x) for x in v if x.split(".")[0] == line][:STEPS + 1]
    out = []
    for r in json.loads(get(f"https://api.github.com/repos/{w['repo']}/releases?per_page=30")):
        if r["prerelease"] or r["draft"]: continue
        out += [a["browser_download_url"] for a in r["assets"] if re.fullmatch(w["match"], a["name"])][:1]
    return sorted(out, key=lambda u: [int(n) for n in re.findall(r"\d+", u.rsplit("/", 1)[1])], reverse=True)[:STEPS + 1]

os.makedirs(OUT, exist_ok=True)
done_file = os.path.join(OUT, "made.json")
done = set(json.load(open(done_file))) if os.path.exists(done_file) else set()

def one(w):
    """Everything new for one program. True if all went well."""
    try:
        new, *olds = versions(w)
        olds = [o for o in olds if f"{o} > {new}" not in done]
        if not olds: print(f"{w['name']}: nothing new", flush=True); return True
        with tempfile.TemporaryDirectory() as d:
            def fetch(u, n):
                p = os.path.join(d, n); subprocess.run(["curl", "-sSL", "--fail", "--retry", "4", "--retry-all-errors", "-C", "-", "-o", p, u], check=True); return p
            target = fetch(new, "new.zip")
            for i, o in enumerate(olds):
                old = fetch(o, f"old{i}.zip")  # its own name: -C would add to an earlier one
                with making:  # uses all cores, and adds to the shared list
                    r = subprocess.run([EXE, "update", "make", old, target, "--url", new, "--dir", OUT], capture_output=True, text=True)
                if r.returncode: raise RuntimeError(r.stderr.strip())
                print(f"{w['name']}: {o.rsplit('/', 1)[1]} > {new.rsplit('/', 1)[1]} ({os.path.getsize(target) / 1e6:.0f} MB): {r.stdout.strip().split(': ', 1)[1]}", flush=True)
                done.add(f"{o} > {new}"); os.remove(old)
        return True
    except Exception as e: print(f"{w['name']}: FAILED, {type(e).__name__}: {e}", flush=True); return False

making = threading.Lock()
watched = json.load(open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "watch.json")))
with ThreadPoolExecutor(4) as pool: ok = list(pool.map(one, [w for w in watched if not ONLY or w["name"] == ONLY]))
json.dump(sorted(done), open(done_file, "w"), indent=0)
sys.exit(0 if all(ok) else 1)

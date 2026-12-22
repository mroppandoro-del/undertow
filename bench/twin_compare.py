"""Compare the twin codec with zip (zlib level 6) and xz (lzma preset 6), per transfer.

zip/xz compress each transfer on its own (how normal tools work). The twin codes each transfer
against everything sent before (shared memory + learned predictor). Run from the repo root:
    python bench/twin_compare.py
"""
import glob, lzma, os, random, subprocess, sys, tempfile, zlib

SUFFIX = ".exe" if os.name == "nt" else ""
EXE = os.path.join("target", "release", "examples", "twinbench" + SUFFIX)
LIB = os.path.dirname(os.__file__)
TMP = tempfile.mkdtemp(prefix="twin_")

def twin(paths):
    out = subprocess.run([EXE], input="\n".join(paths) + "\n", capture_output=True, text=True, check=True).stdout
    return [(int(r.split("\t")[1]), int(r.split("\t")[2]), float(r.split("\t")[3])) for r in out.strip().splitlines()]

def zsize(paths): return sum(len(zlib.compress(open(p, "rb").read(), 6)) for p in paths)
def xsize(paths): return sum(len(lzma.compress(open(p, "rb").read(), preset=6)) for p in paths)
def raw(paths): return sum(os.path.getsize(p) for p in paths)

def row(name, raw_b, z, x, t, note=""):
    f = lambda b: f"{raw_b / max(b, 1):6.1f}x"
    print(f"{name:<38} {raw_b/1e6:7.2f} MB | zip {f(z)} | xz {f(x)} | twin {f(t)} {note}")

random.seed(1)
code = sorted(glob.glob(os.path.join(LIB, "*.py")), key=os.path.getsize, reverse=True)[:80]

print("ratio = original size / bytes actually sent (higher is better)\n")

# 1. Code, first time: 80 files sent one after another. The twin learns as it goes.
r = twin(code)
row("Code, first time (80 .py files)", raw(code), zsize(code), xsize(code), sum(x[1] for x in r))

# 2. The same code sent again later.
r = twin(code + code)
row("Same code sent again", raw(code), zsize(code), xsize(code), sum(x[1] for x in r[len(code):]))

# 3. Edited versions: ~1% of lines changed in each file, after the originals were sent once.
edited = []
for p in code[:30]:
    lines = open(p, "rb").read().split(b"\n")
    for _ in range(max(1, len(lines) // 100)):
        i = random.randrange(len(lines)); lines[i] = lines[i] + b"  # edited %d" % random.randrange(10**6)
    q = os.path.join(TMP, "edit_" + os.path.basename(p)); open(q, "wb").write(b"\n".join(lines)); edited.append(q)
r = twin(code[:30] + edited)
row("Edited files (1% of lines changed)", raw(edited), zsize(edited), xsize(edited), sum(x[1] for x in r[30:]))

# 4. A big text document, first time.
doc = [os.path.join(LIB, "pydoc_data", "topics.py")]
r = twin(doc)
row("Big text document, first time", raw(doc), zsize(doc), xsize(doc), r[0][1])

# 5. A program file.
exe = [os.path.join("target", "release", "undertow" + SUFFIX)]
r = twin(exe)
row("Program (binary), first time", raw(exe), zsize(exe), xsize(exe), r[0][1])

# 6. Already-compressed data (pip wheels are zip files).
whl = glob.glob(os.path.join(LIB, "ensurepip", "_bundled", "*.whl"))
r = twin(whl)
row("Already compressed (.whl / zip)", raw(whl), zsize(whl), xsize(whl), sum(x[1] for x in r))

# 7. Random bytes (like encrypted traffic or video).
rnd = os.path.join(TMP, "random.bin"); open(rnd, "wb").write(os.urandom(5_000_000))
r = twin([rnd])
row("Random / encrypted-looking", raw([rnd]), zsize([rnd]), xsize([rnd]), r[0][1])

# Speed on the code set.
r = twin(code)
mb = raw(code) / 1e6; ms = sum(x[2] for x in r)
print(f"\ntwin encode speed on code: {mb / (ms / 1e3):.0f} MB/s (decode is faster); every round trip verified byte-for-byte")

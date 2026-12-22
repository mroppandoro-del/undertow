//! Patches between two versions of a zip archive (and everything built on zip: jar, whl, msix,
//! vsix, apk...). Each file inside is copied as it is, patched from its old version, or carried
//! as new data; unchanged files aren't compressed again.
//!
//! The rebuilt archive holds exactly the same files with exactly the same contents, names and
//! dates, each checked by SHA-256. It is not the same archive byte for byte: patched files are
//! compressed again on this computer. So a checksum published for the whole archive won't match.

use crate::{apply, diff, pack, sha256, unpack};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

type Res<T> = Result<T, String>;
fn io(e: std::io::Error) -> String { e.to_string() }

/// One file inside an archive, as its table of contents describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry { pub name: Vec<u8>, pub made_by: u16, pub flags: u16, pub method: u16, pub time: u32, pub crc: u32, pub packed: u64, pub size: u64, pub attrs: u32, offset: u64 }

fn u16at(b: &[u8], i: usize) -> Res<u16> { b.get(i..i + 2).map(|x| u16::from_le_bytes(x.try_into().unwrap())).ok_or_else(|| "damaged archive".into()) }
fn u32at(b: &[u8], i: usize) -> Res<u32> { b.get(i..i + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap())).ok_or_else(|| "damaged archive".into()) }

/// Read an archive's table of contents.
pub fn contents(path: &Path) -> Res<Vec<Entry>> {
    let mut f = File::open(path).map_err(io)?;
    let len = f.metadata().map_err(io)?.len();
    contents_of(len, |at, n| { let mut b = vec![0; n]; f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(&mut b)).map_err(io)?; Ok(b) })
}

/// The same for an archive of `len` bytes that is somewhere else: `read(at, n)` fetches parts of
/// it. Only the table is read, never the files.
pub fn contents_of(len: u64, mut read: impl FnMut(u64, usize) -> Res<Vec<u8>>) -> Res<Vec<Entry>> {
    let tail = len.min(65_557);
    let t = read(len - tail, tail as usize)?;
    let end = t.windows(4).rposition(|w| w == b"PK\x05\x06").ok_or("not a zip archive")?;
    let (count, size, at) = (u16at(&t, end + 10)?, u32at(&t, end + 12)?, u32at(&t, end + 16)?);
    if count == u16::MAX || at == u32::MAX { return Err("archives over 4 GB aren't handled yet".into()); }
    if at as u64 + size as u64 > len { return Err("damaged archive".into()); }
    let c = if at as u64 >= len - tail { let i = (at as u64 - (len - tail)) as usize; t[i..i + size as usize].to_vec() } else { read(at as u64, size as usize)? };
    let (mut p, mut out) = (0usize, Vec::new());
    for _ in 0..count {
        if c.get(p..p + 4) != Some(b"PK\x01\x02") { return Err("damaged archive".into()); }
        let (n, x, k) = (u16at(&c, p + 28)? as usize, u16at(&c, p + 30)? as usize, u16at(&c, p + 32)? as usize);
        let e = Entry {
            made_by: u16at(&c, p + 4)?, flags: u16at(&c, p + 8)?, method: u16at(&c, p + 10)?, time: u32at(&c, p + 12)?,
            crc: u32at(&c, p + 16)?, packed: u32at(&c, p + 20)? as u64, size: u32at(&c, p + 24)? as u64,
            attrs: u32at(&c, p + 38)?, offset: u32at(&c, p + 42)? as u64, name: c.get(p + 46..p + 46 + n).ok_or("damaged archive")?.to_vec(),
        };
        if e.flags & 1 != 0 { return Err("encrypted archives aren't handled".into()); }
        if e.packed == u32::MAX as u64 || e.size == u32::MAX as u64 { return Err("archives over 4 GB aren't handled yet".into()); }
        if e.offset + e.packed > len { return Err("damaged archive".into()); }
        out.push(e);
        p += 46 + n + x + k;
    }
    Ok(out)
}

/// A name for what an archive *contains*: equal for a downloaded archive and a rebuilt one.
pub fn fingerprint(c: &[Entry]) -> [u8; 32] {
    let mut v: Vec<Vec<u8>> = c.iter().map(|e| [&e.name[..], &[0], &e.crc.to_le_bytes(), &e.size.to_le_bytes()].concat()).collect();
    v.sort();
    sha256(&v.concat())
}

fn packed_bytes(path: &Path, e: &Entry) -> Res<Vec<u8>> {
    let mut f = File::open(path).map_err(io)?;
    let mut h = [0u8; 30];
    f.seek(SeekFrom::Start(e.offset)).map_err(io)?;
    f.read_exact(&mut h).map_err(io)?;
    if &h[..4] != b"PK\x03\x04" { return Err("damaged archive".into()); }
    f.seek(SeekFrom::Current(u16at(&h, 26)? as i64 + u16at(&h, 28)? as i64)).map_err(io)?;
    let mut b = vec![0; e.packed as usize];
    f.read_exact(&mut b).map_err(io)?;
    Ok(b)
}

fn plain(e: &Entry, packed: &[u8]) -> Res<Vec<u8>> {
    let out = match e.method {
        0 => packed.to_vec(),
        8 => miniz_oxide::inflate::decompress_to_vec_with_limit(packed, e.size as usize).map_err(|_| "damaged archive")?,
        m => return Err(format!("compression method {m} isn't handled")),
    };
    if out.len() as u64 != e.size { return Err("damaged archive".into()); }
    Ok(out)
}

/// A file's checksum: SHA-256, or for big files the SHA-256 of its 4 MB blocks' SHA-256s, so all
/// cores can share the work.
fn checksum(data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 4 << 20;
    if data.len() <= BLOCK { return sha256(data); }
    let blocks: Vec<&[u8]> = data.chunks(BLOCK).collect();
    sha256(&parallel(blocks.len(), |i| Ok(sha256(blocks[i]))).unwrap_or_default().concat())
}

/// Compress on all cores: 1 MB blocks, each ending on a byte boundary so they simply join up
/// into one ordinary deflate stream.
fn deflate(data: &[u8]) -> Vec<u8> {
    use miniz_oxide::deflate::core::{compress, create_comp_flags_from_zip_params, CompressorOxide, TDEFLFlush, TDEFLStatus};
    const BLOCK: usize = 1 << 20;
    let blocks: Vec<&[u8]> = data.chunks(BLOCK).collect();
    let one = |i: usize| -> Res<Vec<u8>> {
        let last = i + 1 == blocks.len();
        let mut c = CompressorOxide::new(create_comp_flags_from_zip_params(4, 0, 0));
        let (mut out, mut at, mut inp) = (vec![0; blocks[i].len() + blocks[i].len() / 8 + 1024], 0, blocks[i]);
        loop {
            let (status, used, made) = compress(&mut c, inp, &mut out[at..], if last { TDEFLFlush::Finish } else { TDEFLFlush::Sync });
            inp = &inp[used..];
            at += made;
            match status {
                TDEFLStatus::Done => break,
                TDEFLStatus::Okay if !last && inp.is_empty() && at < out.len() => break,
                TDEFLStatus::Okay => { let n = out.len(); out.resize(n * 2, 0); }
                _ => return Err("compression failed".into()),
            }
        }
        out.truncate(at);
        Ok(out)
    };
    if blocks.len() < 2 { return miniz_oxide::deflate::compress_to_vec(data, 4); }
    parallel(blocks.len(), one).map(|v| v.concat()).unwrap_or_else(|_| miniz_oxide::deflate::compress_to_vec(data, 4))
}

/// Run `work(i)` for 0..n on all cores.
fn parallel<T: Send>(n: usize, work: impl Fn(usize) -> Res<T> + Sync) -> Res<Vec<T>> {
    let next = AtomicUsize::new(0); // callers put the biggest jobs first
    let out = Mutex::new((0..n).map(|_| None).collect::<Vec<Option<T>>>());
    let failed: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|s| for _ in 0..std::thread::available_parallelism().map_or(4, |c| c.get()).min(16) {
        s.spawn(|| loop {
            let i = next.fetch_add(1, Relaxed);
            if i >= n || failed.lock().unwrap().is_some() { return; }
            match work(i) { Ok(v) => out.lock().unwrap()[i] = Some(v), Err(e) => { *failed.lock().unwrap() = Some(e); return; } }
        });
    });
    if let Some(e) = failed.into_inner().unwrap() { return Err(e); }
    out.into_inner().unwrap().into_iter().map(|v| v.ok_or_else(|| "a worker stopped".into())).collect()
}

/// "folder-1.2/bin/x" and "folder-1.3/bin/x" are the same file of two versions.
fn inner(name: &[u8]) -> &[u8] { name.iter().position(|b| *b == b'/').map_or(name, |i| &name[i + 1..]) }

/// A name without the parts that change from version to version (every piece with a digit in it):
/// "Tool_v4.7-stable.exe" and "Tool_v4.8-stable.exe" both become "tool stable exe".
fn versionless(name: &[u8]) -> Vec<u8> {
    name.split(|b| !b.is_ascii_alphanumeric()).filter(|w| !w.is_empty() && !w.iter().any(u8::is_ascii_digit)).collect::<Vec<_>>().join(&b' ').to_ascii_lowercase()
}

/// How many bytes two names share at their start and end.
fn alike(a: &[u8], b: &[u8]) -> usize {
    let n = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    n + a[n..].iter().rev().zip(b[n..].iter().rev()).take_while(|(x, y)| x == y).count()
}

const MAGIC: &[u8; 8] = b"UTPATCH1";
const SAME: u8 = 0;
const PATCH: u8 = 1;
const NEW: u8 = 2;

#[derive(Debug, Default, Clone)]
pub struct Report { pub files: usize, pub same: usize, pub patched: usize, pub fresh: usize, pub patch_bytes: u64 }

/// Make the patch that turns archive `old` into archive `new`.
pub fn make(old: &Path, new: &Path, out: &Path) -> Res<Report> {
    let (a, b) = (contents(old)?, contents(new)?);
    let (mut by_content, mut by_name, mut by_inner) = (HashMap::new(), HashMap::new(), HashMap::new());
    let mut by_versionless: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    for (i, e) in a.iter().enumerate() { if e.size > 0 { by_versionless.entry(versionless(&e.name)).or_default().push(i); } }
    for (i, e) in a.iter().enumerate() { by_content.insert((e.crc, e.size), i); by_name.insert(&e.name[..], i); by_inner.insert(inner(&e.name), i); }
    let old_data = |k: usize| plain(&a[k], &packed_bytes(old, &a[k])?);
    let items = parallel(b.len(), |i| -> Res<(u8, usize, [u8; 32], Vec<u8>)> {
        let e = &b[i];
        let data = plain(e, &packed_bytes(new, e)?)?;
        let sum = checksum(&data);
        if let Some(&k) = by_content.get(&(e.crc, e.size)) { if old_data(k)? == data { return Ok((SAME, k, sum, vec![])); } }
        let from = by_name.get(&e.name[..]).or_else(|| by_inner.get(inner(&e.name))).copied()
            // Its name has changed: the old file whose name differs only in version numbers.
            .or_else(|| by_versionless.get(&versionless(&e.name))?.iter().copied().max_by_key(|&k| (alike(&a[k].name, &e.name), std::cmp::Reverse(a[k].size.abs_diff(e.size)))));
        if let Some(k) = from {
            let o = old_data(k)?;
            if o.len() < crate::MAX_LEN && data.len() < crate::MAX_LEN {
                let p = diff(&o, &data);
                // A patch this good can't be beaten by sending the file whole.
                if p.len() < data.len() / 50 { return Ok((PATCH, k, sum, p)); }
                let fresh = pack(&data);
                return Ok(if p.len() < fresh.len() { (PATCH, k, sum, p) } else { (NEW, 0, sum, fresh) });
            }
        }
        Ok((NEW, 0, sum, pack(&data)))
    })?;
    let mut m = Vec::new();
    m.extend_from_slice(&fingerprint(&a));
    m.extend_from_slice(&fingerprint(&b));
    m.extend_from_slice(&(b.len() as u32).to_le_bytes());
    let text = |m: &mut Vec<u8>, t: &[u8]| { m.extend_from_slice(&(t.len() as u16).to_le_bytes()); m.extend_from_slice(t); };
    let mut r = Report { files: b.len(), ..Default::default() };
    for (e, (kind, k, sum, blob)) in b.iter().zip(&items) {
        m.push(*kind);
        text(&mut m, &e.name);
        for v in [e.made_by, e.flags & 0x0800] { m.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.time, e.crc, e.size as u32, e.attrs] { m.extend_from_slice(&v.to_le_bytes()); }
        m.extend_from_slice(sum);
        if *kind != NEW { text(&mut m, &a[*k].name); }
        if *kind != SAME { m.extend_from_slice(&(blob.len() as u32).to_le_bytes()); }
        match *kind { SAME => r.same += 1, PATCH => r.patched += 1, _ => r.fresh += 1 }
    }
    let m = pack(&m);
    let mut body = (m.len() as u32).to_le_bytes().to_vec();
    body.extend_from_slice(&m);
    for (_, _, _, blob) in &items { body.extend_from_slice(blob); }
    std::fs::write(out, [&MAGIC[..], &sha256(&body), &body].concat()).map_err(io)?;
    r.patch_bytes = out.metadata().map_err(io)?.len();
    Ok(r)
}

struct Cur<'a>(&'a [u8]);
impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> { if n > self.0.len() { return Err("damaged patch".into()); } let (a, b) = self.0.split_at(n); self.0 = b; Ok(a) }
    fn u8(&mut self) -> Res<u8> { Ok(self.take(1)?[0]) }
    fn u16(&mut self) -> Res<u16> { Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap())) }
    fn u32(&mut self) -> Res<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn text(&mut self) -> Res<&'a [u8]> { let n = self.u16()? as usize; self.take(n) }
    fn sum(&mut self) -> Res<[u8; 32]> { Ok(self.take(32)?.try_into().unwrap()) }
}

struct Item<'a> { kind: u8, e: Entry, sum: [u8; 32], from: Option<&'a Entry>, blob: &'a [u8] }

/// Rebuild the new archive at `out` (which must not exist yet) from `old` and a patch. Every
/// file is checked; on any problem nothing is left behind.
pub fn rebuild(old: &Path, patch: &Path, out: &Path) -> Res<Report> {
    let a = contents(old)?;
    let bytes = std::fs::read(patch).map_err(io)?;
    let mut blobs = Cur(&bytes);
    if blobs.take(8)? != MAGIC { return Err("not an Undertow patch".into()); }
    if blobs.sum()? != sha256(blobs.0) { return Err("damaged patch".into()); }
    let n = blobs.u32()? as usize;
    let table = unpack(blobs.take(n)?)?;
    let mut m = Cur(&table);
    if m.sum()? != fingerprint(&a) { return Err("this patch is for a different old version".into()); }
    let new_print = m.sum()?;
    let by_name: HashMap<&[u8], &Entry> = a.iter().map(|e| (&e.name[..], e)).collect();
    let count = m.u32()? as usize;
    let mut items = Vec::new();
    let mut r = Report { files: count, patch_bytes: bytes.len() as u64, ..Default::default() };
    for _ in 0..count {
        let kind = m.u8()?;
        let name = m.text()?.to_vec();
        let (made_by, flags, time, crc, size, attrs) = (m.u16()?, m.u16()?, m.u32()?, m.u32()?, m.u32()? as u64, m.u32()?);
        let sum = m.sum()?;
        let from = if kind != NEW { Some(*by_name.get(m.text()?).ok_or("damaged patch")?) } else { None };
        let blob: &[u8] = if kind != SAME { let n = m.u32()? as usize; blobs.take(n)? } else { &[] };
        match kind { SAME => r.same += 1, PATCH => r.patched += 1, NEW => r.fresh += 1, _ => return Err("damaged patch".into()) }
        items.push(Item { kind, sum, from, blob, e: Entry { name, made_by, flags, method: 0, time, crc, packed: 0, size, attrs, offset: 0 } });
    }
    if fingerprint(&items.iter().map(|i| i.e.clone()).collect::<Vec<_>>()) != new_print { return Err("damaged patch".into()); }
    let file = File::options().write(true).create_new(true).open(out).map_err(io)?;
    let done = write_archive(old, &items, file);
    if done.is_err() { let _ = std::fs::remove_file(out); }
    done.map(|_| r)
}

fn write_archive(old: &Path, items: &[Item], file: File) -> Res<()> {
    let file = Mutex::new((file, 0u64));
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(items[i].e.size));
    let mut done = parallel(items.len(), |k| {
        let i = order[k];
        let it = &items[i];
        let mut e = it.e.clone();
        let old_packed = match it.from { Some(o) => packed_bytes(old, o)?, None => vec![] };
        let data = match (it.kind, it.from) {
            (SAME, Some(o)) => plain(o, &old_packed)?,
            (PATCH, Some(o)) => apply(&plain(o, &old_packed)?, it.blob)?,
            _ => unpack(it.blob)?,
        };
        // Checking and compressing side by side: for one huge file, both take a while.
        let mut z = Vec::new();
        let sum = std::thread::scope(|s| {
            let sum = s.spawn(|| checksum(&data));
            if it.kind != SAME { z = deflate(&data); }
            sum.join().unwrap_or_default()
        });
        if data.len() as u64 != e.size || sum != it.sum { return Err(format!("{} didn't come out right", String::from_utf8_lossy(&e.name))); }
        let packed = match (it.kind, it.from) {
            (SAME, Some(o)) => { e.method = o.method; old_packed }
            _ => { if z.len() < data.len() { e.method = 8; z } else { data } }
        };
        e.packed = packed.len() as u64;
        let mut h = Vec::with_capacity(30 + e.name.len());
        h.extend_from_slice(b"PK\x03\x04\x14\x00");
        for v in [e.flags, e.method] { h.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.time, e.crc, e.packed as u32, e.size as u32] { h.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.name.len() as u16, 0] { h.extend_from_slice(&v.to_le_bytes()); }
        h.extend_from_slice(&e.name);
        let mut f = file.lock().unwrap();
        e.offset = f.1;
        f.0.write_all(&h).and_then(|_| f.0.write_all(&packed)).map_err(io)?;
        f.1 += (h.len() + packed.len()) as u64;
        if f.1 > u32::MAX as u64 { return Err("archives over 4 GB aren't handled yet".into()); }
        Ok((i, e))
    })?;
    done.sort_by_key(|x| x.0); // the table lists files in the original order
    let done: Vec<Entry> = done.into_iter().map(|x| x.1).collect();
    let (mut f, at) = file.into_inner().unwrap();
    let mut t = Vec::new();
    for e in &done {
        t.extend_from_slice(b"PK\x01\x02");
        for v in [e.made_by, 20, e.flags, e.method] { t.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.time, e.crc, e.packed as u32, e.size as u32] { t.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.name.len() as u16, 0, 0, 0, 0] { t.extend_from_slice(&v.to_le_bytes()); }
        for v in [e.attrs, e.offset as u32] { t.extend_from_slice(&v.to_le_bytes()); }
        t.extend_from_slice(&e.name);
    }
    let size = t.len() as u32;
    t.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    for _ in 0..2 { t.extend_from_slice(&(done.len() as u16).to_le_bytes()); }
    for v in [size, at as u32] { t.extend_from_slice(&v.to_le_bytes()); }
    t.extend_from_slice(&[0, 0]);
    f.write_all(&t).map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip(path: &Path, files: &[(&str, Vec<u8>)]) {
        let blobs: Vec<Vec<u8>> = files.iter().map(|f| pack(&f.1)).collect();
        let crc = |d: &[u8]| { let mut c = !0u32; for b in d { c ^= *b as u32; for _ in 0..8 { c = if c & 1 == 1 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }; } } !c };
        let items: Vec<Item> = files.iter().zip(&blobs).map(|(f, b)| Item { kind: NEW, sum: checksum(&f.1), from: None, blob: b,
            e: Entry { name: f.0.into(), made_by: 20, flags: 0, method: 0, time: 0x5A21_6000, crc: crc(&f.1), packed: 0, size: f.1.len() as u64, attrs: 0, offset: 0 } }).collect();
        let _ = std::fs::remove_file(path);
        write_archive(path, &items, File::create(path).unwrap()).unwrap();
    }

    #[test]
    fn an_update_is_rebuilt_exactly_and_problems_leave_nothing_behind() {
        let d = std::env::temp_dir().join(format!("ut_archive_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = |n: &str| d.join(n);
        let mut s = 7u64;
        let big: Vec<u8> = (0..5_000_000).map(|i| { if i % 3 == 0 { s ^= s << 13; s ^= s >> 7; s ^= s << 17; } (s >> 20) as u8 }).collect();
        let mut big2 = big.clone(); big2.splice(1000..1000, *b"inserted"); big2[4_000_000] ^= 1;
        zip(&p("old.zip"), &[("app-1/big.exe", big), ("app-1/same.txt", b"unchanged".to_vec()), ("app-1/empty", vec![]), ("app-1/gone", vec![1; 99])]);
        zip(&p("new.zip"), &[("app-2/big.exe", big2), ("app-2/same.txt", b"unchanged".to_vec()), ("app-2/empty", vec![]), ("app-2/new.txt", b"brand new".to_vec())]);
        let r = make(&p("old.zip"), &p("new.zip"), &p("u")).unwrap();
        assert_eq!((r.same, r.patched, r.fresh), (2, 1, 1));
        assert!(r.patch_bytes < 1500, "{}", r.patch_bytes);
        rebuild(&p("old.zip"), &p("u"), &p("out.zip")).unwrap();
        let (a, b) = (contents(&p("new.zip")).unwrap(), contents(&p("out.zip")).unwrap());
        assert_eq!(fingerprint(&a), fingerprint(&b));
        for (x, y) in a.iter().zip(&b) {
            assert_eq!((&x.name, x.time), (&y.name, y.time));
            assert!(plain(x, &packed_bytes(&p("new.zip"), x).unwrap()) == plain(y, &packed_bytes(&p("out.zip"), y).unwrap()));
        }
        // A version number in the file's own name doesn't hide what it is.
        let tool: Vec<u8> = (0..200_000u64).map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as u8).collect();
        let mut tool2 = tool.clone(); tool2[77_777] ^= 1;
        zip(&p("t1.zip"), &[("Tool_v4.7-stable_win32.exe", vec![5; 1000]), ("Tool_v4.7-stable_win64.exe", tool)]);
        zip(&p("t2.zip"), &[("Tool_v4.8-stable_win64.exe", tool2)]);
        let r = make(&p("t1.zip"), &p("t2.zip"), &p("t")).unwrap();
        assert!(r.patched == 1 && r.patch_bytes < 1500, "{r:?}");
        rebuild(&p("t1.zip"), &p("t"), &p("t3.zip")).unwrap();
        // A rebuilt archive is as good a starting point as a downloaded one.
        assert_eq!(make(&p("out.zip"), &p("new.zip"), &p("u2")).unwrap().same, 4);
        assert!(rebuild(&p("new.zip"), &p("u"), &p("x.zip")).unwrap_err().contains("different old version"));
        assert!(rebuild(&p("old.zip"), &p("u"), &p("out.zip")).is_err(), "never overwrites");
        let good = std::fs::read(p("u")).unwrap();
        for k in (8..good.len()).step_by(7) {
            let mut q = good.clone(); q[k] ^= 0x10;
            std::fs::write(p("bad"), &q).unwrap();
            assert!(rebuild(&p("old.zip"), &p("bad"), &p("x.zip")).is_err() && !p("x.zip").exists(), "damage at {k}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}

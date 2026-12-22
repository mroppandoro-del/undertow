//! Reads file paths from stdin (one per line) and sends them, in order, through ONE twin pair.
//! Prints: path, raw bytes, twin bytes, encode ms, decode ms (and checks every round trip).
use ut_twin::Twin;
use std::io::BufRead;
use std::time::Instant;
fn main() {
    let (mut a, mut b) = (Twin::new(16 << 20), Twin::new(16 << 20));
    for line in std::io::stdin().lock().lines() {
        let path = line.unwrap();
        if path.trim().is_empty() { continue; }
        let data = std::fs::read(path.trim()).unwrap();
        let t = Instant::now();
        let f = a.pack(&data);
        let enc = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        let back = b.unpack(&f).unwrap();
        let dec = t.elapsed().as_secs_f64() * 1e3;
        assert_eq!(back, data, "round trip failed for {path}");
        println!("{}\t{}\t{}\t{:.1}\t{:.1}", path.trim(), data.len(), f.len(), enc, dec);
    }
}

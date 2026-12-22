//! delta OLD NEW: patch size and speed for two files.
fn main() {
    let a: Vec<Vec<u8>> = std::env::args().skip(1).map(|f| std::fs::read(f).unwrap()).collect();
    let t = std::time::Instant::now();
    let p = ut_delta::diff(&a[0], &a[1]);
    let made = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    assert!(ut_delta::apply(&a[0], &p).unwrap() == a[1], "WRONG RESULT");
    println!("{:.1} MB -> {:.3} MB patch   made in {made:.1} s, applied in {:.1} s, result identical", a[1].len() as f64 / 1e6, p.len() as f64 / 1e6, t.elapsed().as_secs_f64());
}

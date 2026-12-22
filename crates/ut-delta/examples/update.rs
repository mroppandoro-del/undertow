//! update make OLD.zip NEW.zip PATCH | update apply OLD.zip PATCH NEW.zip
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let p = |i: usize| std::path::Path::new(&a[i]);
    let t = std::time::Instant::now();
    let r = if a[0] == "make" { ut_delta::archive::make(p(1), p(2), p(3)) } else { ut_delta::archive::rebuild(p(1), p(2), p(3)) }.unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
    println!("{}: {} files: {} the same, {} patched, {} new; patch {:.3} MB; {:.1} s", a[0], r.files, r.same, r.patched, r.fresh, r.patch_bytes as f64 / 1e6, t.elapsed().as_secs_f64());
}

//! How often does a game packet get lost, with backup copies of earlier packets riding along
//! ("piggyback") and/or the same packet sent over two routes? Pure model over a Gilbert loss
//! channel (bursty loss), 60 packets/s, 200 000 packets per case.
use ut_impair::{Fate, LinkConfig, LinkModel};

fn lost_fraction(loss: f64, burst: f64, copies: usize, routes: usize) -> f64 { lost_with(loss, burst, &(1..=copies).collect::<Vec<_>>(), routes) }

/// `offsets`: packet i also rides along in packets i+o for each o.
fn lost_with(loss: f64, burst: f64, offsets: &[usize], routes: usize) -> f64 {
    let n = 200_000usize;
    let mut links: Vec<LinkModel> = (0..routes).map(|r| LinkModel::new(LinkConfig { loss, burst, delay_us: 0, seed: 11 + r as u64, ..Default::default() })).collect();
    // arrived[i] = packet i made it on at least one route
    let mut arrived = vec![false; n];
    for i in 0..n {
        let t = i as u64 * 16_667;
        for l in links.iter_mut() { if matches!(l.offer(t, 200), Fate::Deliver { .. }) { arrived[i] = true; } }
    }
    // Packet i is recovered if it, or any of the next `copies` packets (which carry it), arrived.
    let lost = (0..n).filter(|&i| !(arrived[i] || offsets.iter().any(|&o| i + o < n && arrived[i + o]))).count();
    lost as f64 / n as f64
}

fn main() {
    if std::env::args().any(|a| a == "--spacing") {
        println!("one route, 2 backups: which spacing survives bursts?\n");
        for &(loss, burst, label) in &[(0.05, 1.0, "5% random"), (0.05, 3.0, "5% bursts of 3"), (0.10, 2.0, "10% bursts of 2"), (0.20, 5.0, "20% bursts of 5")] {
            let base = lost_fraction(loss, burst, 0, 1);
            print!("{label:<18} normal {:>6.2}% |", base * 100.0);
            for offs in [[1usize, 2], [1, 4], [2, 6], [3, 8], [4, 10]] {
                let x = lost_with(loss, burst, &offs, 1);
                print!(" +{:?}: {:.3}%", offs, x * 100.0);
            }
            println!();
        }
        return;
    }
    println!("game packets lost (as the game sees them), 60 packets/s\n");
    println!("{:<26} {:>10} {:>16} {:>16} {:>22}", "link", "normal", "+2 backups", "2 routes", "2 routes + 2 backups");
    for &(loss, burst, label) in &[(0.01, 1.0, "1% random"), (0.05, 1.0, "5% random"), (0.05, 3.0, "5% in bursts of 3"), (0.10, 2.0, "10% in bursts of 2"), (0.20, 5.0, "20% in bursts of 5")] {
        let base = lost_fraction(loss, burst, 0, 1);
        let pig = lost_fraction(loss, burst, 2, 1);
        let two = lost_fraction(loss, burst, 0, 2);
        let both = lost_fraction(loss, burst, 2, 2);
        let f = |x: f64| if x == 0.0 { "0 (none)".to_string() } else { format!("{:.3}% ({:.0}x)", x * 100.0, base / x) };
        println!("{label:<26} {:>9.2}% {:>16} {:>16} {:>22}", base * 100.0, f(pig), f(two), f(both));
    }
}

#[allow(dead_code)]
fn spacing() {}

//! Prints the applications on this PC and how long sampling takes.

use std::time::{Duration, Instant};

use appscope_collector::sampler::Sampler;

fn main() {
    let mut sampler = Sampler::new(vec!["/usr/share/applications".into()]);
    let mut last = None;
    for i in 0..8 {
        let start = Instant::now();
        last = Some(sampler.sample(None).0);
        eprintln!("sample {i}: {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_secs(1));
    }
    let mut snap = last.expect("sampled at least once");
    snap.apps.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    println!("{:#?}", snap.system);
    for a in snap.apps.iter().take(30) {
        let ports: Vec<u16> = a.ports.iter().map(|p| p.port).take(6).collect();
        println!(
            "{:<10} {:<40} {:>5.1}% {:>6} MB  W {:>9}/s  {ports:?}",
            format!("{:?}", a.id.kind),
            a.id.id,
            a.cpu,
            a.memory >> 20,
            a.disk.written
        );
    }
}

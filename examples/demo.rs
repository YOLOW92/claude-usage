//! Draws the black hole without a window: renders frames for the README, or measures the cost.
//!
//! cargo run --release --example demo -- <scene> <frames> <fps> <out dir | -> [keep every Nth]
//!
//! Scenes: `calm`, `story`, or one event at 1 s: `x2` closes session 2, `i1` lets it wait, `p12` ends subagent 12.
//! Environment: `Z` scale, `SIZE` of the hole, `N` stars, `NP` no planets, `EARLY` speed before the first frame
//! (3.5 starts with the camera on its way up). Frames are raw RGB on a dark desktop color.
#[path = "../src/hole.rs"]
#[allow(dead_code)]
mod hole;
use hole::*;
const RGB: [u32; 6] = [0x46b4ff, 0xff7a2e, 0x7d8bff, 0x19c3e6, 0x2f8bff, 0xffa04a];
fn stars(l: &[(u64, bool)]) -> Vec<Star> { l.iter().map(|&(i, idle)| Star { id: i, rgb: RGB[i as usize % 6], size: [1.0, 0.8, 1.25, 0.7, 1.1, 0.9][i as usize % 6], ring: i as usize % 7, idle }).collect() }
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (n, fps, every): (usize, f32, usize) = (a[2].parse().unwrap(), a[3].parse().unwrap(), a.get(5).map_or(1, |v| v.parse().unwrap()));
    let z: f32 = std::env::var("Z").map_or(1.0, |v| v.parse().unwrap());
    let (w, h) = ((960.0 * z) as usize, (300.0 * z) as usize);
    let mut o = Hole::new(w, h, z);
    let mut p = vec![0u32; w * h];
    o.set_rings(&[0.10, 0.16, 0.22, 0.12, 0.18, 0.12, 0.10].iter().enumerate().map(|(i, s)| Ring { share: *s, rgb: RGB[(i + 5) % 6], joined: false }).collect::<Vec<_>>());
    let size: f32 = std::env::var("SIZE").map_or(0.5, |v| v.parse().unwrap());
    o.set_size(size);
    let (mut st, mut pl) = ((0..std::env::var("N").map_or(4, |v| v.parse().unwrap())).map(|i| (i as u64, false)).collect::<Vec<_>>(), if std::env::var("NP").is_ok() { vec![] } else { vec![(10u64, 0u64), (11, 0), (12, 2), (13, 2), (14, 2)] });
    let mut events: Vec<(f32, &str)> = match a[1].as_str() {
        "new" => vec![(0.5, "n4"), (4.5, "n5")],
        "story" => vec![(0.5, "n4"), (8.0, "p12"), (9.5, "i1"), (11.5, "x2"), (18.5, "w1"), (20.0, "p10")],
        "busy" | "calm" => vec![],
        s => vec![(1.0, s)],
    };
    let warm = 6 * fps as usize;
    let early: f32 = std::env::var("EARLY").map_or(0.4, |v| v.parse().unwrap());
    let set = |o: &mut Hole, st: &[(u64, bool)], pl: &[(u64, u64)]| { o.set_stars(&stars(st)); o.set_planets(&pl.iter().map(|&(id, star)| Planet { id, star, rgb: if id % 2 == 0 { 0xff7a2e } else { 0x46b4ff }, size: 0.7 + 0.3 * (id % 3) as f32 }).collect::<Vec<_>>()); };
    set(&mut o, &st, &pl);
    let mut took = Vec::new();
    for f in 0..n + warm {
        let t = f as f32 / fps - 6.0;
        while events.first().is_some_and(|e| t >= e.0) {
            let e = events.remove(0).1;
            let id: u64 = e[1..].parse().unwrap();
            match &e[..1] { "p" => pl.retain(|v| v.0 != id), "i" => st.iter_mut().for_each(|v| if v.0 == id { v.1 = true }), "w" => st.iter_mut().for_each(|v| if v.0 == id { v.1 = false }), "n" => st.push((id, false)), _ => { st.retain(|v| v.0 != id); pl.retain(|v| v.1 != id) } }
            set(&mut o, &st, &pl);
        }
        for (k, &(id, idle)) in st.iter().enumerate() { if !idle { o.set_rate(id, [120.0, 70.0, 160.0, 95.0][k % 4]); if f % (fps as usize * 3) == k * 17 % (fps as usize * 3) { o.feed(id, 0.55); } } else { o.set_rate(id, 0.0); } }
        let c = std::time::Instant::now();
        o.frame(1.0 / fps, if f < warm { early } else { 0.4 }, &mut p);
        if f >= warm { took.push(c.elapsed().as_secs_f32() * 1e3); }
        if a[4] != "-" && f >= warm && (f - warm) % every == 0 {
            // 深色桌面底，预乘混合
            let mut b = Vec::with_capacity(w * h * 3);
            for v in &p { let k = 255 - (v >> 24); for (s, g) in [(16, 16u32), (8, 19), (0, 26)] { b.push(((v >> s & 255) + g * k / 255).min(255) as u8); } }
            std::fs::write(format!("{}/{:04}.rgb", a[4], (f - warm) / every), b).unwrap();
        }
    }
    took.sort_by(f32::total_cmp);
    println!("{} 每帧 {:.2} ms，中位 {:.2}，最长 {:.2}", a[1], took.iter().sum::<f32>() / n as f32, took[n / 2], took[n - 1]);
}

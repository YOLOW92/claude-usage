//! 会话表怎么变成圈和恒星：谁有自己的圈、次序、宽度、颜色。

use crate::day::{Day, NONE};
use crate::gfx::DARK;
use crate::hole::{Planet, Ring, Star};
use crate::live::Agent;

/// 最多几圈，“其他”也算一圈
const MOST: usize = 10;
/// 再小的会话也占这么宽
const LEAST: f64 = 0.02;
/// 会话里另一种型号超过这么多才单独画出来
const PART: f64 = 0.02;

/// 一个会话，或者合在一起的“其他”
#[derive(PartialEq, Debug)]
pub struct Item {
    pub of: Vec<u16>,
    pub other: bool,
    /// 它的第一段在 `rings` 里的下标
    pub at: usize,
}

#[derive(Default)]
pub struct Look {
    pub rings: Vec<Ring>,
    pub stars: Vec<Star>,
    pub items: Vec<Item>,
    /// `rings` 每一段属于哪个 `items`
    pub item: Vec<usize>,
}

/// 同一型号的不同会话：色相往两边错开，再配一点深浅，相邻的差得最远。
/// 蓝色两边是青和紫，离别的系列远，可以错得开；其他系列只错一点，免得串色。
pub fn shade(rgb: u32, k: u8) -> u32 {
    const STEP: [(f32, f32); 7] = [(0.0, 1.0), (-19.0, 1.04), (21.0, 1.10), (-9.0, 0.86), (11.0, 1.16), (-27.0, 0.94), (30.0, 1.0)];
    let (turn, light) = STEP[k as usize % 7];
    let c = [16, 8, 0].map(|s| (rgb >> s & 255) as f32 / 255.0);
    let (hi, lo) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
    let d = (hi - lo).max(1e-6);
    let hue = 60.0 * if hi == c[0] { ((c[1] - c[2]) / d).rem_euclid(6.0) } else if hi == c[1] { (c[2] - c[0]) / d + 2.0 } else { (c[0] - c[1]) / d + 4.0 };
    let hue = (hue + if (190.0..240.0).contains(&hue) { turn } else { turn * 0.35 }).rem_euclid(360.0);
    // HSV → RGB，明度按 light 调，亮过头的部分往白里走
    let (v, sat) = (hi * light, d / hi.max(1e-6));
    let f = |n: f32| {
        let q = (n + hue / 60.0) % 6.0;
        (v * (1.0 - sat * q.min(4.0 - q).clamp(0.0, 1.0)) + (v - 1.0).max(0.0) * 0.6).min(1.0)
    };
    [f(5.0), f(3.0), f(1.0)].iter().fold(0, |a, x| a << 8 | (x * 255.0).round() as u32)
}

/// 各占多少：先保证每个都有 LEAST，剩下的按比例分，加起来是 1
fn widths(v: &[f64]) -> Vec<f64> {
    let least = LEAST.min(1.0 / v.len().max(1) as f64);
    let mut small = vec![false; v.len()];
    loop {
        let big: f64 = v.iter().zip(&small).filter(|x| !x.1).map(|x| x.0).sum();
        let room = 1.0 - least * small.iter().filter(|s| **s).count() as f64;
        let w: Vec<f64> = v.iter().zip(&small).map(|(x, s)| if *s || big <= 0.0 { least } else { x / big * room }).collect();
        let before = small.clone();
        small.iter_mut().zip(&w).for_each(|(s, w)| *s |= *w < least);
        if small == before {
            let sum: f64 = w.iter().sum();
            return w.iter().map(|x| x / sum.max(1e-12)).collect();
        }
    }
}

pub fn color(day: &Day, s: u16) -> u32 {
    let s = &day.sessions[s as usize];
    if s.model == NONE { 0xb8c4d8 } else { shade(DARK.tint(day.tint(s.model)), s.shade) }
}

pub fn look(day: &Day) -> Look {
    let run = |s: u16| day.sessions[s as usize].run;
    let mut all: Vec<(u16, f64)> = (0..day.sessions.len() as u16)
        .map(|i| (i, day.sum(|s| s == i)))
        .filter(|(i, v)| v.tok > 0 || run(*i) > 0)
        .map(|(i, v)| (i, v.usd))
        .collect();
    // 有恒星的先有自己的圈（恒星要落在上面），在跑的又比在等人的优先，其余的金额大的优先
    let rank = |s: u16| (run(s) > 0) as u8 + day.sessions[s as usize].busy() as u8;
    all.sort_by(|a, b| rank(b.0).cmp(&rank(a.0)).then(b.1.total_cmp(&a.1)).then(a.0.cmp(&b.0)));
    let lost = day.sum(|s| s == NONE);
    let keep = if all.len() + (lost.tok > 0) as usize > MOST { MOST - 1 } else { all.len() };
    let rest = all.split_off(keep.min(all.len()));
    // 最近的在最外；同时在跑的几个按开始跑的先后排，不然每来一条回复就换一次位置
    all.sort_by_key(|&(i, _)| {
        let s = &day.sessions[i as usize];
        if s.run > 0 { (1, s.run, i) } else { (0, s.last, i) }
    });
    let mut l = Look::default();
    let mut usd = Vec::new();
    if !rest.is_empty() || lost.tok > 0 {
        usd.push(rest.iter().map(|r| r.1).sum::<f64>() + lost.usd);
        let of = rest.iter().map(|r| r.0).chain((lost.tok > 0).then_some(NONE)).collect();
        l.items.push(Item { of, other: true, at: 0 });
    }
    for (i, v) in &all {
        usd.push(*v);
        l.items.push(Item { of: vec![*i], other: false, at: 0 });
    }
    for (n, (it, w)) in l.items.iter_mut().zip(widths(&usd)).enumerate() {
        it.at = l.rings.len();
        let mut parts = Vec::new();
        let main = if it.other {
            DARK.tint((255, 0))
        } else {
            let s = &day.sessions[it.of[0] as usize];
            if usd[n] > 0.0 {
                let core = |m: u16| crate::price::core(&day.models[m as usize]);
                let mix = day.mix(|x| x == it.of[0]);
                parts.extend(mix.iter().filter(|(m, v)| s.model != NONE && core(*m) != core(s.model) && v.usd / usd[n] > PART).map(|(m, v)| (v.usd / usd[n], shade(DARK.tint(day.tint(*m)), s.shade))));
            }
            color(day, it.of[0])
        };
        let rest = 1.0 - parts.iter().map(|p| p.0).sum::<f64>();
        l.rings.push(Ring { share: (w * rest) as f32, rgb: main, joined: false });
        l.rings.extend(parts.iter().map(|&(p, rgb)| Ring { share: (w * p) as f32, rgb, joined: true }));
        l.item.resize(l.rings.len(), n);
        if !it.other && run(it.of[0]) > 0 {
            let size = 0.6 + 0.8 * w.sqrt();
            l.stars.push(Star { id: day.sessions[it.of[0] as usize].id, rgb: main, size: size as f32, ring: it.at, idle: day.sessions[it.of[0] as usize].idle });
        }
    }
    l
}

/// 没有历史时，把一天花这么多（美元）当作平常
pub const USUAL: f64 = 50.0;

/// 黑洞大小：`usual` 是平常一天的花费。没花钱是 0.12，跟着花费匀速长，花到平常那么多是 0.5，之后越长越慢，2.5 倍时封顶 0.6
pub fn bulk(usd: f64, usual: f64) -> f32 {
    let x = (usd / usual.max(1e-6)).max(0.0);
    let more = 1.0 - (1.0 - ((x - 1.0) / 1.5).clamp(0.0, 1.0)).powi(2);
    (0.12 + 0.38 * x.min(1.0) + 0.10 * more) as f32
}

/// 正在跑的子代理，每个一颗行星；颜色看型号，大小看今天的花费。按编号排，次序不会乱跳
pub fn planets<'a>(day: &Day, all: impl Iterator<Item = (&'a u64, &'a Agent)>) -> Vec<Planet> {
    let one = |(id, a): (&u64, &Agent)| Planet {
        id: *id,
        star: day.sessions[a.sess as usize].id,
        rgb: if a.model == NONE { 0xb8c4d8 } else { DARK.tint(day.tint(a.model)) },
        size: 0.6 + 0.8 * if a.usd > 0.0 { power(a.usd) } else { 0.0 },
    };
    let mut v: Vec<Planet> = all.filter(|a| a.1.on).map(one).collect();
    v.sort_by_key(|p| p.id);
    v
}

/// 一次回复的分量：$0.01 约 0.1，$1 约 0.74，$5 以上是 1
pub fn power(usd: f64) -> f32 {
    ((1.0 + usd.max(0.0) / 0.01).ln() / 501f64.ln()).clamp(0.05, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::day::tests::H;
    use crate::scan::Event;

    fn day(n: u16, usd: impl Fn(u16) -> u64) -> Day {
        let mut d = Day::new((H as i64 + 9).div_euclid(24), 32_400, &[]);
        for i in 0..n {
            let s = d.session(100 + i as u64);
            (d.sessions[s as usize].born, d.sessions[s as usize].last) = (i as i64, 1000 - i as i64);
            d.add(&Event { id: (i as u64 + 1) << 16, hour: H, model: "claude-opus-5-6", flags: 0, t: [0, usd(i), 0, 0, 0] }, s);
        }
        d.paint();
        d
    }
    fn sum(l: &Look) -> f32 {
        l.rings.iter().map(|r| r.share).sum()
    }

    #[test]
    fn widths_have_a_floor_and_add_up() {
        for v in [vec![1000.0, 1.0, 0.0, 30.0], vec![0.0; 3], vec![5.0], vec![], vec![1.0; 60], vec![100.0, 2.1, 2.0, 1.9]] {
            let w = widths(&v);
            assert!(v.is_empty() || (w.iter().sum::<f64>() - 1.0).abs() < 1e-9, "{w:?}");
            assert!(w.iter().all(|x| *x >= LEAST.min(1.0 / v.len() as f64) - 1e-9), "{w:?}");
        }
    }

    #[test]
    fn at_most_ten_rings_newest_outside() {
        let d = day(10, |i| 1000 + i as u64);
        let l = look(&d);
        assert_eq!((l.items.len(), l.rings.len()), (10, 10));
        assert_eq!(l.items.last().unwrap().of, [0]); // last 最大的
        let mut d = day(14, |i| 1000 * (i as u64 + 1));
        d.sessions[0].run = 7;
        let l = look(&d);
        assert_eq!((l.items.len(), l.items[0].other, l.items[0].of.len()), (10, true, 5));
        // 在跑的再小也有自己的圈，而且在最外
        assert_eq!((l.items[9].of[0], l.stars.len(), l.stars[0].ring, l.stars[0].id), (0, 1, 9, 100));
        assert!((sum(&l) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn waiting_stars_yield_to_running_ones() {
        let mut d = day(13, |_| 1000);
        for s in &mut d.sessions {
            (s.run, s.idle) = (9, true);
        }
        d.sessions[12].idle = false;
        let l = look(&d);
        assert_eq!((l.stars.len(), l.stars.iter().filter(|s| !s.idle).map(|s| s.id).collect::<Vec<_>>()), (9, vec![112]));
    }

    #[test]
    fn running_rings_do_not_swap_on_every_reply() {
        let mut d = day(3, |_| 1000);
        (d.sessions[0].run, d.sessions[1].run) = (50, 60);
        let order = |d: &Day| look(d).items.iter().map(|i| i.of[0]).collect::<Vec<_>>();
        assert_eq!(order(&d), [2, 0, 1]);
        d.sessions[0].last = 99_999;
        assert_eq!(order(&d), [2, 0, 1]);
        d.sessions[1].run = 0;
        assert_eq!(order(&d), [2, 1, 0]);
    }

    #[test]
    fn second_model_is_a_joined_part() {
        let mut d = day(2, |_| 100_000);
        for (id, m, n) in [(50, "claude-sonnet-5-6", 100_000), (51, "claude-haiku-5-5", 10)] {
            d.add(&Event { id: id << 16, hour: H, model: m, flags: 0, t: [0, n, 0, 0, 0] }, 1);
        }
        let l = look(&d);
        assert_eq!(l.rings.iter().map(|r| r.joined).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!((&l.item[..], l.items[1].at), (&[0, 0, 1][..], 2));
        assert!((sum(&l) - 1.0).abs() < 1e-5 && l.rings[1].share < l.rings[0].share);
    }

    #[test]
    fn a_session_without_usage_still_has_a_place_for_its_star() {
        let mut d = day(0, |_| 0);
        let s = d.session(5);
        assert!(look(&d).rings.is_empty());
        d.sessions[s as usize].run = 1;
        let l = look(&d);
        assert_eq!((l.rings.len(), l.stars.len(), l.rings[0].share), (1, 1, 1.0));
    }

    #[test]
    fn the_hole_grows_with_the_day() {
        let b = |x: f64| bulk(x * 80.0, 80.0) as f64;
        for (x, want) in [(0.0, 0.12), (0.25, 0.215), (1.0, 0.5), (2.5, 0.6), (40.0, 0.6), (-1.0, 0.12)] {
            assert!((b(x) - want).abs() < 1e-6, "{x}: {}", b(x));
        }
        assert!((0..300).all(|i| b(i as f64 / 100.0) <= b((i + 1) as f64 / 100.0)));
        assert!((b(1.0) - b(0.999)).abs() < 1e-3 && (b(1.001) - b(1.0)).abs() < 1e-3);
        assert!(bulk(5.0, 0.0).is_finite());
    }

    #[test]
    fn running_agents_become_planets() {
        let d = day(2, |_| 1000);
        let a = |sess, model, usd, on| {
            let mut a = Agent::default();
            (a.sess, a.model, a.usd, a.on) = (sess, model, usd, on);
            a
        };
        let all = std::collections::HashMap::from([(9, a(1, 0, 3.0, true)), (4, a(0, NONE, 0.0, true)), (5, a(0, 0, 1.0, false))]);
        let p = planets(&d, all.iter());
        assert_eq!(p.iter().map(|p| (p.id, p.star)).collect::<Vec<_>>(), [(4, 100), (9, 101)]);
        assert!(p[0].size == 0.6 && p[1].size > 1.2 && p[1].rgb == DARK.tint((0, 0)));
    }

    #[test]
    fn shades_and_power() {
        let all: std::collections::HashSet<u32> = (0..7).map(|k| shade(0x338ced, k)).collect();
        assert_eq!((all.len(), shade(0x338ced, 0)), (7, 0x338ced));
        assert!(power(0.0) > 0.0 && power(0.01) < power(1.0) && power(1.0) < 0.8 && power(50.0) == 1.0);
    }
}

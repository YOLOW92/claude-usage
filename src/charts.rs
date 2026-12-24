//! 五种主图。每种图画完还交出一份"形状清单"：粒子按清单落位，鼠标按清单命中。

use crate::fx::Dot;
use crate::gfx::*;
use crate::lang::{en, tr};
use crate::view::{self, View};
use std::f64::consts::TAU;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Bars,
    River,
    Calendar,
    Clock,
    Flow,
}
pub const KINDS: [Kind; 5] = [Kind::Bars, Kind::River, Kind::Calendar, Kind::Clock, Kind::Flow];
pub fn kind_names() -> [&'static str; 5] {
    if en() { ["Bars", "River", "Calendar", "Clock", "Flow"] } else { ["柱状", "河流", "日历", "时钟", "流向"] }
}

/// 鼠标指着什么
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Hov {
    #[default]
    None,
    /// 第几个时间段
    Col(usize),
    /// 第几天
    Day(usize),
    /// 星期、钟点
    Cell(usize, usize),
    /// 钟点
    Hour(usize),
    /// 型号 slot、token 种类
    Band(usize, usize),
}

enum Geo {
    Rect(Box4),
    /// 竖条梯形：左边 x0 从 a0 到 b0，右边 x1 从 a1 到 b1
    Slice { x0: f64, x1: f64, a0: f64, a1: f64, b0: f64, b1: f64 },
    Sector { c: (f64, f64), r: (f64, f64), a: (f64, f64) },
}
struct Shape {
    geo: Geo,
    rgb: u32,
    weight: f64,
}

struct Band {
    slot: usize,
    kind: usize,
    y0: f64,
    y1: f64,
    h: f64,
    val: view::Val,
}

enum Body {
    /// 时间横轴：x、每格宽、上、下
    Time { x: f64, step: f64, top: f64, bottom: f64 },
    Calendar { at: Vec<(f32, f32)>, cell: f64 },
    Clock { left: (f64, f64), right: (f64, f64), hole: f64, r: f64 },
    Flow { bands: Vec<Band>, x0: f64, x1: f64 },
}

/// 画好的一张主图
pub struct Plot {
    pub kind: Kind,
    shapes: Vec<Shape>,
    body: Body,
    /// 河流的层边界，[型号][时间段]，从上到下
    edges: Vec<Vec<f64>>,
}

/// 种类：输入、输出、缓存写入、缓存读取
pub fn types() -> [&'static str; 4] {
    if en() { ["Input", "Output", "Cache write", "Cache read"] } else { ["输入", "输出", "缓存写入", "缓存读取"] }
}
fn typed<T: Copy + std::ops::Add<Output = T>>(t: &[T; 5]) -> [T; 4] {
    [t[0], t[1], t[2] + t[3], t[4]]
}

/// 横轴的日期标签：从最近一段往回隔着标，保证最右边总有；小时从 0 点起标
fn dates(cv: &Canvas, t: &Theme, v: &View, x: f64, step: f64, y: f64) {
    let n = v.buckets.len();
    let widest = v.buckets.iter().map(|b| cv.width(&b.short, 11.0, false)).fold(0.0, f64::max);
    let every = ((widest + 12.0) / step).ceil().max(1.0) as usize;
    for (i, b) in v.buckets.iter().enumerate() {
        if (if v.grain == 0 { i } else { n - 1 - i }) % every == 0 {
            cv.text(x + (i as f64 + 0.5) * step, y, &b.short, 11.0, false, t.ink2, Al::C);
        }
    }
}

impl Plot {
    /// 画在 [0,0,w,h] 里，底色由调用方铺好
    pub fn draw(kind: Kind, cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
        match kind {
            Kind::Bars => bars(cv, t, v, w, h, money),
            Kind::River => river(cv, t, v, w, h, money),
            Kind::Calendar => calendar(cv, t, v, w, h, money),
            Kind::Clock => clock(cv, t, v, w, h, money),
            Kind::Flow => flow(cv, t, v, w, h, money),
        }
    }

    /// 把 n 颗粒子按用量分到各个形状里；清单都按型号、时间排，所以换图时同一份用量飞向同一份用量
    pub fn dots(&self, n: usize, scale: f64) -> Vec<Dot> {
        let sum: f64 = self.shapes.iter().map(|s| s.weight).sum();
        if sum <= 0.0 {
            return Vec::new();
        }
        // 再小的一份也分到几颗，不至于凭空出现
        let least = sum * 0.0003;
        let total: f64 = self.shapes.iter().map(|s| s.weight.max(least)).sum();
        let mut out = Vec::with_capacity(n);
        let (mut k, mut upto) = (0, self.shapes[0].weight.max(least));
        let mut seed = 0x9e37_79b9u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f64 / u32::MAX as f64
        };
        for j in 0..n {
            let u = (j as f64 + 0.5) / n as f64 * total;
            while u > upto && k + 1 < self.shapes.len() {
                k += 1;
                upto += self.shapes[k].weight.max(least);
            }
            let (p, q) = (rnd(), rnd());
            let (x, y) = match &self.shapes[k].geo {
                Geo::Rect(r) => (r[0] + p * r[2], r[1] + q * r[3]),
                Geo::Slice { x0, x1, a0, a1, b0, b1 } => (mix(*x0, *x1, p), mix(mix(*a0, *a1, p), mix(*b0, *b1, p), q)),
                Geo::Sector { c, r, a } => {
                    let (d, g) = (mix(r.0 * r.0, r.1 * r.1, p).sqrt(), mix(a.0, a.1, q));
                    (c.0 + d * g.sin(), c.1 - d * g.cos())
                }
            };
            out.push(Dot { x: (x * scale) as f32, y: (y * scale) as f32, rgb: self.shapes[k].rgb });
        }
        out
    }

    /// 最近一段（最右边那根）里的若干点，给"新用量落下来"用
    pub fn newest(&self, n: usize, scale: f64) -> Vec<Dot> {
        let edge = |s: &Shape| match &s.geo {
            Geo::Rect(r) => r[0],
            Geo::Slice { x0, .. } => *x0,
            Geo::Sector { .. } => 0.0,
        };
        let last = self.shapes.iter().map(edge).fold(f64::MIN, f64::max);
        let pick = Plot {
            kind: self.kind,
            shapes: self
                .shapes
                .iter()
                .filter(|s| edge(s) >= last - 0.5)
                .map(|s| Shape {
                    geo: match s.geo {
                        Geo::Rect(r) => Geo::Rect(r),
                        Geo::Slice { x0, x1, a0, a1, b0, b1 } => Geo::Slice { x0, x1, a0, a1, b0, b1 },
                        Geo::Sector { c, r, a } => Geo::Sector { c, r, a },
                    },
                    rgb: s.rgb,
                    weight: s.weight,
                })
                .collect(),
            body: Body::Flow { bands: Vec::new(), x0: 0.0, x1: 0.0 },
            edges: Vec::new(),
        };
        pick.dots(n, scale)
    }

    pub fn at(&self, v: &View, x: f64, y: f64) -> Hov {
        match &self.body {
            Body::Time { x: x0, step, top, bottom } => {
                let i = (x - x0) / step;
                if i >= 0.0 && (i as usize) < v.buckets.len() && y >= top - 10.0 && y < bottom + 26.0 {
                    return Hov::Col(i as usize);
                }
            }
            Body::Calendar { at, cell } => {
                let hit = |p: &(f32, f32)| within(&[p.0 as f64, p.1 as f64, *cell, *cell], x, y);
                return at.iter().position(hit).map_or(Hov::None, Hov::Day);
            }
            Body::Clock { left, right, hole, r } => {
                let polar = |c: &(f64, f64)| ((x - c.0).hypot(y - c.1), (x - c.0).atan2(c.1 - y).rem_euclid(TAU));
                let (d, a) = polar(left);
                if d >= *hole && d < *r {
                    return Hov::Hour(((a / TAU * 24.0) as usize).min(23));
                }
                let (d, a) = polar(right);
                if d >= *hole && d < *r {
                    return Hov::Cell((((d - hole) / (r - hole) * 7.0) as usize).min(6), ((a / TAU * 24.0) as usize).min(23));
                }
            }
            Body::Flow { bands, x0, x1 } => {
                let p = (x - x0) / (x1 - x0);
                if (0.0..=1.0).contains(&p) {
                    // 后画的在上面，先命中
                    for b in bands.iter().rev() {
                        let top = mix(b.y0, b.y1, bezier(p));
                        if y >= top && y < top + b.h.max(2.0) {
                            return Hov::Band(b.slot, b.kind);
                        }
                    }
                }
            }
        }
        Hov::None
    }

    /// 高亮占的位置：前四个数是矩形，换一格时逐帧滑过去
    pub fn light(&self, v: &View, h: Hov) -> Option<Box4> {
        Some(match (&self.body, h) {
            (Body::Time { x, step, top, bottom }, Hov::Col(i)) => {
                if self.kind == Kind::River {
                    [x + (i as f64 + 0.5) * step - 6.0, top - 8.0, 12.0, bottom - top + 14.0]
                } else {
                    [(x + i as f64 * step).round(), top - 8.0, step.round().max(1.0), bottom - top + 8.0]
                }
            }
            (Body::Calendar { at, cell }, Hov::Day(i)) => {
                let p = at.get(i)?;
                [p.0 as f64 - 3.0, p.1 as f64 - 3.0, cell + 6.0, cell + 6.0]
            }
            (Body::Clock { left, r, .. }, Hov::Hour(_)) => [left.0 - r - 3.0, left.1 - r - 3.0, 2.0 * r + 6.0, 2.0 * r + 6.0],
            (Body::Clock { right, r, .. }, Hov::Cell(..)) => [right.0 - r - 3.0, right.1 - r - 3.0, 2.0 * r + 6.0, 2.0 * r + 6.0],
            (Body::Flow { bands, x0, x1 }, Hov::Band(..)) => {
                let top = bands.iter().map(|b| b.y0.min(b.y1)).fold(f64::MAX, f64::min);
                let end = bands.iter().map(|b| b.y0.max(b.y1) + b.h).fold(0.0, f64::max);
                [*x0, top - 2.0, x1 - x0, end - top + 4.0]
            }
            _ => return None,
        })
        .filter(|_| !v.buckets.is_empty())
    }

    /// 高亮能不能从旧位置滑到新位置
    pub fn slides(&self) -> bool {
        matches!(self.kind, Kind::Bars | Kind::River | Kind::Calendar)
    }

    pub fn draw_light(&self, cv: &Canvas, t: &Theme, v: &View, h: Hov, r: Box4) {
        match (&self.body, h) {
            (Body::Time { x, step, .. }, Hov::Col(_)) if self.kind == Kind::River => {
                // 光标线上的圆点沿着各层边界滑动
                let cx = r[0] + 6.0;
                cv.rect(cx.round(), r[1], 1.0, r[3], t.ink2);
                let p = ((cx - x) / step - 0.5).clamp(0.0, (v.buckets.len() - 1) as f64);
                let (i, f) = (p as usize, p.fract());
                for (k, e) in self.edges.iter().enumerate() {
                    let j = (i + 1).min(e.len() - 1);
                    let next = self.edges.get(k + 1);
                    if k > 0 && next.is_none() || next.is_some_and(|n| n[i] - e[i] < 1.0) {
                        continue;
                    }
                    let y = mix(e[i], e[j], bezier(f));
                    cv.round(cx - 4.0, y - 4.0, 8.0, 8.0, 4.0, t.card, 1.0);
                    let s = v.order.iter().rev().nth(k).and_then(|&s| v.series.get(s));
                    cv.round(cx - 3.0, y - 3.0, 6.0, 6.0, 3.0, s.map_or(t.ink, |s| t.tint(s.tint)), 1.0);
                }
            }
            (Body::Time { .. }, _) => {
                cv.path(r[0], r[1], r[2], r[3], [4.0; 4]);
                cv.fill(t.ink, 0.09);
            }
            (Body::Calendar { .. }, _) => {
                cv.path(r[0] + 1.5, r[1] + 1.5, r[2] - 3.0, r[3] - 3.0, [4.0; 4]);
                cv.stroke(t.ink, 1.0, 1.5);
            }
            (Body::Clock { left, hole, r, .. }, Hov::Hour(k)) => {
                cv.sector(*left, (*hole, *r), slice(k));
                cv.fill(t.ink, 0.10);
            }
            (Body::Clock { right, hole, r, .. }, Hov::Cell(d, k)) => {
                let w = (r - hole) / 7.0;
                cv.sector(*right, (hole + d as f64 * w, hole + (d + 1) as f64 * w - 1.0), slice(k));
                cv.stroke(t.ink, 1.0, 1.5);
            }
            (Body::Flow { bands, x0, x1 }, Hov::Band(s, k)) => {
                if let Some(b) = bands.iter().find(|b| b.slot == s && b.kind == k) {
                    ribbon(cv, b, *x0, *x1);
                    cv.fill(v.series.get(s).map_or(t.ink, |s| t.tint(s.tint)), 0.75);
                }
            }
            _ => {}
        }
    }

    /// 提示框内容：标题、各行、[靠右放的左边, 靠左放的右边, 竖直中心]
    #[allow(clippy::type_complexity)]
    pub fn tip(&self, t: &Theme, v: &View, h: Hov, money: bool) -> Option<(String, Vec<(Option<u32>, String, String)>, [f64; 3])> {
        let r = self.light(v, h)?;
        let two = |q: &view::Val| {
            let other = if money { (tr("token", "Tokens"), view::tok(q.tok as f64)) } else { (tr("金额", "Cost"), view::usd(q.usd)) };
            [(None, tr("合计", "Total").to_string(), view::val(q.get(money), money)), (None, other.0.to_string(), other.1)]
        };
        let beside = [r[0] + r[2] + 6.0, r[0] - 6.0, r[1] + r[3] * 0.45];
        Some(match (&self.body, h) {
            (_, Hov::Col(i)) => {
                let b = v.buckets.get(i)?;
                let mut rows = Vec::new();
                for &s in v.order.iter().rev() {
                    let q = b.by_slot[s].get(money);
                    if q > 0.0 {
                        rows.push((Some(t.tint(v.series[s].tint)), v.series[s].name.clone(), view::val(q, money)));
                    }
                }
                rows.extend(two(&b.sum));
                (b.long.clone(), rows, beside)
            }
            (_, Hov::Day(i)) => {
                let d = v.days.get(i)?;
                let mut rows = two(&d.sum).to_vec();
                if let (true, Some(s)) = (d.sum.tok > 0, v.series.get(d.top)) {
                    rows.push((Some(t.tint(s.tint)), tr("用得最多", "Most used").into(), s.name.clone()));
                }
                (format!("{} {}", view::date(d.day), view::week_name(view::weekday(d.day))), rows, beside)
            }
            (Body::Clock { left, right, hole, r }, _) => {
                let (c, k, d, title, q) = match h {
                    Hov::Hour(k) => {
                        let mut q = view::Val::default();
                        v.heat.iter().for_each(|row| q.add(row[k]));
                        (left, k, *r * 0.7, format!("{k}:00–{}:00", k + 1), q)
                    }
                    Hov::Cell(d, k) => {
                        let at = hole + (d as f64 + 0.5) / 7.0 * (r - hole);
                        (right, k, at, format!("{} {k}:00–{}:00", view::week_name(d), k + 1), v.heat[d][k])
                    }
                    _ => return None,
                };
                let a = (k as f64 + 0.5) / 24.0 * TAU;
                let (x, y) = (c.0 + d * a.sin(), c.1 - d * a.cos());
                (title, two(&q).to_vec(), [x + 16.0, x - 16.0, y])
            }
            (Body::Flow { bands, x0, x1 }, Hov::Band(s, k)) => {
                let b = bands.iter().find(|b| b.slot == s && b.kind == k)?;
                let m = v.series.get(s)?;
                let mut rows = two(&b.val).to_vec();
                rows[0].1 = if money { tr("金额", "Cost") } else { tr("token", "Tokens") }.into();
                let all = m.val.get(money);
                rows.push((None, tr("占该型号", "Of this model").into(), format!("{:.1}%", if all > 0.0 { b.val.get(money) / all * 100.0 } else { 0.0 })));
                if let Some(p) = m.price {
                    let writes = p[2] > 0.0;
                    let p = p.map(crate::price::unit);
                    rows.push((None, tr("每百万", "Per million").into(), [p[0].clone(), p[1].clone(), if writes { format!("{} / {}", p[2], p[3]) } else { "—".into() }, p[4].clone()][k].clone()));
                }
                let x = mix(*x0, *x1, 0.5);
                (format!("{} · {}", m.name, types()[k]), rows, [x + 14.0, x - 14.0, (b.y0 + b.y1 + b.h) / 2.0])
            }
            _ => return None,
        })
    }
}

/// 三次贝塞尔（控制点在中间、水平进出）在横向进度 p 处的纵向进度，和 Canvas::flow 画的是同一条线
fn bezier(p: f64) -> f64 {
    // x(s) = 1.5 s(1-s)² + 1.5 s²(1-s) + s³，y(s) = 3s² − 2s³；牛顿两步足够
    let mut s = p;
    for _ in 0..3 {
        let x = 1.5 * s * (1.0 - s) + s * s * s;
        let d = 1.5 - 3.0 * s + 3.0 * s * s;
        s = (s - (x - p) / d).clamp(0.0, 1.0);
    }
    s * s * (3.0 - 2.0 * s)
}

fn slice(k: usize) -> (f64, f64) {
    let q = TAU / 24.0;
    (k as f64 * q + 0.008, (k + 1) as f64 * q - 0.008)
}

fn nothing(cv: &Canvas, t: &Theme, w: f64, h: f64, s: &str) {
    cv.text(w / 2.0, h / 2.0, s, 12.0, false, t.ink2, Al::C);
}

// ---------- 柱状 ----------

fn bars(cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
    let n = v.buckets.len();
    let max = v.buckets.iter().map(|b| b.sum.get(money)).fold(0.0, f64::max);
    let st = view::step(max);
    let ticks = (max / st).ceil().max(1.0);
    let lab: Vec<String> = (0..=ticks as usize).map(|i| view::axis(i as f64 * st, money)).collect();
    let x = lab.iter().map(|s| cv.width(s, 11.0, false)).fold(0.0, f64::max).ceil() + 26.0;
    let (top, bottom) = (24.0, (h - 28.0).floor());
    let (pw, ph) = (w - x - 16.0, bottom - top);
    for (i, s) in lab.iter().enumerate() {
        let y = bottom - i as f64 / ticks * ph;
        cv.hline(x, x + pw, y, if i == 0 { t.base } else { t.grid });
        cv.text(x - 10.0, y, s, 11.0, false, t.ink2, Al::R);
    }
    let step = pw / n.max(1) as f64;
    dates(cv, t, v, x, step, bottom + 15.0);
    let bw = (step * 0.68).clamp(1.0, 26.0).round();
    let mut shapes = Vec::new();
    let px = |f: f64| f / (ticks * st) * ph;
    // 不到大半个像素的段不画，数值在提示框和表里；否则会变成柱顶上漂着的细线
    let seen = |q: f64| px(q) >= 0.75;
    for (k, &s) in v.order.iter().enumerate() {
        let rgb = t.tint(v.series[s].tint);
        for (i, b) in v.buckets.iter().enumerate() {
            let q = b.by_slot[s].get(money);
            if !seen(q) {
                continue;
            }
            let under: f64 = v.order[..k].iter().map(|&j| b.by_slot[j].get(money)).sum();
            let last = v.order[k + 1..].iter().all(|&j| !seen(b.by_slot[j].get(money)));
            let y1 = (bottom - px(under)).round() - if seen(under) && bw >= 4.0 { 2.0 } else { 0.0 };
            let y0 = (bottom - px(under + q)).round().min(y1 - 1.0);
            let x = (x + (i as f64 + 0.5) * step - bw / 2.0).round();
            let r = if last { (bw / 3.0).min(4.0) } else { 0.0 };
            cv.path(x, y0, bw, y1 - y0, [r, r, 0.0, 0.0]);
            cv.fill(rgb, 1.0);
            shapes.push(Shape { geo: Geo::Rect([x, y0, bw, y1 - y0]), rgb, weight: q });
        }
    }
    if max > 0.0 {
        // 已经过完的时间段的平均线
        let done = if v.buckets[n - 1].to >= v.today { &v.buckets[..n - 1] } else { &v.buckets[..] };
        let used = done.iter().filter(|b| b.sum.tok > 0).count();
        if v.grain > 0 && used >= 3 {
            let avg = done.iter().map(|b| b.sum.get(money)).sum::<f64>() / used as f64;
            let y = (bottom - px(avg)).round();
            let mut dx = x;
            while dx < x + pw {
                cv.rect(dx, y, 6.0f64.min(x + pw - dx), 1.0, t.ink2);
                dx += 10.0;
            }
            let g = (v.grain as usize).min(5);
            let per = if en() { ["", "day", "week", "month", "quarter", "year"][g] } else { ["", "天", "周", "月", "季", "年"][g] };
            let avg = view::val(avg, money);
            let s = if en() { format!("Average active {per} {avg}") } else { format!("有用量的{per}平均 {avg}") };
            // 默认在左端；最高的柱子也在左边、两个字会碰上时换到右端
            let tw = cv.width(&s, 11.0, false);
            let peak = v.buckets.iter().position(|b| b.sum.get(money) == max).map_or(0.0, |i| x + (i as f64 + 0.5) * step);
            let lx = if peak < x + tw + 50.0 && bottom - px(max) > y - 34.0 { x + pw - tw - 6.0 } else { x + 6.0 };
            cv.round(lx - 4.0, y - 18.0, tw + 8.0, 16.0, 4.0, t.card, 0.82);
            cv.text(lx, y - 10.0, &s, 11.0, false, t.ink2, Al::L);
        }
        if let Some(i) = v.buckets.iter().position(|b| b.sum.get(money) == max) {
            let s = view::val(max, money);
            let hw = cv.width(&s, 12.0, true) / 2.0;
            cv.text((x + (i as f64 + 0.5) * step).clamp(x + hw, x + pw - hw), bottom - px(max) - 11.0, &s, 12.0, true, t.ink, Al::C);
        }
    } else {
        nothing(cv, t, w, h, tr("这段时间没有用量", "No usage in this period"));
    }
    Plot { kind: Kind::Bars, shapes, body: Body::Time { x, step, top, bottom }, edges: Vec::new() }
}

// ---------- 河流 ----------

fn river(cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
    let n = v.buckets.len();
    let (x, top, bottom) = (16.0, 14.0, (h - 28.0).floor());
    let step = (w - 32.0) / n.max(1) as f64;
    let max = v.buckets.iter().map(|b| b.sum.get(money)).fold(0.0, f64::max);
    dates(cv, t, v, x, step, bottom + 15.0);
    let mut shapes = Vec::new();
    let mut edges: Vec<Vec<f64>> = Vec::new();
    if max <= 0.0 {
        nothing(cv, t, w, h, tr("这段时间没有用量", "No usage in this period"));
    } else {
        let (mid, k) = ((top + bottom) / 2.0, (bottom - top) / max);
        cv.hline(x, w - 16.0, mid, t.grid);
        // 从中线向两边对称铺开；上面的层先画
        let mut y: Vec<f64> = v.buckets.iter().map(|b| mid - b.sum.get(money) * k / 2.0).collect();
        edges.push(y.clone());
        let cx = |i: usize| x + (i as f64 + 0.5) * step;
        for &s in v.order.iter().rev() {
            let next: Vec<f64> = y.iter().zip(&v.buckets).map(|(y, b)| y + b.by_slot[s].get(money) * k).collect();
            let rgb = t.tint(v.series[s].tint);
            cv.begin(x, y[0]);
            cv.line(cx(0), y[0]);
            for i in 1..n {
                cv.flow(cx(i - 1), y[i - 1], cx(i), y[i]);
            }
            cv.line(w - 16.0, y[n - 1]);
            cv.line(w - 16.0, next[n - 1]);
            cv.line(cx(n - 1), next[n - 1]);
            for i in (1..n).rev() {
                cv.flow(cx(i), next[i], cx(i - 1), next[i - 1]);
            }
            cv.line(x, next[0]);
            cv.close();
            cv.fill(rgb, 0.92);
            // 层与层之间一条底色细线
            cv.begin(x, next[0]);
            cv.line(cx(0), next[0]);
            for i in 1..n {
                cv.flow(cx(i - 1), next[i - 1], cx(i), next[i]);
            }
            cv.line(w - 16.0, next[n - 1]);
            cv.stroke(t.card, 1.0, 1.0);
            let mut slice = |x0: f64, x1: f64, a: (f64, f64), b: (f64, f64)| {
                let weight = ((b.0 - a.0) + (b.1 - a.1)) / 2.0 * (x1 - x0);
                if weight > 0.0 {
                    shapes.push(Shape { geo: Geo::Slice { x0, x1, a0: a.0, a1: a.1, b0: b.0, b1: b.1 }, rgb, weight });
                }
            };
            slice(x, cx(0), (y[0], y[0]), (next[0], next[0]));
            for i in 1..n {
                for q in 0..3 {
                    let (p0, p1) = (q as f64 / 3.0, (q + 1) as f64 / 3.0);
                    let at = |e: &[f64], p: f64| mix(e[i - 1], e[i], bezier(p));
                    slice(mix(cx(i - 1), cx(i), p0), mix(cx(i - 1), cx(i), p1), (at(&y, p0), at(&y, p1)), (at(&next, p0), at(&next, p1)));
                }
            }
            slice(cx(n - 1), w - 16.0, (y[n - 1], y[n - 1]), (next[n - 1], next[n - 1]));
            y = next;
            edges.push(y.clone());
        }
    }
    Plot { kind: Kind::River, shapes, body: Body::Time { x, step, top, bottom }, edges }
}

// ---------- 日历 ----------

fn calendar(cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
    let monday = |d: i64| d - view::weekday(d) as i64;
    let (mut first, last) = (v.days.first().map_or(0, |d| d.day), v.days.last().map_or(0, |d| d.day));
    // 历史还短时格子按高度放大，只留放得下的几周，不摆一大片空格
    let tall = ((h - 12.0 - 20.0 - 4.0) / 7.0).min(30.0).floor();
    let weeks = ((w - 32.0 - 52.0) / tall).floor() as i64;
    let used = v.days.iter().find(|d| d.sum.tok > 0).map_or(last, |d| d.day);
    if last - first <= 371 && monday(last) - monday(used) < weeks * 7 {
        first = first.max(monday(last) - (weeks - 1) * 7);
    }
    let skip = v.days.first().map_or(0, |d| first - d.day) as usize;
    // 一年以内是连续的一条；更长就每个自然年一块，自动排成最合适的行列
    let year = |d: i64| crate::scan::civil(d).0;
    let start = |y: i64| crate::scan::days_from_civil(y, 1, 1);
    let blocks: Vec<(i64, i64)> = if last - first <= 371 {
        vec![(first, last)]
    } else {
        (year(first)..=year(last)).map(|y| (start(y), start(y + 1) - 1)).collect()
    };
    let many = blocks.len() > 1;
    let (left, head) = if many { (6.0, 16.0) } else { (44.0, 20.0) };
    let area = (w - 32.0, h - 12.0);
    // 一块有多少周宽；单块时按实际周数，多块时按整年
    let across = if many { 53.6 } else { ((monday(last) - monday(first)) / 7) as f64 + 1.0 };
    let (mut cols, mut cell) = (1, 0.0);
    for c in 1..=blocks.len() {
        let rows = blocks.len().div_ceil(c);
        let s = ((area.0 / c as f64 - left - 8.0) / across).min((area.1 / rows as f64 - head - 4.0) / 7.0);
        if s > cell {
            (cols, cell) = (c, s);
        }
    }
    let cell = if cell >= 4.0 { cell.floor().min(30.0) } else { cell.max(0.5) };
    let gap = if cell >= 9.0 { 2.0 } else if cell >= 4.0 { 1.0 } else { 0.0 };
    let rows = blocks.len().div_ceil(cols);
    let (bw, bh) = (left + across * cell + 8.0, head + 7.0 * cell + 4.0);
    let (ox, oy) = (16.0 + (area.0 - bw * cols as f64).max(0.0) / 2.0, 4.0 + (area.1 - bh * rows as f64).max(0.0) / 2.0);
    let max = v.days.iter().map(|d| d.sum.get(money)).fold(0.0, f64::max);
    // 没画出来的日子也占一个位置，下标才和 v.days 对得上
    let mut at = vec![(-1e6f32, 0f32); skip];
    at.reserve_exact(v.days.len() - skip);
    let mut shapes = Vec::new();
    let mut today = None;
    for (i, &(from, to)) in blocks.iter().enumerate() {
        let (bx, by) = (ox + (i % cols) as f64 * bw + left, oy + (i / cols) as f64 * bh + head);
        let base = monday(from);
        if many {
            cv.text(bx, by - 8.0, &year(from).to_string(), 12.0, true, t.ink2, Al::L);
        } else {
            for r in [0usize, 2, 4, 6] {
                let s = view::week_name(r);
                cv.text(bx - 8.0, by + (r as f64 + 0.5) * cell - 1.0, s, 11.0, false, t.ink2, Al::R);
            }
        }
        for d in &v.days[skip + (from.max(first) - first) as usize..=skip + (to.min(last) - first) as usize] {
            let col = (monday(d.day) - base) / 7;
            let (x, y) = (bx + col as f64 * cell, by + view::weekday(d.day) as f64 * cell);
            at.push((x as f32, y as f32));
            let (_, m, dd) = crate::scan::civil(d.day);
            if !many && dd <= 7 && view::weekday(d.day) == 0 && x + 30.0 < w {
                cv.text(x, by - 9.0, &view::month_name(m), 11.0, false, t.ink2, Al::L);
            }
            let q = d.sum.get(money);
            // 用量跨度大，开平方后再分级，小的日子也看得出差别
            let lv = if max > 0.0 { (q / max).sqrt() } else { 0.0 };
            let rgb = if q > 0.0 { t.heat[((lv * 7.0) as usize).min(6)] } else { t.grid };
            let s = cell - gap;
            if cell >= 6.0 {
                cv.round(x, y, s, s, (s / 5.0).min(3.0), rgb, if q > 0.0 { 1.0 } else { 0.5 });
            } else {
                cv.src(rgb, if q > 0.0 { 1.0 } else { 0.5 });
                unsafe {
                    crate::ffi::cairo_rectangle(cv.cr, x, y, s, s);
                    crate::ffi::cairo_fill(cv.cr);
                }
            }
            if q > 0.0 {
                shapes.push(Shape { geo: Geo::Rect([x, y, s, s]), rgb, weight: lv });
            }
            if d.day == last {
                today = Some((x, y, s));
            }
        }
    }
    if let (Some((x, y, s)), true) = (today, cell >= 9.0) {
        cv.path(x - 0.5, y - 0.5, s + 1.0, s + 1.0, [3.0; 4]);
        cv.stroke(t.ink2, 1.0, 1.0);
    }
    Plot { kind: Kind::Calendar, shapes, body: Body::Calendar { at, cell }, edges: Vec::new() }
}

// ---------- 时钟 ----------

fn clock(cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
    let r = ((h - 44.0) / 2.0).min(w / 5.2).max(20.0).floor();
    let hole = (r * 0.26).round();
    let cy = (h / 2.0).round();
    let (left, right) = ((16.0 + 24.0 + r, cy), (w - 16.0 - 24.0 - r, cy));
    let mut hours = [0.0; 24];
    let mut most = (0.0, 0, 0);
    for (d, row) in v.heat.iter().enumerate() {
        for (k, c) in row.iter().enumerate() {
            let q = c.get(money);
            hours[k] += q;
            if q > most.0 {
                most = (q, d, k);
            }
        }
    }
    let (sum, top) = (hours.iter().sum::<f64>(), hours.iter().copied().fold(0.0, f64::max));
    let mut shapes = Vec::new();
    if sum <= 0.0 {
        nothing(cv, t, w, h, tr("这段时间没有逐小时的记录", "No hourly data for this period"));
        return Plot { kind: Kind::Clock, shapes, body: Body::Clock { left, right, hole, r }, edges: Vec::new() };
    }
    for c in [left, right] {
        for (k, a) in [(0, 0.0), (6, 0.25), (12, 0.5), (18, 0.75)] {
            let a: f64 = a * TAU;
            cv.text(c.0 + (r + 12.0) * a.sin(), c.1 - (r + 11.0) * a.cos(), &k.to_string(), 11.0, false, t.ink2, Al::C);
        }
    }
    // 左：花瓣长短是用量（面积成比例）
    for (k, q) in hours.iter().enumerate() {
        cv.sector(left, (hole, r), slice(k));
        cv.fill(t.grid, 0.45);
        let f = q / top;
        let out = (hole * hole + f * (r * r - hole * hole)).sqrt();
        if f > 0.0 {
            let rgb = t.heat[((f * 7.0) as usize).min(6)];
            cv.sector(left, (hole, out), slice(k));
            cv.fill(rgb, 1.0);
            shapes.push(Shape { geo: Geo::Sector { c: left, r: (hole, out), a: slice(k) }, rgb, weight: *q });
        }
    }
    // 右：七圈是周一到周日，由内向外
    let ring = (r - hole) / 7.0;
    for (d, row) in v.heat.iter().enumerate() {
        for (k, c) in row.iter().enumerate() {
            let q = c.get(money);
            let rr = (hole + d as f64 * ring, hole + (d + 1) as f64 * ring - 1.0);
            cv.sector(right, rr, slice(k));
            let rgb = if q > 0.0 { t.heat[((q / most.0 * 7.0) as usize).min(6)] } else { t.grid };
            cv.fill(rgb, if q > 0.0 { 1.0 } else { 0.45 });
            if q > 0.0 {
                shapes.push(Shape { geo: Geo::Sector { c: right, r: rr, a: slice(k) }, rgb, weight: q });
            }
        }
    }
    cv.text(left.0, cy, "24h", 12.0, true, t.ink2, Al::C);
    cv.text(right.0, cy, tr("周", "Wk"), 12.0, true, t.ink2, Al::C);
    // 中间：读出来的结论
    let (cx, room) = (w / 2.0, right.0 - left.0 - 2.0 * r - 60.0);
    let busy = (0..24).max_by(|a, b| hours[*a].total_cmp(&hours[*b])).unwrap_or(0);
    let night: f64 = hours[..6].iter().sum::<f64>() / sum * 100.0;
    let says = [
        (tr("最忙的钟点", "Busiest hour"), format!("{busy}:00–{}:00", busy + 1)),
        (tr("最忙的一格", "Busiest slot"), format!("{} {}:00", view::week_name(most.1), most.2)),
        (tr("0–6 点占", "From 0:00 to 6:00"), format!("{night:.0}%")),
    ];
    if room >= 90.0 {
        for (i, (a, b)) in says.iter().enumerate() {
            let y = cy + (i as f64 - 1.0) * 56.0;
            cv.text(cx, y - 11.0, a, 12.0, false, t.ink2, Al::C);
            cv.text(cx, y + 9.0, b, 14.0, true, t.ink, Al::C);
        }
        cv.text(cx, h - 12.0, &crate::trf!("右圈由内到外：周一到周日 · 按 {} 天逐小时记录", "Right dial, inside out: Mon to Sun · {} days of hourly data", v.heat_days), 11.0, false, t.ink2, Al::C);
    }
    Plot { kind: Kind::Clock, shapes, body: Body::Clock { left, right, hole, r }, edges: Vec::new() }
}

// ---------- 流向 ----------

fn ribbon(cv: &Canvas, b: &Band, x0: f64, x1: f64) {
    cv.begin(x0, b.y0);
    cv.flow(x0, b.y0, x1, b.y1);
    cv.line(x1, b.y1 + b.h);
    cv.flow(x1, b.y1 + b.h, x0, b.y0 + b.h);
    cv.close();
}

fn flow(cv: &Canvas, t: &Theme, v: &View, w: f64, h: f64, money: bool) -> Plot {
    let part = |s: &view::Series| -> [f64; 4] {
        if money { typed(&s.usd) } else { typed(&s.t.map(|n| n as f64)) }
    };
    let total = v.total.get(money);
    let (x0, x1) = (150.0, w - 170.0);
    let (top, bottom) = (14.0, h - 14.0);
    let mut shapes = Vec::new();
    let mut bands = Vec::new();
    if total <= 0.0 {
        nothing(cv, t, w, h, tr("这段时间没有用量", "No usage in this period"));
        return Plot { kind: Kind::Flow, shapes, body: Body::Flow { bands, x0, x1 }, edges: Vec::new() };
    }
    let rows: Vec<&view::Series> = v.series.iter().filter(|s| s.val.get(money) > 0.0).collect();
    let kinds: [f64; 4] = std::array::from_fn(|k| rows.iter().map(|s| part(s)[k]).sum());
    // 每项至少占一行字的高度，其余高度全给带子；两边共用一个比例，带子才等宽
    let span = bottom - top;
    let left: Vec<f64> = rows.iter().map(|s| s.val.get(money)).collect();
    let height = |vals: &[f64], u: f64| vals.iter().map(|q| (q * u + 4.0).max(15.0)).sum::<f64>();
    let (mut lo, mut hi) = (0.0, span / total);
    for _ in 0..40 {
        let u = (lo + hi) / 2.0;
        if height(&left, u).max(height(&kinds, u)) <= span { lo = u } else { hi = u }
    }
    let unit = lo;
    let place = |vals: &[f64]| -> Vec<(f64, f64)> {
        let air = (span - height(vals, unit)).max(0.0) / vals.len() as f64;
        let mut y = top;
        vals.iter()
            .map(|q| {
                let hh = (q * unit + 4.0).max(15.0) + air;
                y += hh;
                (y - hh, hh)
            })
            .collect()
    };
    let (lhs, rhs) = (place(&left), place(&kinds));
    let mut into: Vec<f64> = rhs.iter().zip(&kinds).map(|(r, q)| r.0 + (r.1 - q * unit) / 2.0).collect();
    let share = |q: f64| {
        let p = q / total * 100.0;
        if p > 0.0 && p < 0.1 { "<0.1%".to_string() } else { format!("{p:.1}%") }
    };
    for (s, (y, hh)) in rows.iter().zip(&lhs) {
        let rgb = t.tint(s.tint);
        let own = s.val.get(money) * unit;
        let mut from = y + (hh - own) / 2.0;
        cv.round(x0 - 10.0, from, 7.0, own.max(2.0), 2.0, rgb, 1.0);
        let my = from + own / 2.0;
        cv.text(x0 - 18.0, my, &format!("{}  {}", cv.fit(&s.name, 12.0, false, 78.0), share(s.val.get(money))), 12.0, false, t.ink, Al::R);
        for (k, q) in part(s).iter().enumerate() {
            let hh = q * unit;
            let val = view::Val { tok: typed(&s.t)[k], usd: typed(&s.usd)[k] };
            let b = Band { slot: s.slot, kind: k, y0: from, y1: into[k], h: hh, val };
            if hh >= 0.3 {
                ribbon(cv, &b, x0, x1);
                cv.fill(rgb, 0.45);
                for i in 0..12 {
                    let (p0, p1) = (i as f64 / 12.0, (i + 1) as f64 / 12.0);
                    let (a0, a1) = (mix(b.y0, b.y1, bezier(p0)), mix(b.y0, b.y1, bezier(p1)));
                    let geo = Geo::Slice { x0: mix(x0, x1, p0), x1: mix(x0, x1, p1), a0, a1, b0: a0 + hh, b1: a1 + hh };
                    shapes.push(Shape { geo, rgb, weight: *q });
                }
                bands.push(b);
            }
            from += hh;
            into[k] += hh;
        }
    }
    for (k, q) in kinds.iter().enumerate() {
        let hh = q * unit;
        let y = into[k] - hh;
        cv.round(x1 + 3.0, y, 7.0, hh.max(2.0), 2.0, t.ink2, 1.0);
        cv.text(x1 + 18.0, y + hh / 2.0, &format!("{}  {}", types()[k], view::val(*q, money)), 12.0, false, t.ink, Al::L);
    }
    Plot { kind: Kind::Flow, shapes, body: Body::Flow { bands, x0, x1 }, edges: Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bezier_matches_curve() {
        assert!(bezier(0.0).abs() < 1e-9 && (bezier(1.0) - 1.0).abs() < 1e-9 && (bezier(0.5) - 0.5).abs() < 1e-9);
        for i in 0..=100 {
            let s = i as f64 / 100.0;
            // Canvas::flow 的控制点：x = 0, ½, ½, 1；y = 0, 0, 1, 1
            let x = 1.5 * s * (1.0 - s) * (1.0 - s) + 1.5 * s * s * (1.0 - s) + s * s * s;
            let y = 3.0 * s * s * (1.0 - s) + s * s * s;
            assert!((bezier(x) - y).abs() < 1e-3, "{s}");
        }
    }

    #[test]
    fn dots_follow_weight() {
        let rect = |x: f64, weight: f64, rgb: u32| Shape { geo: Geo::Rect([x, 0.0, 10.0, 10.0]), rgb, weight };
        let p = Plot {
            kind: Kind::Bars,
            shapes: vec![rect(0.0, 3.0, 1), rect(100.0, 1.0, 2), rect(200.0, 0.0, 3)],
            body: Body::Time { x: 0.0, step: 1.0, top: 0.0, bottom: 1.0 },
            edges: Vec::new(),
        };
        let d = p.dots(10_000, 2.0);
        let count = |c: u32| d.iter().filter(|q| q.rgb == c).count();
        assert_eq!(d.len(), 10_000);
        assert!((7400..7600).contains(&count(1)) && (2400..2600).contains(&count(2)) && count(3) >= 1);
        assert!(d.iter().filter(|q| q.rgb == 2).all(|q| q.x >= 200.0 && q.x <= 220.0 && q.y <= 20.0));
    }
}

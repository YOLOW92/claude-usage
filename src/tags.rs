//! 带子上的小字："118 t/s"，沿着带子的方向，跟着它走。
//!
//! 字先按两倍大小排好存成图（描边一层、字一层），数字变了才重拼；每帧只把拼好的一小张图转个角度贴上去，
//! 双线性取样，所以位置可以是小数，不会一格一格地跳，也不用每帧按新角度重新做字形。
//! 拼和贴都直接算像素：让 cairo 做同样的事要慢三四倍。

use crate::ffi::*;
use crate::gfx::*;
use crate::hole::Band;
use std::ffi::c_int;

extern "C" {
    fn cairo_set_line_join(c: P, j: c_int);
    fn pango_cairo_layout_path(c: P, l: P);
}

/// 最多同时写几条
const MOST: usize = 4;
/// 亮过前一个才写，暗过后一个才收，中间保持原样，免得在边上闪
const GLOW: (f32, f32) = (0.32, 0.20);
/// 写足时的不透明度
const FULL: f32 = 0.82;
/// 字号（中号画面）、描边宽
const SIZE: f64 = 11.0;
const EDGE: f64 = 2.6;
/// 图的四周留这么宽，放得下描边
const PAD: f64 = 3.0;
const OVER: f64 = 2.0;

pub struct Tag {
    id: u64,
    /// 显示的数和目标
    shown: f64,
    want: f64,
    /// 不透明度和目标
    alpha: f32,
    aim: f32,
    mid: (f64, f64),
    angle: f64,
    /// 倒着的带子把字转过来
    flip: bool,
    img: Pic,
    /// 图里现在拼的是哪个数、多宽
    drawn: f64,
    wide: f64,
}

/// 一张小图，预乘 0xAARRGGBB
struct Pic {
    w: usize,
    h: usize,
    px: Vec<u32>,
}
const ODD: u32 = 0x00ff_00ff;
/// 四个通道同时按 `f`/256 从 a 走向 b
fn mix4(a: u32, b: u32, f: u32) -> u32 {
    let one = |a: u32, b: u32| (a & ODD) * (256 - f) + (b & ODD) * f;
    (one(a, b) >> 8 & ODD) | (one(a >> 8, b >> 8) & !ODD)
}
/// s 盖在 d 上面
fn over(d: u32, s: u32) -> u32 {
    let k = 256 - ((s >> 24) + (s >> 31));
    s + ((d & ODD) * k >> 8 & ODD) + ((d >> 8 & ODD) * k & !ODD)
}
impl Pic {
    fn from(mut l: Layer) -> Pic {
        let (w, h) = (l.w, l.h);
        let px = l.pixels().to_vec();
        // 图建不出来就当全透明
        Pic { w, h, px: if px.len() == w * h { px } else { vec![0; w * h] } }
    }
    /// 把 `s` 从 `sx` 列起的 `n` 列盖到这里的 `x` 列，往下错开 `dy` 行，只动 `rows` 这些行
    fn put(&mut self, s: &Pic, sx: usize, n: usize, x: usize, dy: isize, rows: std::ops::Range<usize>) {
        let n = n.min(s.w.saturating_sub(sx)).min(self.w.saturating_sub(x));
        for y in rows {
            let from = y as isize - dy;
            if y >= self.h || from < 0 || from as usize >= s.h {
                continue;
            }
            let src = &s.px[from as usize * s.w + sx..][..n];
            for (d, s) in self.px[y * self.w + x..][..n].iter_mut().zip(src).filter(|p| *p.1 != 0) {
                *d = over(*d, *s);
            }
        }
    }
    /// 整张（只有左边 `wide` 列有东西）缩到 1/`times`、转 `angle`、中心落在 `mid`，盖到画布上
    fn stamp(&self, wide: f64, mid: (f64, f64), angle: f64, times: f64, alpha: f32, on: &mut [u32], (w, h): (usize, usize)) {
        let (c, s) = (angle.cos() * times, angle.sin() * times);
        let (hw, hh) = (wide / 2.0, self.h as f64 / 2.0);
        let r = bounds(mid, angle, wide / times, self.h as f64 / times);
        let k = (alpha * 256.0) as u32;
        let (y0, y1) = ((r[1] - 1.0).max(0.0) as usize, ((r[1] + r[3] + 2.0).max(0.0) as usize).min(h));
        for y in y0..y1 {
            // 这一行上，图里的坐标随 x 匀速走：u = u0 + c·x，v = v0 − s·x。先算出哪一段落在图里
            let dy = y as f64 + 0.5 - mid.1;
            let (u0, v0) = ((0.5 - mid.0) * c + dy * s + hw - 0.5, -(0.5 - mid.0) * s + dy * c + hh - 0.5);
            let (mut lo, mut hi) = (0.0f64, w as f64 - 1.0);
            for (o, d, top) in [(u0, c, wide.ceil().min(self.w as f64) - 1.0), (v0, -s, self.h as f64 - 1.0)] {
                if d.abs() < 1e-9 {
                    if o < 0.0 || o >= top { hi = -1.0; }
                    continue;
                }
                let (a, b) = ((0.0 - o) / d, (top - o) / d);
                (lo, hi) = (lo.max(a.min(b)), hi.min(a.max(b)));
            }
            if hi < lo {
                continue;
            }
            let (x0, x1) = (lo.ceil() as usize, hi.floor() as usize);
            let fix = |v: f64| (v * 65536.0) as i64;
            let (mut u, mut v) = (fix(u0 + c * x0 as f64), fix(v0 - s * x0 as f64));
            let (du, dv) = (fix(c), fix(-s));
            if x1 < x0 {
                continue;
            }
            for d in &mut on[y * w + x0..=y * w + x1] {
                let (ui, vi) = ((u >> 16).max(0) as usize, (v >> 16).max(0) as usize);
                if ui + 1 < self.w && vi + 1 < self.h {
                    let i = vi * self.w + ui;
                    let (a, b) = (&self.px[i..i + 2], &self.px[i + self.w..i + self.w + 2]);
                    if a[0] | a[1] | b[0] | b[1] != 0 {
                        let (fu, fv) = ((u >> 8 & 255) as u32, (v >> 8 & 255) as u32);
                        let p = mix4(mix4(a[0], a[1], fu), mix4(b[0], b[1], fu), fv);
                        *d = over(*d, mix4(0, p, k));
                    }
                }
                (u, v) = (u + du, v + dv);
            }
        }
    }
}

/// 排好的字：[描边, 字]，十个数字横着排一条，后缀单独一张
struct Glyphs {
    nums: [Pic; 2],
    unit: [Pic; 2],
    /// 一个数字、后缀的宽，行高
    cell: f64,
    tail: f64,
    line: f64,
    /// 图上每个逻辑像素占几个点
    dot: f64,
}

#[derive(Default)]
pub struct Tags {
    list: Vec<Tag>,
    glyphs: Option<(Glyphs, f64, f64)>,
}

/// 每一位转到哪：从高位到低位 (数字, 往下一个数字滚了多少)。低一位从 9 滚向 0 时高一位才跟着动。
fn wheels(v: f64) -> Vec<(u32, f64)> {
    let v = v.clamp(0.0, 9999.0);
    let n = (1..4).filter(|p| v.round() >= 10f64.powi(*p)).count() as i32 + 1;
    (0..n).rev().map(|p| {
        let unit = 10f64.powi(p);
        let x = v / unit;
        ((x as u32) % 10, ((x.fract() * unit) - (unit - 1.0)).max(0.0))
    }).collect()
}

/// 转过角度的矩形占的横竖范围
fn bounds(mid: (f64, f64), angle: f64, w: f64, h: f64) -> Box4 {
    let (c, s) = (angle.cos().abs(), angle.sin().abs());
    let (bw, bh) = (w * c + h * s, w * s + h * c);
    [mid.0 - bw / 2.0, mid.1 - bh / 2.0, bw, bh]
}

impl Glyphs {
    fn new(texts: &Texts, k: f64, scale: f64) -> Glyphs {
        let size = SIZE * k;
        let mut out = None;
        Layer::new(1.0, 1.0, 1.0, false).draw(|cr| {
            let (cell, tail) = (Canvas::new(cr, texts).width("0", size, true).ceil(), Canvas::new(cr, texts).width(" t/s", size, true).ceil() + 1.0);
            let line = (size * 1.25).ceil();
            // 每个字四周都留出描边的地方，取一个时不会带上旁边的
            let make = |s: &[&str], w: f64| [true, false].map(|edge| {
                let img = Layer::new((w + 2.0 * PAD) * s.len() as f64, line + 2.0 * PAD, scale * OVER, false);
                img.draw(|cr| {
                    let cv = Canvas::new(cr, texts);
                    for (i, s) in s.iter().enumerate() {
                        let (l, _, h, _) = texts.get(s, size, true);
                        // SAFETY: 排版结果归 texts 所有，这里只借用。
                        unsafe {
                            cairo_move_to(cr, PAD + i as f64 * (w + 2.0 * PAD) + if w == tail { 1.0 } else { 0.0 }, PAD + (line - h) / 2.0);
                            if edge {
                                cairo_set_line_join(cr, 1);
                                pango_cairo_layout_path(cr, l);
                                cv.stroke(0x06080e, 0.72, EDGE);
                                cairo_new_path(cr);
                            } else {
                                cv.src(0xf3f7ff, 1.0);
                                pango_cairo_show_layout(cr, l);
                            }
                        }
                    }
                });
                Pic::from(img)
            });
            out = Some(Glyphs { nums: make(&["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"], cell), unit: make(&[" t/s"], tail), cell, tail, line, dot: scale * OVER });
        });
        out.unwrap()
    }

    /// 放得下四位数
    fn blank(&self) -> Pic {
        let at = |v: f64| (v * self.dot).ceil() as usize;
        let (w, h) = (at(4.0 * self.cell + self.tail + 2.0 * PAD), at(self.line + 2.0 * PAD));
        Pic { w, h, px: vec![0; w * h] }
    }

    /// 把数 `v` 拼进 `img`，返回宽度
    fn compose(&self, img: &mut Pic, v: f64) -> f64 {
        let all = wheels(v);
        let at = |v: f64| (v * self.dot).round();
        let pitch = self.cell + 2.0 * PAD;
        img.px.fill(0);
        // 滚出这一行的裁掉
        let rows = at(PAD - 0.5) as usize..at(PAD + self.line + 0.5) as usize;
        for (nums, unit) in self.nums.iter().zip(&self.unit) {
            for (i, &(d, turn)) in all.iter().enumerate() {
                for (d, y) in [(d, -turn * self.line), ((d + 1) % 10, (1.0 - turn) * self.line)] {
                    if y.abs() < self.line {
                        img.put(nums, at(d as f64 * pitch) as usize, at(pitch) as usize, at(i as f64 * self.cell) as usize, at(y) as isize, rows.clone());
                    }
                }
            }
            img.put(unit, 0, unit.w, at(all.len() as f64 * self.cell) as usize, 0, 0..unit.h);
        }
        all.len() as f64 * self.cell + self.tail + 2.0 * PAD
    }
}

impl Tags {
    /// 换了大小或字体
    pub fn clear(&mut self) {
        self.list.clear();
        self.glyphs = None;
    }
    pub fn moving(&self) -> bool {
        self.list.iter().any(|t| t.alpha != t.aim || t.shown != t.want)
    }
    #[cfg(test)]
    fn shown(&self) -> Vec<u64> {
        self.list.iter().filter(|t| t.aim > 0.0).map(|t| t.id).collect()
    }

    /// `rate` 给出每条带子现在的速率，不知道就是 None。位置和大小都是画布坐标（没乘屏幕缩放）。
    pub fn step(&mut self, texts: &Texts, bands: &[Band], rate: impl Fn(u64) -> Option<f32>, dt: f64, k: f64, scale: f64) {
        if self.list.is_empty() && !bands.iter().any(|b| b.front && b.glow >= GLOW.0) {
            return;
        }
        if self.glyphs.as_ref().is_none_or(|g| (g.1, g.2) != (k, scale)) {
            self.list.clear();
            self.glyphs = Some((Glyphs::new(texts, k, scale), k, scale));
        }
        let g = &self.glyphs.as_ref().unwrap().0;
        let size = |v: f64| ((wheels(v).len() as f64) * g.cell + g.tail, g.line);
        let place = |b: &Band| ((b.mid.0 as f64 / scale, b.mid.1 as f64 / scale), b.angle as f64);

        // 挑谁写：够亮、没被遮住、不和更亮的重叠；已经写着的占一点先
        let mut order: Vec<(&Band, f32, bool)> = bands.iter().map(|b| (b, self.list.iter().any(|t| t.id == b.id && t.aim > 0.0))).map(|(b, on)| (b, b.glow + if on { 0.15 } else { 0.0 }, on)).collect();
        order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.id.cmp(&b.0.id)));
        let mut taken: Vec<Box4> = Vec::new();
        let mut pick: Vec<u64> = Vec::new();
        for (b, _, on) in order {
            let known = rate(b.id).map(|r| r as f64).or_else(|| self.list.iter().find(|t| t.id == b.id).map(|t| t.want));
            let Some(v) = known.filter(|_| b.front && b.glow >= if on { GLOW.1 } else { GLOW.0 } && pick.len() < MOST && b.mid.0.is_finite() && b.angle.is_finite()) else { continue };
            let ((mid, a), (w, h)) = (place(b), size(v));
            let r = bounds(mid, a, w, h);
            if taken.iter().all(|t| !meets(t, &r)) {
                taken.push(r);
                pick.push(b.id);
            }
        }

        let near = |dt: f64, tau: f64| 1.0 - (-dt / tau).exp();
        for b in bands {
            let on = pick.contains(&b.id);
            let v = rate(b.id).map(|r| r.round() as f64);
            let i = match self.list.iter().position(|t| t.id == b.id) {
                Some(i) => i,
                None if on => {
                    let v = v.unwrap_or(0.0);
                    self.list.push(Tag { id: b.id, shown: v, want: v, alpha: 0.0, aim: 0.0, mid: (0.0, 0.0), angle: 0.0, flip: false, img: g.blank(), drawn: -1.0, wide: size(v).0 + 2.0 * PAD });
                    self.list.len() - 1
                }
                None => continue,
            };
            let t = &mut self.list[i];
            t.want = v.unwrap_or(t.want);
            t.aim = if on { FULL * ((b.glow - GLOW.1) / 0.35).clamp(0.25, 1.0) } else { 0.0 };
            let ((mid, a), _) = (place(b), ());
            t.mid = mid;
            // 字头朝上；转过竖直方向一点以后才翻，免得在边上来回翻
            let up = (a + if t.flip { std::f64::consts::PI } else { 0.0 }).cos();
            if up < if t.alpha > 0.0 { -0.25 } else { 0.0 } {
                t.flip = !t.flip;
            }
            t.angle = a + if t.flip { std::f64::consts::PI } else { 0.0 };
        }
        for t in &mut self.list {
            if !bands.iter().any(|b| b.id == t.id) {
                t.aim = 0.0;
            }
            t.alpha += (t.aim - t.alpha) * near(dt, 0.14) as f32;
            if (t.alpha - t.aim).abs() < 0.01 {
                t.alpha = t.aim;
            }
            t.shown += (t.want - t.shown) * near(dt, 0.22);
            if (t.shown - t.want).abs() < 0.02 {
                t.shown = t.want;
            }
            if t.drawn != t.shown {
                let w = g.compose(&mut t.img, t.shown);
                t.wide = if t.drawn < 0.0 || t.shown == t.want { w } else { t.wide + (w - t.wide) * near(dt, 0.12) };
                t.drawn = t.shown;
            }
        }
        self.list.retain(|t| t.alpha > 0.0 || t.aim > 0.0);
    }

    /// 贴到引擎刚画好的图上；返回占了哪里（没乘屏幕缩放）
    pub fn draw(&self, on: &mut Layer, scale: f64) -> Option<Box4> {
        if self.list.is_empty() {
            return None;
        }
        let g = &self.glyphs.as_ref()?.0;
        let mut all: Option<Box4> = None;
        let size = (on.w, on.h);
        let px = on.pixels();
        if px.len() != size.0 * size.1 {
            return None;
        }
        for t in self.list.iter().filter(|t| t.alpha > 0.0) {
            t.img.stamp(t.wide * g.dot, (t.mid.0 * scale, t.mid.1 * scale), t.angle, OVER, t.alpha, px, size);
            let b = bounds(t.mid, t.angle, t.wide + 4.0, g.line + 2.0 * PAD + 4.0);
            all = Some(all.map_or(b, |a| {
                let (x, y) = (a[0].min(b[0]), a[1].min(b[1]));
                [x, y, (a[0] + a[2]).max(b[0] + b[2]) - x, (a[1] + a[3]).max(b[1] + b[3]) - y]
            }));
        }
        on.dirty();
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn band(id: u64, x: f32, y: f32, glow: f32) -> Band {
        Band { id, mid: (x, y), angle: 0.2, front: true, glow }
    }
    fn with(f: impl FnOnce(&Texts)) {
        Layer::new(1.0, 1.0, 1.0, false).draw(|cr| f(&Texts::new(cr, c"Sans 11")));
    }

    #[test]
    fn digits_roll_like_an_odometer() {
        assert_eq!(wheels(118.0), [(1, 0.0), (1, 0.0), (8, 0.0)]);
        assert_eq!(wheels(0.0), [(0, 0.0)]);
        let w = wheels(119.25);
        assert_eq!((w[0], w[1].0, w[2].0), ((1, 0.0), 1, 9));
        assert!((w[1].1 - 0.25).abs() < 1e-9 && (w[2].1 - 0.25).abs() < 1e-9); // 9 滚向 0，十位一起走
        assert_eq!((wheels(99.4).len(), wheels(99.6).len(), wheels(1e9).len(), wheels(f64::MAX).len()), (2, 3, 4, 4));
    }

    #[test]
    fn writes_the_brightest_four_without_overlap() {
        with(|texts| {
            let mut t = Tags::default();
            let mut all: Vec<Band> = (0..6).map(|i| band(i, 80.0, 40.0 * i as f32 + 30.0, 0.5 + 0.05 * i as f32)).collect();
            all.push(band(9, 90.0, 232.0, 0.99)); // 压在 5 上面，更亮
            all.push(Band { front: false, ..band(10, 300.0, 30.0, 1.0) });
            all.push(band(11, 300.0, 90.0, 0.25)); // 太暗
            all.push(band(12, 300.0, 150.0, 1.0)); // 不知道速率
            let rate = |id| (id != 12).then_some(118.4);
            t.step(texts, &all, rate, 0.016, 1.0, 1.0);
            assert_eq!(t.shown(), [2, 3, 4, 9]);
            // 稍微亮过一点不会马上换掉已经写着的
            all[1].glow = 0.62;
            t.step(texts, &all, rate, 0.016, 1.0, 1.0);
            assert_eq!(t.shown(), [2, 3, 4, 9]);
            for _ in 0..200 {
                t.step(texts, &all, rate, 0.016, 1.0, 1.0);
            }
            assert!(!t.moving() && t.list.iter().all(|t| t.shown == 118.0));
            // 带子没了：淡出，然后什么都不留
            t.step(texts, &[], rate, 0.016, 1.0, 1.0);
            assert!(t.moving() && t.list.len() == 4);
            for _ in 0..200 {
                t.step(texts, &[], rate, 0.016, 1.0, 1.0);
            }
            assert!(!t.moving() && t.list.is_empty());
        });
    }

    /// 图心（按亮度加权）跟着小数位置走，没有取整的台阶
    #[test]
    fn follows_the_band_in_sub_pixels() {
        with(|texts| {
            let mut t = Tags::default();
            let mut at = Vec::new();
            for i in 0..41 {
                let x = 100.0 + i as f32 * 0.1;
                for _ in 0..if i == 0 { 200 } else { 1 } {
                    t.step(texts, &[band(1, x, 50.0, 1.0)], |_| Some(118.0), 0.016, 1.0, 1.0);
                }
                let mut on = Layer::new(200.0, 100.0, 1.0, false);
                let r = t.draw(&mut on, 1.0).unwrap();
                let (mut sum, mut m) = (0.0, 0.0);
                for (i, p) in on.pixels().iter().enumerate() {
                    let a = (p >> 24) as f64;
                    assert!(a == 0.0 || within(&r, (i % 200) as f64 + 0.5, (i / 200) as f64 + 0.5));
                    (sum, m) = (sum + a, m + a * (i % 200) as f64);
                }
                at.push(m / sum);
            }
            // 和匀速直线比，最多偏十分之一像素左右，而且来回不超过它
            let off: Vec<f64> = at.iter().enumerate().map(|(i, x)| x - at[0] - 0.1 * i as f64).collect();
            let (lo, hi) = (off.iter().copied().fold(9.0, f64::min), off.iter().copied().fold(-9.0, f64::max));
            assert!(hi - lo < 0.12, "{lo} {hi}");
        });
    }

    /// 只报数：cargo test --release cost_of_a_frame -- --nocapture --ignored
    #[test]
    #[ignore]
    fn cost_of_a_frame() {
        with(|texts| {
            let mut t = Tags::default();
            let mut on = Layer::new(560.0, 380.0, 1.0, false);
            for (what, rate) in [("数字不变", 0.0f32), ("数字一直在滚", 7.0)] {
                let (mut a, mut b) = (0.0, 0.0);
                for i in 0..4000 {
                    let all: Vec<Band> = (0..4).map(|k| Band { angle: 0.4 + i as f32 * 0.002, ..band(k, 100.0 + i as f32 * 0.03, 60.0 + 80.0 * k as f32, 1.0) }).collect();
                    let t0 = std::time::Instant::now();
                    t.step(texts, &all, |_| Some(118.0 + rate * (i / 10) as f32), 0.016, 1.0, 1.0);
                    let t1 = std::time::Instant::now();
                    t.draw(&mut on, 1.0);
                    (a, b) = (a + (t1 - t0).as_secs_f64(), b + t1.elapsed().as_secs_f64());
                }
                println!("{what}：每帧拼字 {:.1} µs，贴图 {:.1} µs", a * 250.0, b * 250.0);
            }
        });
    }

    #[test]
    fn pixels_blend_and_stay_in_bounds() {
        assert_eq!((over(0x1234_5678, 0), over(0xffff_ffff, 0xff10_2030), over(0, 0x8040_2010)), (0x1234_5678, 0xff10_2030, 0x8040_2010));
        assert_eq!((mix4(0, 0xff80_4020, 256), mix4(0xff80_4020, 0, 256), mix4(0xffff_ffff, 0xffff_ffff, 77)), (0xff80_4020, 0, 0xffff_ffff));
        // 全白叠全白不溢出；贴在边上、画布外、任何角度都不越界
        assert_eq!(over(0xffff_ffff, 0xffff_ffff), 0xffff_ffff);
        let p = Pic { w: 40, h: 20, px: vec![0xffff_ffff; 800] };
        for i in 0..4000 {
            let mut on = vec![0u32; 50 * 30];
            p.stamp(40.0 - (i % 7) as f64 * 5.3, ((i % 90) as f64 - 20.3, (i % 61) as f64 - 15.7), i as f64 * 0.37, [1.0, 2.0, 3.0][i % 3], 1.0, &mut on, (50, 30));
        }
        let mut on = vec![0u32; 50 * 30];
        p.stamp(40.0, (25.0, 15.0), 0.0, 2.0, 1.0, &mut on, (50, 30));
        assert_eq!((on[15 * 50 + 25], on[15 * 50 + 2], on.iter().filter(|p| **p != 0).count() > 170), (0xffff_ffff, 0, true));
    }

    #[test]
    fn text_stays_upright() {
        with(|texts| {
            let mut t = Tags::default();
            for i in 0..400 {
                let a = i as f32 * 0.05;
                t.step(texts, &[Band { angle: a, ..band(1, 50.0, 50.0, 1.0) }], |_| Some(90.0), 0.016, 1.0, 1.0);
                assert!(t.list[0].angle.cos() > -0.26);
            }
        });
    }
}

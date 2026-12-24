//! 粒子换图引擎：旧图碎成粒子，沿漩涡飞过去拼成新图，再凝固。只依赖 std，不碰图形库。
//!
//! 位置全部由时间直接算出（解析式），掉帧也不走样；只有彗尾是逐帧累积的。
//! 一帧的次序：彗尾衰减 → 合成底图并叠上彗尾 → 算粒子、画亮点、往彗尾里留痕（下一帧看得见）。
//! 热循环是能自动向量化的普通 Rust，同一份源码编译两遍（基线、AVX2），所以两者结果逐位相同。

use std::f32::consts::TAU;

#[derive(Clone, Copy)]
pub struct Dot {
    pub x: f32,
    pub y: f32,
    pub rgb: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// 从中心螺旋炸开再聚拢
    Intro,
    /// 漩涡换图
    Swirl,
    /// 从底部喷涌成形
    Rise,
    /// 新增的几百颗从上方落下；from 直接过渡到 to，不露 blank
    Rain,
    /// 钻入 origin 再展开
    Implode,
}

/// 一种动画的时间表（秒）
struct Plan {
    len: f32,
    /// 最晚一批粒子出发；最早、最晚一批到达
    leave: f32,
    land: (f32, f32),
}
impl Style {
    fn plan(self) -> Plan {
        let (len, leave, land) = match self {
            Style::Intro => (1.2, 0.16, (0.66, 0.92)),
            Style::Swirl => (1.15, 0.20, (0.62, 0.88)),
            Style::Rise => (1.1, 0.30, (0.50, 0.83)),
            Style::Rain => (0.9, 0.0, (0.34, 0.62)),
            Style::Implode => (1.1, 0.18, (0.60, 0.83)),
        };
        Plan { len, leave, land }
    }
}

/// 碎裂、凝固时每个像素自己从有到无（从无到有）的时间，以及颗粒错开的幅度
const FADE: f32 = 0.07;
const GRAIN: f32 = 0.05;
/// 扫光的宽度和斜率
const SHEEN: f32 = 70.0;
const SLOPE: f32 = 0.6;
/// 一颗粒子留一个脚印，彗尾向它的颜色靠拢 1/2^SOAK；SOAKED 去掉按字节右移时串位的部分
const SOAK: u32 = 2;
const SOAKED: u32 = 0x0101_0101 * (0xff >> SOAK);
/// 噪声贴片边长
const TILE: usize = 64;

/// 粒子一批一批地算：够长，编译器会把循环体整个向量化；够短，中间结果留在一级缓存里
const L: usize = 128;
type Batch = [f32; L];

/// 传进来的坐标离谱（飞得太远、不是数）时拉回画布附近，后面的整数运算就不会溢出
fn tame(v: f32, len: f32) -> f32 {
    if v.is_finite() { v.clamp(-len, 2.0 * len) } else { 0.0 }
}
/// 从 have 个里均匀取 want 个：第 i 个是 pick(i, pace(have, want))，不必每次做除法
fn pace(have: usize, want: usize) -> u64 {
    ((have as u64) << 32) / want.max(1) as u64
}
#[inline(always)]
fn pick(i: usize, step: u64) -> usize {
    ((i as u64 * step) >> 32) as usize
}
/// 同 array::from_fn，但保证内联：不内联的话它会按基线指令集编译，AVX2 版本就白写了
#[inline(always)]
fn lanes<T: Copy + Default, const N: usize>(mut f: impl FnMut(usize) -> T) -> [T; N] {
    let mut o = [T::default(); N];
    let mut k = 0;
    while k < N {
        o[k] = f(k);
        k += 1;
    }
    o
}
#[inline(always)]
fn map(f: impl FnMut(usize) -> f32) -> Batch {
    lanes(f)
}
#[inline(always)]
fn clamp01(v: f32) -> f32 {
    let v = if v > 0.0 { v } else { 0.0 };
    if v < 1.0 { v } else { 1.0 }
}
/// 四舍五入到整数；|v| < 2²²。加减一个大数，比 round() 便宜得多，也能向量化
#[inline(always)]
fn nearest(v: f32) -> f32 {
    const M: f32 = 12_582_912.0;
    (v + M) - M
}
/// |v| < 2²²
#[inline(always)]
fn to_int(v: f32) -> i32 {
    const M: f32 = 12_582_912.0;
    (v + M).to_bits() as i32 - M.to_bits() as i32
}
/// sin(2πa)，a 以圈为单位，误差约 4e-6
#[inline(always)]
fn sin_turn(a: f32) -> f32 {
    let r = a - nearest(a);
    let r = if r > 0.25 { 0.5 - r } else { r };
    let r = if r < -0.25 { -0.5 - r } else { r };
    let s = r * r;
    r * (6.283_185_5 + s * (-41.341_7 + s * (81.605_25 + s * (-76.705_86 + s * 42.058_69))))
}
#[inline(always)]
fn cos_turn(a: f32) -> f32 {
    sin_turn(a + 0.25)
}

const RB: u32 = 0x00ff_00ff;
/// 0..=256 之间混合，两端精确
#[inline(always)]
fn mix(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let rb = ((a & RB) * g + (b & RB) * f) >> 8 & RB;
    let ag = ((a >> 8 & RB) * g + (b >> 8 & RB) * f) & !RB;
    rb | ag
}
#[inline(always)]
fn avg(a: u32, b: u32) -> u32 {
    (a & b) + ((a ^ b) >> 1 & 0x7f7f_7f7f)
}
/// 把一行像素当成字节看，逐通道的循环才能按字节向量化
#[inline(always)]
fn bytes(v: &[u32]) -> &[u8] {
    // SAFETY: u32 没有填充，u8 对齐为 1，长度正好四倍，借用期限相同。
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), v.len() * 4) }
}
#[inline(always)]
fn bytes_mut(v: &mut [u32]) -> &mut [u8] {
    // SAFETY: 同上；任何字节组合都是合法的 u32。
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), v.len() * 4) }
}

fn hash(mut x: u32) -> u32 {
    x = (x ^ x >> 16).wrapping_mul(0x45d9_f3b5);
    x = (x ^ x >> 15).wrapping_mul(0x2c1b_3c6d);
    x ^ x >> 16
}
/// 色相 0..1；灰色按亮度给一个中间值
fn hue(c: u32) -> f32 {
    let [_, r, g, b] = c.to_be_bytes().map(|v| v as f32);
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    let d = hi - lo;
    if d < 12.0 {
        return 0.9;
    }
    let h = if hi == r { (g - b) / d } else if hi == g { 2.0 + (b - r) / d } else { 4.0 + (r - g) / d };
    (h / 6.0).rem_euclid(1.0)
}
/// 第 i 颗的四个随机数，0..1，每个 8 位
#[inline(always)]
fn dice(i: usize, salt: u32) -> [f32; 4] {
    hash(i as u32 ^ salt.wrapping_mul(0x9e37_79b9)).to_ne_bytes().map(|b| b as f32 * (1.0 / 256.0))
}
/// atan2(y, x) / 2π，误差约 2e-6 圈
#[inline(always)]
fn atan_turn(y: f32, x: f32) -> f32 {
    let (ax, ay) = (x.abs(), y.abs());
    let (lo, hi) = if ax < ay { (ax, ay) } else { (ay, ax) };
    let q = lo / if hi > 1e-9 { hi } else { 1e-9 };
    let s = q * q;
    let v = q * (0.999_977_3 + s * (-0.332_623_5 + s * (0.193_543_5 + s * (-0.116_432_9 + s * (0.052_653_3 - s * 0.011_721_2))))) / TAU;
    let v = if ax < ay { 0.25 - v } else { v };
    let v = if x < 0.0 { 0.5 - v } else { v };
    if y < 0.0 { -v } else { v }
}
/// 按绕原点的方向给 0..n 排次序：计数排序，方向用 |x|+|y| 归一的近似角，单调就够
#[inline(always)]
fn by_angle(order: &mut Vec<u32>, keys: &mut Vec<u16>, n: usize, at: impl Fn(usize) -> (f32, f32)) {
    const N: usize = 2048;
    keys.resize(n, 0);
    for (i, k) in keys.iter_mut().enumerate() {
        let (x, y) = at(i);
        let q = y / (x.abs() + y.abs() + 1e-9);
        // 从左边（-π）起转一圈，0..4
        let left = if y < 0.0 { -q } else { 4.0 - q };
        let v = if x < 0.0 { left } else { 2.0 + q };
        *k = to_int(v * (N as f32 / 4.0)) as u16;
    }
    let mut count = [0u32; N + 2];
    for k in keys.iter() {
        count[(*k as usize).min(N) + 1] += 1;
    }
    for k in 0..=N {
        count[k + 1] += count[k];
    }
    order.resize(n, 0);
    for (i, k) in keys.iter().enumerate() {
        let c = &mut count[(*k as usize).min(N)];
        order[*c as usize] = i as u32;
        *c += 1;
    }
}
fn rnd(i: usize, salt: u32) -> f32 {
    (hash(i as u32 ^ salt.wrapping_mul(0x9e37_79b9)) >> 8) as f32 / 16_777_216.0
}

/// 半开矩形 [x0, y0, x1, y1]；空矩形的 x0 大于 x1
#[derive(Clone, Copy, PartialEq, Debug)]
struct Area([i32; 4]);
impl Area {
    const NONE: Area = Area([i32::MAX, i32::MAX, i32::MIN, i32::MIN]);
    fn empty(&self) -> bool {
        self.0[0] >= self.0[2] || self.0[1] >= self.0[3]
    }
    fn join(self, o: Area) -> Area {
        if self.empty() {
            return o;
        }
        if o.empty() {
            return self;
        }
        let (a, b) = (self.0, o.0);
        Area([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
    }
    fn grow(self, n: i32) -> Area {
        let [a, b, c, d] = self.0;
        if self.empty() { self } else { Area([a - n, b - n, c + n, d + n]) }
    }
    fn fit(self, w: usize, h: usize) -> Area {
        let [a, b, c, d] = self.0;
        let r = Area([a.max(0), b.max(0), c.min(w as i32), d.min(h as i32)]);
        if r.empty() { Area::NONE } else { r }
    }
}

/// 粒子，按列存放，长度是批长的倍数。漩涡类用极坐标（角度以圈计），喷涌用直角坐标，共用这些列。
#[derive(Default)]
struct Dots {
    /// 起点：半径与角度，或 x 与 y
    a: Vec<f32>,
    b: Vec<f32>,
    /// 到终点的差
    da: Vec<f32>,
    db: Vec<f32>,
    /// 途中的轨道半径，或左右摆动的幅度
    mid: Vec<f32>,
    /// 出发时刻、飞行时间的倒数
    dep: Vec<f32>,
    inv: Vec<f32>,
    /// 远近层次 0..1，近的大而亮
    z: Vec<f32>,
    c0: Vec<u32>,
    c1: Vec<u32>,
    /// 半路改道时带着的速度；turned 为假时不用
    vel: Vec<[f32; 2]>,
    turned: bool,
    /// 排好次序的起点（位置、速度、颜色）和落点。换下一张图时落点就是新的起点
    src: Vec<([f32; 2], [f32; 2], u32)>,
    ends: Vec<Dot>,
    /// 草稿，只为不在 start 里反复分配
    spare: Vec<Dot>,
    order: Vec<u32>,
    keys: Vec<u16>,
    /// ends 已经绕这一点排好
    around: Option<(f32, f32)>,
    /// 上一帧的位置（1/16 像素），彗尾从那里连过来
    last: [Vec<i16>; 2],
}

/// 一道扫过画面的波：每个位置轮到的时刻是 x 的二次式加 y 的二次式，直线波和圆形波都写得进来
struct Front {
    quad: [[f32; 3]; 2],
    /// 同样的值按列、按行列成表，合成底图时用，单位 1/1024 秒
    cols: Vec<i32>,
    rows: Vec<i32>,
}
impl Front {
    fn new(w: usize, h: usize) -> Front {
        Front { quad: [[0.0; 3]; 2], cols: vec![0; w], rows: vec![0; h] }
    }
    /// 二次式的值 0..1 乘上 len，再加 base（秒）
    fn set(&mut self, quad: [[f32; 3]; 2], base: f32, len: f32) {
        self.quad = quad.map(|q| q.map(|c| c * len));
        self.quad[0][0] += base;
        let [x, y] = self.quad;
        for (q, table) in [(x, &mut self.cols), (y, &mut self.rows)] {
            for (i, v) in table.iter_mut().enumerate() {
                *v = (Self::eval(q, i as f32) * TICK) as i32;
            }
        }
    }
    #[inline(always)]
    fn eval(q: [f32; 3], v: f32) -> f32 {
        q[0] + v * (q[1] + v * q[2])
    }
    #[inline(always)]
    fn at(&self, x: f32, y: f32) -> f32 {
        Self::eval(self.quad[0], x) + Self::eval(self.quad[1], y)
    }
}

/// 雨滴：落点、开始时刻、下落时间
struct Drop {
    x: f32,
    y: f32,
    at: f32,
    fall: f32,
    rgb: u32,
}

/// 整群粒子共用的运动参数
#[derive(Clone, Copy)]
struct Path {
    polar: bool,
    cx: f32,
    cy: f32,
    /// 圆盘压扁的比例
    flat: f32,
    /// 途中贴向轨道的程度、内圈比外圈多转的圈数、旋臂聚拢的强度
    pull: f32,
    shear: f32,
    arms: f32,
    /// 1 / 圆盘半径；圆盘的厚度（像素）
    inv_r: f32,
    thick: f32,
}

pub struct Fx {
    w: usize,
    h: usize,
    n: usize,
    style: Style,
    path: Path,
    dots: Dots,
    draft: Vec<([f32; 2], [f32; 2], u32)>,
    rain: Vec<Drop>,
    /// 下雨时主群粒子可能还没飞完：它们的时钟比 t 早这么多
    lead: f32,
    len: f32,
    /// 上一帧的时间；负数表示还没画过第一帧
    t: f32,
    /// 半路改道：from 是当时的画面，匀速淡掉，不再碎一遍
    rerouted: bool,
    dark: bool,
    /// 彗尾：半分辨率，四周留一圈边，每像素 0x00RRGGBB
    gw: usize,
    gh: usize,
    glow: Vec<u32>,
    /// 彗尾每一行里亮着的范围（半开，按彗尾的列计，含边圈）
    span: Vec<[u32; 2]>,
    /// 两行彗尾的草稿
    line: Vec<u32>,
    /// 碎裂、凝固的先后
    out: Front,
    into: Front,
    noise: Vec<u8>,
    /// from、blank、to 有差别的范围；彗尾的范围；上一帧画过粒子、彗尾、扫光的范围
    diff: Area,
    /// blank 的每一行是不是同一个颜色；是的话直接填，省得每帧从内存里再读一遍
    plain: Vec<bool>,
    lit: Area,
    drawn: Area,
    phase: Option<Phase>,
    wide: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Break,
    Void,
    Form,
    Solid,
}

/// 一次绘制用到的画面
struct Pics<'a> {
    from: &'a [u32],
    blank: &'a [u32],
    to: &'a [u32],
    dst: &'a mut [u32],
    stride: usize,
}

const TICK: f32 = 1024.0;

impl Fx {
    /// 像素尺寸（已乘缩放）和粒子数
    pub fn new(w: usize, h: usize, n: usize) -> Fx {
        // 位置用 1/16 像素的 i16 记，画布边长不能超过它的范围
        let (w, h) = (w.min(2000), h.min(2000));
        let (gw, gh) = (w / 2 + 3, h / 2 + 3);
        let noise = (0..TILE * TILE).map(|i| {
            let (x, y) = (i % TILE, i / TILE);
            // 大小两种颗粒叠加，碎得有块有末
            ((hash((x / 4 + y / 4 * 97) as u32) & 127) + (hash((i + 7919) as u32) & 127)) as u8
        });
        Fx {
            w,
            h,
            n,
            style: Style::Swirl,
            path: Path { polar: true, cx: 0.0, cy: 0.0, flat: 1.0, pull: 0.0, shear: 0.0, arms: 0.0, inv_r: 0.0, thick: 0.0 },
            dots: Dots::default(),
            draft: Vec::new(),
            rain: Vec::new(),
            lead: 0.0,
            len: 0.0,
            t: 0.0,
            rerouted: false,
            dark: true,
            gw,
            gh,
            glow: vec![0; gw * gh],
            span: vec![[0; 2]; gh],
            line: vec![0; 2 * gw],
            out: Front::new(w, h),
            into: Front::new(w, h),
            noise: noise.collect(),
            diff: Area::NONE,
            plain: vec![false; h],
            lit: Area::NONE,
            drawn: Area::NONE,
            phase: None,
            wide: detect(),
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    pub fn duration(&self) -> f32 {
        self.len
    }
    /// 真时 dst 与 to 逐像素相同
    pub fn done(&self, t: f32) -> bool {
        t >= self.len
    }

    /// 从粒子现在的位置出发，飞向 to（空的就只淡入淡出）。
    /// 飞行中（done 之前）再调用会接着飞，此时之后 frame 的 from 要传当前画面 dst 的副本，它会很快淡掉。
    pub fn start(&mut self, to: &[Dot], style: Style, origin: (f32, f32)) {
        let plan = style.plan();
        let origin = (tame(origin.0, self.w as f32), tame(origin.1, self.h as f32));
        let now = self.t.max(0.0);
        let flying = self.t >= 0.0 && now < self.len;
        let main_t = now + self.lead;
        self.t = -1.0;
        self.phase = None;
        self.style = style;
        self.rerouted = flying;
        self.rain.clear();
        if flying {
            // 彗尾已经在 from 那张副本里了
            self.glow.fill(0);
            self.lit = Area::NONE;
        }
        self.keys(style, origin);
        if style == Style::Rain {
            // 主群留在原处（没飞完就让它飞完），雨滴另算
            self.lead = if flying { main_t } else { 1e3 };
            self.len = if flying { plan.len.max(self.len - now) } else { plan.len };
            let step = to.len().div_ceil(1500).max(1);
            self.rain.extend(to.iter().step_by(step).enumerate().map(|(i, d)| {
                let land = plan.land.0 + (plan.land.1 - plan.land.0) * rnd(i, 1);
                let fall = 0.26 + 0.10 * rnd(i, 2);
                Drop { x: tame(d.x, self.w as f32), y: tame(d.y, self.h as f32), at: land - fall, fall, rgb: d.rgb & 0xff_ffff }
            }));
            return;
        }
        #[cfg(target_arch = "x86_64")]
        if self.wide {
            // SAFETY: wide 只在 is_x86_feature_detected!("avx2") 为真时置位。
            unsafe { launch_avx2(self, to, style, origin, flying, main_t) };
        } else {
            self.launch(to, style, origin, flying, main_t);
        }
        #[cfg(not(target_arch = "x86_64"))]
        self.launch(to, style, origin, flying, main_t);
        self.lead = 0.0;
        self.len = plan.len;
    }

    /// 碎裂和凝固的先后。先后只取“按列一份 + 按行一份”的形式，圆形波（距离平方）也写得进来
    fn keys(&mut self, style: Style, origin: (f32, f32)) {
        let plan = style.plan();
        let (w, h) = (self.w as f32, self.h as f32);
        let (ox, oy) = if style == Style::Implode { origin } else { (w / 2.0, h / 2.0) };
        let far = |o: f32, l: f32| o.abs().max((l - o).abs()).max(1.0);
        let (rx, ry) = (far(ox, w), far(oy, h));
        // 都是二次式的系数。离中心越远值越大，合计 0..1
        let ring = |o: f32, r: f32| [0.5 * o * o / (r * r), -o / (r * r), 0.5 / (r * r)];
        let line = |at0: f32, at1: f32, len: f32| [at0, (at1 - at0) / len.max(1.0), 0.0];
        // 碎裂：漩涡从外圈卷起，其余从中心散开
        let inward = matches!(style, Style::Swirl | Style::Implode);
        let out = |o: f32, r: f32| {
            let [a, b, c] = ring(o, r);
            if inward { [0.5 - a, -b, -c] } else { [a, b, c] }
        };
        self.out.set([out(ox, rx), out(oy, ry)], 0.0, plan.leave);
        // 凝固：漩涡和开场从左到右，喷涌从下到上，钻点从近到远
        let into = match style {
            Style::Rise => [line(0.0, 0.35, w), line(0.65, 0.0, h)],
            Style::Implode => [ring(ox, rx), ring(oy, ry)],
            _ => [line(0.0, 0.8, w), line(0.0, 0.2, h)],
        };
        self.into.set(into, plan.land.0, plan.land.1 - plan.land.0);
    }

    #[inline(always)]
    fn launch(&mut self, to: &[Dot], style: Style, origin: (f32, f32), flying: bool, now: f32) {
        let (w, h) = (self.w as f32, self.h as f32);
        let n = if to.is_empty() { 0 } else { self.n };
        let (cx, cy) = if style == Style::Implode { origin } else { (w / 2.0, h / 2.0) };
        let rim = (w * 0.47).max(1.0);
        let path = Path {
            polar: style != Style::Rise,
            cx,
            cy,
            flat: (h * 0.46 / rim).clamp(0.2, 1.0),
            pull: match style { Style::Implode => 0.97, Style::Intro => 0.75, _ => 0.86 },
            shear: match style { Style::Implode => 0.9, _ => 0.34 },
            arms: match style { Style::Implode => 0.03, _ => 0.085 },
            inv_r: 1.0 / rim,
            thick: if style == Style::Implode { 8.0 } else { 26.0 },
        };
        let d = &mut self.dots;
        let fresh = d.ends.is_empty() || (!flying && matches!(style, Style::Intro | Style::Rise));

        // 落点。点比粒子少时几颗共用一个点，稍稍错开
        let (many, jog) = (to.len(), if to.len() < n { 0.9 } else { 0.0 });
        let many_step = pace(many, n);
        d.spare.clear();
        d.spare.extend((0..n).map(|i| {
            let (a, r) = (to[pick(i, many_step)], dice(i, 1));
            Dot { x: tame(a.x, w) + jog * (r[0] - 0.5), y: tame(a.y, h) + jog * (r[1] - 0.5), rgb: a.rgb & 0xff_ffff }
        }));
        // 出发点：现在的位置；没有就按样式造
        let live = d.ends.len();
        let live_step = pace(live, n);
        if flying && !fresh {
            // 现在的位置和速度，次序与旧落点相同
            d.src.clear();
            for i in (0..live).step_by(L) {
                let (a, b) = (self.path.at(d, i, now), self.path.at(d, i, now - 0.004));
                let speed = |p: f32, q: f32| ((p - q) / 0.004).clamp(-2500.0, 2500.0);
                for k in 0..L.min(live - i) {
                    d.src.push(([a.x[k], a.y[k]], [speed(a.x[k], b.x[k]), speed(a.y[k], b.y[k])], d.c1[i + k]));
                }
            }
        }
        let start = |i: usize, d: &Dots| -> ([f32; 2], [f32; 2], u32) {
            if fresh {
                let (e, r) = (d.spare[i], dice(i, 2));
                let p = if style == Style::Rise {
                    // 几股喷泉
                    let jets = 5.0;
                    let jet = ((e.x / w * jets) as i32 as f32 + 0.5) / jets * w;
                    [jet + (e.x - jet) * 0.25 + 14.0 * (r[0] - 0.5), h + 6.0 + 50.0 * r[1]]
                } else {
                    let q = 5.0 * r[1].sqrt();
                    [cx + q * cos_turn(r[0]), cy + q * sin_turn(r[0])]
                };
                return (p, [0.0; 2], e.rgb);
            }
            let k = pick(i, live_step);
            if flying { d.src[k] } else { ([d.ends[k].x, d.ends[k].y], [0.0; 2], d.ends[k].rgb) }
        };
        let sorted = path.polar && !fresh;
        // 两头都按绕中心的方向排好再一一配对：整群朝一个方向转，而不是各飞各的
        let mut next = std::mem::take(&mut self.draft);
        next.clear();
        next.extend((0..n).map(|i| start(i, d)));
        std::mem::swap(&mut d.src, &mut next);
        if sorted {
            // 上次就是绕同一点排的，抽稀或重复后次序仍在
            if flying || d.around != Some((cx, cy)) {
                by_angle(&mut d.order, &mut d.keys, n, |i| (d.src[i].0[0] - cx, d.src[i].0[1] - cy));
                next.clear();
                next.extend(d.order.iter().map(|i| d.src[*i as usize]));
                std::mem::swap(&mut d.src, &mut next);
            }
            by_angle(&mut d.order, &mut d.keys, n, |i| (d.spare[i].x - cx, d.spare[i].y - cy));
            d.ends.clear();
            d.ends.extend(d.order.iter().map(|i| d.spare[*i as usize]));
        } else {
            std::mem::swap(&mut d.ends, &mut d.spare);
        }
        d.around = sorted.then_some((cx, cy));
        self.draft = next;

        let pad = n.next_multiple_of(L);
        for v in [&mut d.a, &mut d.b, &mut d.da, &mut d.db, &mut d.mid, &mut d.dep, &mut d.inv, &mut d.z] {
            v.resize(pad, 0.0);
        }
        d.c0.resize(pad, 0);
        d.c1.resize(pad, 0);
        for v in &mut d.last {
            v.clear();
            v.resize(pad, i16::MIN);
        }
        d.turned = flying;
        if flying {
            d.vel.resize(pad, [0.0; 2]);
        }
        let leave = style.plan().leave;
        let mut hues = [(u32::MAX, 0.0); 64];
        let squash = 1.0 / path.flat;
        for i in (0..n).step_by(L) {
            // 凑整用的空位借最后一颗的数据，z 记成负数，不画
            let at: [usize; L] = lanes(|k| (i + k).min(n - 1));
            let (s, e) = (at.map(|j| d.src[j]), at.map(|j| d.ends[j]));
            let (r, q) = (at.map(|j| dice(j, 3)), at.map(|j| dice(j, 4)));
            let near = map(|k| r[k][0] * r[k][0]); // 近处的少，远处的多
            let dep = map(|k| {
                if flying {
                    0.05 * r[k][1]
                } else if fresh {
                    leave * r[k][1]
                } else {
                    self.out.at(s[k].0[0], s[k].0[1]) + GRAIN * r[k][1]
                }
            });
            let arr = map(|k| self.into.at(e[k].x, e[k].y) + GRAIN * (0.3 + 0.7 * r[k][2]));
            let inv = map(|k| 1.0 / (arr[k] - dep[k]).max(0.12));
            let (a, b, da, db, mid);
            if path.polar {
                // 角度（圈）与压扁前的半径
                let (x0, y0) = (map(|k| s[k].0[0] - cx), map(|k| (s[k].0[1] - cy) * squash));
                let (x1, y1) = (map(|k| e[k].x - cx), map(|k| (e[k].y - cy) * squash));
                a = map(|k| (x0[k] * x0[k] + y0[k] * y0[k]).sqrt());
                b = map(|k| atan_turn(y0[k], x0[k]));
                da = map(|k| (x1[k] * x1[k] + y1[k] * y1[k]).sqrt() - a[k]);
                // 转大约一圈，都朝同一个方向；界线错开，免得接缝处切出一条直边
                let more = if style == Style::Implode { 1.0 } else { 0.0 };
                db = map(|k| {
                    let v = atan_turn(y1[k], x1[k]) - b[k];
                    let v = if v < 0.0 { v + 1.0 } else { v };
                    if v < 0.42 + 0.16 * q[k][0] || more > 0.0 { v + 1.0 } else { v }
                });
                mid = map(|k| {
                    // 途中按颜色分层：同色的在相近的轨道上，星云才有色带而不是混成灰
                    let c = e[k].rgb;
                    let slot = &mut hues[(c.wrapping_mul(0x9e37_79b1) >> 26) as usize];
                    if slot.0 != c {
                        *slot = (c, hue(c));
                    }
                    let u = clamp01(0.58 * slot.1 + 0.46 * q[k][1]);
                    match style {
                        // 围着那一点飞转的亮盘
                        Style::Implode => rim * (0.02 + 0.24 * u * u),
                        Style::Intro => rim * (0.25 + 0.85 * u),
                        // 越靠中心越密，外缘拖得远
                        _ => rim * (0.06 + 0.94 * u * (0.7 + 0.3 * u)),
                    }
                });
            } else {
                (a, b) = (map(|k| s[k].0[0]), map(|k| s[k].0[1]));
                (da, db) = (map(|k| e[k].x - a[k]), map(|k| e[k].y - b[k]));
                mid = map(|k| (18.0 + 60.0 * near[k]) * if q[k][1] < 0.5 { -1.0 } else { 1.0 });
            }
            for (to, from) in [(&mut d.a, a), (&mut d.b, b), (&mut d.da, da), (&mut d.db, db), (&mut d.mid, mid), (&mut d.dep, dep), (&mut d.inv, inv)] {
                to[i..i + L].copy_from_slice(&from);
            }
            d.z[i..i + L].copy_from_slice(&map(|k| if i + k < n { near[k] } else { -1.0 }));
            d.c0[i..i + L].copy_from_slice(&s.map(|s| s.2));
            d.c1[i..i + L].copy_from_slice(&e.map(|e| e.rgb));
            if flying {
                d.vel[i..i + L].copy_from_slice(&s.map(|s| s.1));
            }
        }
        self.path = path;
    }

    /// t 为开始后的秒数。from、blank、to、dst 同样大小，像素 0xFFRRGGBB，stride 以像素计。
    /// 返回这一帧变动过的矩形 [x, y, w, h]；dst 要在两帧之间保留（开始后的第一帧会整张重写）。
    #[allow(clippy::too_many_arguments)]
    pub fn frame(&mut self, t: f32, from: &[u32], blank: &[u32], to: &[u32], dst: &mut [u32], stride: usize, dark: bool) -> [usize; 4] {
        let (w, h) = (self.w, self.h);
        if w == 0 || h == 0 {
            return [0; 4];
        }
        let need = stride * (h - 1) + w;
        assert!(stride >= w && [from.len(), blank.len(), to.len(), dst.len()].iter().all(|l| *l >= need), "画面比说好的小");
        let p = Pics { from, blank, to, dst, stride };
        #[cfg(target_arch = "x86_64")]
        if self.wide {
            // SAFETY: wide 只在 is_x86_feature_detected!("avx2") 为真时置位。
            return unsafe { frame_avx2(self, t, p, dark) };
        }
        self.draw(t, p, dark)
    }

    #[inline(always)]
    fn draw(&mut self, t: f32, mut p: Pics, dark: bool) -> [usize; 4] {
        let (w, h) = (self.w, self.h);
        let first = self.t < 0.0;
        let t = t.max(0.0);
        let dt = if first { 1.0 / 144.0 } else { (t - self.t).clamp(0.0, 0.1) };
        if first {
            self.diff = differ(&p, w, h);
            for (y, v) in self.plain.iter_mut().enumerate() {
                let row = &p.blank[y * p.stride..][..w];
                *v = row.iter().fold(0, |a, c| a | (c ^ row[0])) == 0;
            }
            if self.dark != dark {
                self.glow.fill(0);
                self.lit = Area::NONE;
            }
            self.dark = dark;
        }
        self.t = t;
        let all = Area([0, 0, w as i32, h as i32]);
        if self.done(t) {
            copy(&mut p, all, |p| p.to);
            let hit = if first { all } else if self.phase == Some(Phase::Solid) { self.drawn } else { self.drawn.join(self.diff) };
            self.glow.fill(0);
            (self.lit, self.drawn, self.phase) = (Area::NONE, Area::NONE, Some(Phase::Solid));
            return rect(hit.fit(w, h));
        }

        self.fade(t, dt);
        let phase = self.phase_at(t);
        // 底图：正在碎、正在凝固时整片都在变，其余时候只补上一帧画过的地方
        let still = self.phase == Some(phase) && matches!(phase, Phase::Void | Phase::Solid);
        let base = if first { all } else if still { Area::NONE } else { self.diff };
        let lit = Area(self.lit.0.map(|v| v.saturating_mul(2))).grow(2).fit(w, h);
        let sheen = self.sheen(t);
        let area = base.join(self.drawn).join(lit).join(sheen.map_or(Area::NONE, |s| self.band(s))).fit(w, h);
        if dark {
            self.compose::<true>(t, phase, sheen, area, lit, &mut p);
        } else {
            self.compose::<false>(t, phase, sheen, area, lit, &mut p);
        }
        let hit = if dark { self.fly::<true>(t, dt, &mut p) } else { self.fly::<false>(t, dt, &mut p) };
        self.drawn = lit.join(hit).join(sheen.map_or(Area::NONE, |s| self.band(s))).fit(w, h);
        self.lit = self.lit.join(Area([hit.0[0].max(0) / 2, hit.0[1].max(0) / 2, hit.0[2].max(0) / 2 + 2, hit.0[3].max(0) / 2 + 2]).fit(w, h));
        self.phase = Some(phase);
        rect(area.join(hit).fit(w, h))
    }

    fn phase_at(&self, t: f32) -> Phase {
        let p = self.style.plan();
        if self.style == Style::Rain {
            return if t < p.land.0 { Phase::Break } else if t < p.land.1 + 0.1 { Phase::Form } else { Phase::Solid };
        }
        if t < p.leave + GRAIN + FADE {
            Phase::Break
        } else if t < p.land.0 {
            Phase::Void
        } else if t < p.land.1 + GRAIN + FADE {
            Phase::Form
        } else {
            Phase::Solid
        }
    }

    /// 扫光现在的位置（沿 x + 0.6y 量）
    fn sheen(&self, t: f32) -> Option<f32> {
        let p = self.style.plan();
        let (a, b) = (p.land.1 + 0.02, p.len);
        if self.style == Style::Rain || t < a {
            return None;
        }
        let u = (t - a) / (b - a);
        Some(-SHEEN + (self.w as f32 + SLOPE * self.h as f32 + 2.0 * SHEEN) * u * (1.4 - 0.4 * u))
    }
    fn band(&self, s: f32) -> Area {
        Area([(s - SHEEN - SLOPE * self.h as f32) as i32 - 1, 0, (s + SHEEN) as i32 + 2, self.h as i32]).fit(self.w, self.h)
    }

    /// 彗尾：向四邻散开一点，再按经过的时间衰减
    #[inline(always)]
    fn fade(&mut self, t: f32, dt: f32) {
        if self.lit.empty() {
            return;
        }
        let gw = self.gw;
        // 收尾时加速熄灭，凝固后不留雾
        let late = clamp01((t - self.style.plan().land.0) / (self.len - self.style.plan().land.0));
        let tau = 0.16 - 0.125 * late;
        let keep = ((-dt / tau).exp() * 256.0) as u16;
        let [x0, y0, x1, y1] = self.lit.grow(1).0;
        let (x0, x1) = (x0.max(0) as usize + 1, (x1.max(0) as usize + 1).min(gw - 1));
        let (y0, y1) = (y0.max(0) as usize + 1, (y1.max(0) as usize + 1).min(self.gh - 1));
        let width = x1.saturating_sub(x0);
        let mut seen = Area::NONE;
        // line 前半是上一行改写前的样子，后半是本行改写前的样子（左右各多一格）
        let (above, now) = self.line.split_at_mut(gw);
        above[..width].fill(0);
        for y in y0..y1 {
            let (head, below) = self.glow.split_at_mut((y + 1) * gw);
            let row = &mut head[y * gw + x0 - 1..][..width + 2];
            let now = &mut now[..width + 2];
            now.copy_from_slice(row);
            let old = bytes(now);
            let (up, down, out) = (bytes(&above[..width]), bytes(&below[x0..][..width]), bytes_mut(&mut row[1..=width]));
            let mut i = 0;
            // 固定长度的小数组，编译器才肯用字节平均指令；行尾不足一组时用短的
            let mut span = [u32::MAX, 0];
            let mut see = |i: usize, n: usize, v: u8| {
                if v != 0 {
                    span = [span[0].min((x0 + i / 4) as u32), (x0 + (i + n) / 4) as u32];
                }
            };
            while i + B <= out.len() {
                see(i, B, spread::<B>(&old[i..], &up[i..], &down[i..], keep, &mut out[i..]));
                i += B;
            }
            while i < out.len() {
                see(i, 4, spread::<4>(&old[i..], &up[i..], &down[i..], keep, &mut out[i..]));
                i += 4;
            }
            self.span[y] = span;
            above[..width].copy_from_slice(&now[1..=width]);
            if span[0] < span[1] {
                seen = seen.join(Area([span[0] as i32 - 1, y as i32 - 1, span[1] as i32 - 1, y as i32]));
            }
        }
        self.lit = seen;
    }

    /// 合成底图，叠上彗尾和扫光
    #[inline(always)]
    fn compose<const DARK: bool>(&mut self, t: f32, phase: Phase, sheen: Option<f32>, area: Area, lit: Area, p: &mut Pics) {
        if area.empty() {
            return;
        }
        let [x0, y0, x1, y1] = area.0.map(|v| v as usize);
        let now = (t * TICK) as i32;
        let grain = (GRAIN * TICK) as i32;
        let fade = (FADE * TICK) as i32;
        let rain = self.style == Style::Rain;
        for y in y0..y1 {
            let o = y * p.stride;
            let row = o + x0..o + x1;
            let d = &mut p.dst[row.clone()];
            let (from, blank, to) = (&p.from[row.clone()], &p.blank[row.clone()], &p.to[row]);
            match phase {
                Phase::Break if rain => d.copy_from_slice(from),
                Phase::Form if rain => {
                    let l = self.style.plan().land;
                    let f = (clamp01((t - l.0) / (l.1 + 0.1 - l.0)) * 256.0) as u32;
                    for (d, (a, b)) in d.iter_mut().zip(from.iter().zip(to)) {
                        *d = mix(*a, *b, f);
                    }
                }
                Phase::Void if self.plain[y] => d.fill(blank[0]),
                Phase::Void => d.copy_from_slice(blank),
                Phase::Solid => d.copy_from_slice(to),
                Phase::Break if self.rerouted => {
                    let f = (clamp01(t / 0.18) * 256.0) as u32;
                    for (d, (a, b)) in d.iter_mut().zip(from.iter().zip(blank)) {
                        *d = mix(*a, *b, f);
                    }
                }
                Phase::Break => dissolve(d, from, blank, &self.out.cols[x0..x1], now - self.out.rows[y], &self.noise[y % TILE * TILE..][..TILE], x0, grain, fade),
                Phase::Form => dissolve(d, blank, to, &self.into.cols[x0..x1], now - self.into.rows[y], &self.noise[y % TILE * TILE..][..TILE], x0, grain, fade),
            }
            if !lit.empty() && y as i32 >= lit.0[1] && (y as i32) < lit.0[3] {
                // 放大一倍叠上去：偶数行列取原值，奇数取相邻平均
                let g = &self.glow[(y / 2 + 1) * self.gw..][..self.gw];
                let g2 = &self.glow[(y / 2 + 1 + (y & 1)) * self.gw..][..self.gw];
                // 这两行彗尾亮着的列，换成画面的列；左边多一列是因为奇数列取左右平均
                let (u, v) = (self.span[y / 2 + 1], self.span[y / 2 + 1 + (y & 1)]);
                let (a, b) = (u[0].min(v[0]).max(2) as usize - 2, u[1].max(v[1]).max(1) as usize - 1);
                let a = (a * 2).min(self.w & !1);
                let b = (b * 2).clamp(a, self.w);
                let half = (b - a).div_ceil(2);
                let line = &mut self.line[..half + 1];
                for (l, (u, v)) in line.iter_mut().zip(g[a / 2 + 1..].iter().zip(&g2[a / 2 + 1..])) {
                    *l = avg(*u, *v);
                }
                // 深色发光（提亮一半），浅色像颜料一样吸光
                let put = |d: u8, g: u8| if DARK { d.saturating_add(g).saturating_add(g >> 1) } else { d.saturating_sub(g) };
                let line = &self.line[..half + 1];
                let (groups, rest) = p.dst[o + a..o + b].as_chunks_mut::<16>();
                let done = groups.len() * 8;
                for (d, i) in groups.iter_mut().zip((0..).step_by(8)) {
                    let l: [u32; 8] = line[i..i + 8].try_into().unwrap();
                    let r: [u32; 8] = line[i + 1..i + 9].try_into().unwrap();
                    let m: [u32; 8] = lanes(|k| avg(l[k], r[k]));
                    let g: [u32; 16] = lanes(|k| if k & 1 == 0 { l[k / 2] } else { m[k / 2] });
                    for (d, g) in bytes_mut(d).as_chunks_mut::<B>().0.iter_mut().zip(bytes(&g).as_chunks::<B>().0) {
                        *d = lanes(|i| put(d[i], g[i]));
                    }
                }
                for (k, d) in rest.iter_mut().enumerate() {
                    let l = line[done + k / 2];
                    let g = if k & 1 == 0 { l } else { avg(l, line[done + k / 2 + 1]) };
                    for (d, g) in bytes_mut(std::slice::from_mut(d)).iter_mut().zip(g.to_ne_bytes()) {
                        *d = put(*d, g);
                    }
                }
            }
            if let Some(s) = sheen {
                let mid = s - SLOPE * y as f32;
                let a = ((mid - SHEEN).max(0.0) as usize).min(self.w);
                let b = ((mid + SHEEN).max(0.0) as usize).min(self.w);
                for x in a..b {
                    if p.to[o + x] != p.blank[o + x] {
                        let k = 1.0 - (x as f32 - mid).abs() / SHEEN;
                        p.dst[o + x] = mix(p.dst[o + x], 0xffff_ffff, (k * k * 150.0) as u32);
                    }
                }
            }
        }
    }

    /// 算出每颗粒子的位置，画亮点、留彗尾；返回碰过的范围
    #[inline(always)]
    fn fly<const DARK: bool>(&mut self, t: f32, dt: f32, p: &mut Pics) -> Area {
        let mut ink = Ink { dst: p.dst, stride: p.stride, glow: &mut self.glow, gw: self.gw, w: self.w as i32, h: self.h as i32 };
        // 每 1/144 秒留一个脚印，落在上一帧到这一帧之间的随机处：掉帧时多留几个，彗尾一样连得上
        let steps = ((dt * 144.0 + 0.5) as usize).clamp(1, 6);
        let seed = (t * 4096.0) as i32;
        let mut hit = Area::NONE;
        let time = t + self.lead;
        let d = &mut self.dots;
        // 每颗的亮点中心范围（1/16 像素），连同上一帧的位置
        let (mut lo_x, mut lo_y, mut hi_x, mut hi_y) = ([i32::MAX; L], [i32::MAX; L], [i32::MIN; L], [i32::MIN; L]);
        for i in (0..d.a.len()).step_by(L) {
            let s = self.path.at(d, i, time);
            let lum = s.lum;
            if lum.map(f32::to_bits).iter().fold(0, |a, b| a | b) == 0 {
                continue;
            }
            let x: [i32; L] = lanes(|k| to_int((s.x[k] * 16.0).clamp(-16000.0, 32000.0)));
            let y: [i32; L] = lanes(|k| to_int((s.y[k] * 16.0).clamp(-16000.0, 32000.0)));
            let (c0, c1) = (&d.c0[i..i + L], &d.c1[i..i + L]);
            let hue: [u32; L] = lanes(|k| mix(c0[k], c1[k], to_int(s.mix[k] * 256.0) as u32));
            let glint: [u32; L] = lanes(|k| to_int(clamp01(lum[k] * 1.5) * 256.0) as u32);
            let tail: [u32; L] = lanes(|k| mix(0, tint::<DARK>(hue[k]), to_int(clamp01(lum[k] * s.tail[k] * 1.7) * 256.0) as u32) >> SOAK & SOAKED);
            let head: [u32; L] = lanes(|k| if DARK { mix(hue[k], 0xffff_ffff, 16 + to_int(clamp01(s.big[k]) * 90.0) as u32) } else { hue[k] } | 0xff00_0000);

            let [lx, ly] = &mut d.last;
            let (lx, ly) = (&mut lx[i..i + L], &mut ly[i..i + L]);
            // 刚出发的没有上一帧
            let px: [i32; L] = lanes(|k| if lx[k] == i16::MIN { x[k] } else { lx[k] as i32 });
            let py: [i32; L] = lanes(|k| if lx[k] == i16::MIN { y[k] } else { ly[k] as i32 });
            let on = |k: usize| lum[k] > 0.0;
            for k in 0..L {
                lx[k] = if on(k) { x[k] as i16 } else { i16::MIN };
                ly[k] = y[k] as i16;
            }
            for (v, p, lo, hi) in [(&x, &px, &mut lo_x, &mut hi_x), (&y, &py, &mut lo_y, &mut hi_y)] {
                *lo = lanes(|k| if on(k) { lo[k].min(v[k]).min(p[k]) } else { lo[k] });
                *hi = lanes(|k| if on(k) { hi[k].max(v[k]).max(p[k]) } else { hi[k] });
            }
            for q in 0..steps {
                let at: [u32; L] = lanes(|k| {
                    let f = ((i + k) as i32 * 97 + seed * 57 + q as i32 * 151) & 255;
                    ink.cell(x[k] + (((px[k] - x[k]) * f) >> 8), y[k] + (((py[k] - y[k]) * f) >> 8), on(k))
                });
                for k in 0..L {
                    ink.trail(at[k], tail[k]);
                }
            }
            let at: [u32; L] = lanes(|k| ink.spot(x[k], y[k], on(k)));
            let part: [u32; L] = lanes(|k| (y[k] as u32 & 15) * 16 + (x[k] as u32 & 15));
            for k in 0..L {
                ink.head(at[k], part[k], head[k], glint[k], s.big[k] > 1.0);
            }
        }
        let min = |v: &[i32; L]| v.iter().fold(i32::MAX, |a, b| a.min(*b));
        let max = |v: &[i32; L]| v.iter().fold(i32::MIN, |a, b| a.max(*b));
        if min(&lo_x) <= max(&hi_x) {
            hit = Area([(min(&lo_x) >> 4) - 1, (min(&lo_y) >> 4) - 1, (max(&hi_x) >> 4) + 3, (max(&hi_y) >> 4) + 3]);
        }
        for (i, r) in self.rain.iter().enumerate() {
            let c = tint::<DARK>(r.rgb);
            let solid = if DARK { mix(r.rgb, 0xff_ffff, 90) } else { r.rgb } | 0xff00_0000;
            let s = t - r.at;
            if s < 0.0 {
                continue;
            }
            let mut put = |x: f32, y: f32, l: f32, long: f32, big: bool| {
                let (fx, fy) = ((x * 16.0) as i32, (y * 16.0) as i32);
                ink.head(ink.spot(fx, fy, true), (fy as u32 & 15) * 16 + (fx as u32 & 15), solid, (clamp01(l) * 256.0) as u32, big);
                let n = (long / 2.0) as i32 + 1;
                for q in 0..n {
                    ink.trail(ink.cell(fx, fy - q * 32, true), mix(0, c, (clamp01(l) * 170.0) as u32) >> SOAK & SOAKED);
                }
                hit = hit.join(Area([x as i32 - 2, (y - long) as i32 - 2, x as i32 + 4, y as i32 + 4]));
            };
            if s < r.fall {
                let u = s / r.fall;
                let top = -8.0 - 40.0 * rnd(i, 11);
                let speed = 2.0 * (r.y - top) / r.fall * u;
                put(r.x, top + (r.y - top) * u * u, 1.0, (speed * dt).min(60.0), true);
            } else {
                // 落点一闪，溅起两粒
                let s = s - r.fall;
                let l = 1.0 - s / 0.24;
                if l > 0.0 {
                    put(r.x, r.y, l * l, 0.0, true);
                    for q in 0..2 {
                        let vx = 260.0 * (rnd(i * 2 + q, 12) - 0.5);
                        let vy = -80.0 - 150.0 * rnd(i * 2 + q, 13);
                        put(r.x + vx * s, r.y + vy * s + 450.0 * s * s, l * 0.9, 0.0, false);
                    }
                }
            }
        }
        hit.fit(self.w, self.h)
    }
}

/// 深色下发的光是本色的霓虹版；浅色下是要吸掉的光：只吸本色缺的通道，叠得再多也是更浓的本色，不发灰
#[inline(always)]
fn tint<const DARK: bool>(c: u32) -> u32 {
    let (r, g, b) = (c >> 16 & 255, c >> 8 & 255, c & 255);
    let m = if r > g { r } else { g };
    let m = if m > b { m } else { b };
    if DARK {
        // 去掉大半的灰，再提到最亮：同一色相的霓虹色
        let lo = if r < g { r } else { g };
        let lo = (if lo < b { lo } else { b }) * 3 / 4;
        let gain = 256.0 * 300.0 / (m - lo + 60) as f32;
        let up = |v: u32| ((v - lo) * to_int(gain) as u32) >> 8;
        return up(r) << 16 | up(g) << 8 | up(b);
    }
    let k = (255 - m) / 2;
    (m - r + k) << 16 | (m - g + k) << 8 | (m - b + k)
}

/// 一批粒子此刻的样子
struct Spot {
    x: Batch,
    y: Batch,
    lum: Batch,
    tail: Batch,
    big: Batch,
    mix: Batch,
}

/// 一批粒子的参数和进度
struct Trip {
    a: Batch,
    b: Batch,
    da: Batch,
    db: Batch,
    mid: Batch,
    z: Batch,
    /// 角度走完的比例、半径走完的比例（会冲过 1）、在路上的程度（两头为 0 且平滑）
    turn: Batch,
    push: Batch,
    on: Batch,
}

/// 每一步单独一个小循环：循环体短，处理器能同时推进好几组；全塞进一个循环要慢一倍
impl Path {
    #[inline(always)]
    fn at(&self, d: &Dots, i: usize, t: f32) -> Spot {
        let col = |v: &Vec<f32>| -> Batch { v[i..i + L].try_into().unwrap() };
        let (dep, inv) = (&d.dep[i..i + L], &d.inv[i..i + L]);
        let v = map(|k| (t - dep[k]) * inv[k]);
        let u = map(|k| clamp01(v[k]));
        // 起步慢、收尾快；left 是剩下的路
        let left = map(|k| 1.0 - u[k] * u[k] * (2.0 - u[k]));
        // 半径（或高度）略微冲过头再弹回
        const BACK: f32 = 1.1;
        let go = Trip {
            a: col(&d.a),
            b: col(&d.b),
            da: col(&d.da),
            db: col(&d.db),
            mid: col(&d.mid),
            z: col(&d.z),
            turn: map(|k| 1.0 - left[k] * left[k] * left[k]),
            push: map(|k| 1.0 - left[k] * left[k] * ((BACK + 1.0) * left[k] - BACK)),
            on: map(|k| {
                let q = 4.0 * u[k] * (1.0 - u[k]);
                q * q * (3.0 - 2.0 * q)
            }),
        };
        let [mut x, mut y, depth] = if self.polar { self.orbit(&go, t) } else { self.fountain(&go, t) };
        if d.turned {
            let c = clamp01(1.0 - t / 0.35);
            let k = t * c * c;
            for ((x, y), v) in x.iter_mut().zip(&mut y).zip(&d.vel[i..i + L]) {
                *x += v[0] * k;
                *y += v[1] * k;
            }
        }
        let z = &go.z;
        // 出发时亮起，落位一闪后熄灭
        let env = map(|k| clamp01(v[k] * 14.0) * clamp01(1.0 - (v[k] - 1.0) * 8.0));
        let flash = map(|k| clamp01(1.0 - (v[k] - 1.0).abs() * 12.0));
        let lum = map(|k| {
            let l = env[k] * (0.34 + 0.5 * z[k] + 0.30 * depth[k] + 0.5 * flash[k]);
            let l = if l < 0.0 { 0.0 } else { l };
            if z[k] < 0.0 { 0.0 } else { l }
        });
        Spot { x, y, lum, tail: map(|k| 0.35 + 0.65 * go.on[k]), big: map(|k| z[k] * 1.1 + 0.35 * depth[k]), mix: map(|k| clamp01(2.2 * u[k] - 0.25)) }
    }
    /// 绕中心的漩涡：x、y、远近
    #[inline(always)]
    fn orbit(&self, d: &Trip, t: f32) -> [Batch; 3] {
        let r = map(|k| {
            let r = d.a[k] + d.da[k] * d.push[k];
            r + (d.mid[k] - r) * d.on[k] * self.pull
        });
        // 内圈多转一些
        let f = map(|k| d.b[k] + d.db[k] * d.turn[k] + d.on[k] * self.shear * (1.0 - r[k] * self.inv_r));
        // 再向两条旋臂聚拢。每颗的聚拢程度不同，臂才有柔和的边
        let arm = map(|k| sin_turn(2.0 * (f[k] - 0.5 * t) + 1.5 * r[k] * self.inv_r));
        let f = map(|k| f[k] + d.on[k] * (0.05 * d.z[k] - self.arms * (0.8 + 0.4 * d.z[k]) * arm[k]));
        let s = map(|k| sin_turn(f[k]));
        let c = map(|k| cos_turn(f[k]));
        // 圆盘斜着看：下半圈近，上半圈远
        let depth = map(|k| s[k] * d.on[k]);
        let r = map(|k| r[k] * (1.0 + 0.16 * depth[k]));
        let x = map(|k| self.cx + r[k] * c[k]);
        let y = map(|k| self.cy + r[k] * s[k] * self.flat + (d.z[k] - 0.33) * self.thick * d.on[k]);
        [x, y, depth]
    }
    /// 从底部喷上来
    #[inline(always)]
    fn fountain(&self, d: &Trip, t: f32) -> [Batch; 3] {
        let sway = map(|k| sin_turn(0.9 * t + 0.0021 * d.a[k] + 0.3 * d.z[k]));
        let x = map(|k| d.a[k] + d.da[k] * d.turn[k] + d.mid[k] * d.on[k] * sway[k]);
        let y = map(|k| d.b[k] + d.db[k] * d.push[k] - d.on[k] * (20.0 + 50.0 * d.z[k]));
        [x, y, map(|k| (d.z[k] - 0.4) * d.on[k])]
    }
}

/// 往画面和彗尾上点墨。坐标是 1/16 像素
struct Ink<'a> {
    dst: &'a mut [u32],
    stride: usize,
    glow: &'a mut [u32],
    gw: usize,
    w: i32,
    h: i32,
}
impl Ink<'_> {
    /// 彗尾里的格子；画布外的一律记到左上角那格，它在边圈的角上，永远不会被读到
    #[inline(always)]
    fn cell(&self, x: i32, y: i32, on: bool) -> u32 {
        let (x, y) = (x >> 5, y >> 5);
        let inside = on & (x >= 0) & (y >= 0) & (x * 2 < self.w) & (y * 2 < self.h);
        if inside { ((y + 1) * self.gw as i32 + x + 1) as u32 } else { 0 }
    }
    /// 向颜色靠拢 1/2^SOAK（c 是已经右移过的颜色）：叠得再密也只是更浓的本色，不会冲成白或糊成黑
    #[inline(always)]
    fn trail(&mut self, at: u32, c: u32) {
        if let Some(g) = self.glow.get_mut(at as usize) {
            *g = *g - (*g >> SOAK & SOAKED) + c;
        }
    }
    /// 2×2 亮点左上角在画面里的下标；离边不到一圈的不画，记成 u32::MAX
    #[inline(always)]
    fn spot(&self, x: i32, y: i32, on: bool) -> u32 {
        let (x, y) = (x >> 4, y >> 4);
        let inside = on & (x >= 1) & (y >= 1) & (x + 2 < self.w) & (y + 2 < self.h);
        if inside { (y * self.stride as i32 + x) as u32 } else { u32::MAX }
    }
    /// 按小数位置分到 2×2 个像素；big 的四周再加一圈，画成小十字星
    #[inline(always)]
    fn head(&mut self, at: u32, part: u32, c: u32, lum: u32, big: bool) {
        if at == u32::MAX {
            return;
        }
        let o = at as usize;
        let Some(two) = self.dst.get_mut(o..o + self.stride + 2) else { return };
        let (top, bottom) = two.split_at_mut(self.stride);
        let (top, bottom) = (&mut top[..2], &mut bottom[..2]);
        let w = &WEIGHTS[part as usize & 255];
        let old = [top[0], top[1], bottom[0], bottom[1]];
        let new = dab(old, c, lum, w);
        top.copy_from_slice(&new[..2]);
        bottom.copy_from_slice(&new[2..]);
        if big {
            for q in [o - self.stride, o - 1, o + 2, o + 2 * self.stride] {
                if let Some(a) = self.dst.get_mut(q) {
                    *a = dab([*a; 4], c, lum, &[90; 4])[0];
                }
            }
        }
    }
}

/// 2×2 个像素各得多少，合计 256；下标是小数位置 y×16+x
static WEIGHTS: [[u16; 4]; 256] = {
    let mut t = [[0; 4]; 256];
    let mut i = 0;
    while i < 256 {
        let (x, y) = (i as u16 % 16, i as u16 / 16);
        t[i] = [(16 - x) * (16 - y), x * (16 - y), (16 - x) * y, x * y];
        i += 1;
    }
    t
};

/// 四个像素按权重覆盖上颜色 c。lum 0..=256
#[inline(always)]
fn dab(d: [u32; 4], c: u32, lum: u32, w: &[u16; 4]) -> [u32; 4] {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 是 x86-64 的基线；只在寄存器和本地数组之间搬 16 字节，长度相符。
    unsafe {
        use std::arch::x86_64::*;
        let zero = _mm_setzero_si128();
        let c = _mm_unpacklo_epi8(_mm_set1_epi32(c as i32), zero);
        let f = _mm_loadl_epi64(w.as_ptr().cast());
        let f = _mm_srli_epi16::<8>(_mm_mullo_epi16(f, _mm_set1_epi16(lum as i16)));
        let f = _mm_unpacklo_epi16(f, f);
        let (f0, f1) = (_mm_unpacklo_epi32(f, f), _mm_unpackhi_epi32(f, f));
        let d = _mm_loadu_si128(d.as_ptr().cast());
        let (c0, c1) = (_mm_mullo_epi16(c, f0), _mm_mullo_epi16(c, f1));
        let one = _mm_set1_epi16(256);
        let d0 = _mm_mullo_epi16(_mm_unpacklo_epi8(d, zero), _mm_sub_epi16(one, f0));
        let d1 = _mm_mullo_epi16(_mm_unpackhi_epi8(d, zero), _mm_sub_epi16(one, f1));
        let v = _mm_packus_epi16(_mm_srli_epi16::<8>(_mm_add_epi16(d0, c0)), _mm_srli_epi16::<8>(_mm_add_epi16(d1, c1)));
        let mut o = [0u32; 4];
        _mm_storeu_si128(o.as_mut_ptr().cast(), v);
        o
    }
    #[cfg(not(target_arch = "x86_64"))]
    dab_plain(d, c, lum, w)
}
/// dab 的可移植写法，结果逐位相同（有测试）
#[cfg(any(test, not(target_arch = "x86_64")))]
fn dab_plain(d: [u32; 4], c: u32, lum: u32, w: &[u16; 4]) -> [u32; 4] {
    lanes(|i| mix(d[i], c, w[i] as u32 * lum >> 8))
}

const B: usize = 32;
/// 一小段彗尾：与四邻平均后按 keep/256 变暗；返回非零表示还有亮的。old 比 out 左右各多一个像素
#[inline(always)]
fn spread<const N: usize>(old: &[u8], up: &[u8], down: &[u8], keep: u16, out: &mut [u8]) -> u8 {
    let get = |v: &[u8], o: usize| -> [u8; N] { v[o..o + N].try_into().unwrap() };
    let mean = |a: [u8; N], b: [u8; N]| -> [u8; N] { lanes(|i| ((a[i] as u16 + b[i] as u16 + 1) >> 1) as u8) };
    let around = mean(mean(get(old, 0), get(old, 8)), mean(get(up, 0), get(down, 0)));
    let v = mean(get(old, 4), around);
    let v: [u8; N] = lanes(|i| ((v[i] as u16 * keep) >> 8) as u8);
    out[..N].copy_from_slice(&v);
    v.iter().fold(0, |a, b| a | b)
}

/// 从 a 过渡到 b：每个像素在自己的时刻（列、行、颗粒三者相加）换过去
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn dissolve(d: &mut [u32], a: &[u32], b: &[u32], key: &[i32], now: i32, noise: &[u8], x0: usize, grain: i32, fade: i32) {
    let gain = 256 * 256 / fade;
    let n = d.len();
    let mut i = 0;
    while i < n {
        // 噪声贴片横向循环，按贴片边界切段；整段还没开始或已经换完的直接拷贝
        let nx = (x0 + i) % TILE;
        let r = i..n.min(i + TILE - nx);
        i = r.end;
        let (d, a, b, key) = (&mut d[r.clone()], &a[r.clone()], &b[r.clone()], &key[r]);
        let (lo, hi) = key.iter().fold((i32::MAX, i32::MIN), |(l, h), k| (l.min(*k), h.max(*k)));
        if now <= lo {
            d.copy_from_slice(a);
            continue;
        }
        if now - hi > grain + fade {
            d.copy_from_slice(b);
            continue;
        }
        // 每像素的进度 0..=255 复制到四个字节，混合就能按字节做
        let mut f = [0u32; TILE];
        let noise = &noise[nx..nx + d.len()];
        for (f, (key, noise)) in f.iter_mut().zip(key.iter().zip(noise)) {
            let v = ((now - key - ((*noise as i32 * grain) >> 8)) * gain) >> 8;
            *f = v.clamp(0, 255) as u32 * 0x0101_0101;
        }
        let f = &bytes(&f)[..d.len() * 4];
        for ((d, f), (a, b)) in bytes_mut(d).iter_mut().zip(f).zip(bytes(a).iter().zip(bytes(b))) {
            let f = *f as u16 + (*f >> 7) as u16; // 0..=256，两端精确
            *d = ((*a as u16 * (256 - f) + *b as u16 * f) >> 8) as u8;
        }
    }
}

fn copy(p: &mut Pics, a: Area, f: impl for<'b> Fn(&Pics<'b>) -> &'b [u32]) {
    let src = f(p);
    let [x0, y0, x1, y1] = a.0.map(|v| v as usize);
    for y in y0..y1 {
        let r = y * p.stride + x0..y * p.stride + x1;
        p.dst[r.clone()].copy_from_slice(&src[r]);
    }
}

/// 三张图不全相同的范围
fn differ(p: &Pics, w: usize, h: usize) -> Area {
    let mut a = Area::NONE;
    for y in 0..h {
        let r = y * p.stride..y * p.stride + w;
        let (f, b, t) = (&p.from[r.clone()], &p.blank[r.clone()], &p.to[r]);
        if f == b && b == t {
            continue;
        }
        let ne = |x: &usize| f[*x] != b[*x] || b[*x] != t[*x];
        let x0 = (0..w).find(ne).unwrap_or(0);
        let x1 = (0..w).rev().find(ne).unwrap_or(0);
        a = a.join(Area([x0 as i32, y as i32, x1 as i32 + 1, y as i32 + 1]));
    }
    a
}

fn rect(a: Area) -> [usize; 4] {
    if a.empty() {
        return [0; 4];
    }
    let [x0, y0, x1, y1] = a.0.map(|v| v as usize);
    [x0, y0, x1 - x0, y1 - y0]
}

fn detect() -> bool {
    #[cfg(target_arch = "x86_64")]
    return is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn launch_avx2(fx: &mut Fx, to: &[Dot], style: Style, origin: (f32, f32), flying: bool, now: f32) {
    fx.launch(to, style, origin, flying, now)
}
/// 与 draw 是同一份代码，只是允许编译器用 AVX2
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn frame_avx2(fx: &mut Fx, t: f32, p: Pics, dark: bool) -> [usize; 4] {
    fx.draw(t, p, dark)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Style; 5] = [Style::Intro, Style::Swirl, Style::Rise, Style::Rain, Style::Implode];

    /// from、blank、to 三张图和 to 上的点；右边留 pad 列不属于画布
    struct Set {
        stride: usize,
        from: Vec<u32>,
        blank: Vec<u32>,
        to: Vec<u32>,
        dots: Vec<Dot>,
    }
    fn set(w: usize, h: usize, pad: usize) -> Set {
        let stride = w + pad;
        let at = |f: &dyn Fn(usize, usize) -> bool, c: u32| -> Vec<u32> {
            (0..stride * h).map(|i| if i % stride < w && f(i % stride, i / stride) { c | 0xff00_0000 } else { 0xff19_1919 }).collect()
        };
        let from = at(&|x, y| x / 7 % 2 == 0 && y > h / 3, 0x338ced);
        let to = at(&|x, y| x / 9 % 2 == 0 && y / 9 % 2 == 0, 0xe76624);
        let dots = (0..stride * h).filter(|i| to[*i] != 0xff19_1919).map(|i| Dot { x: (i % stride) as f32, y: (i / stride) as f32, rgb: 0xe76624 }).collect();
        Set { stride, from, blank: at(&|_, _| false, 0), to, dots }
    }
    fn run(fx: &mut Fx, s: &Set, from: &[u32], dst: &mut [u32], dark: bool, until: f32) -> f32 {
        let mut t = 0.0;
        loop {
            fx.frame(t, from, &s.blank, &s.to, dst, s.stride, dark);
            if t >= until || fx.done(t) {
                return t;
            }
            t += 0.013;
        }
    }

    #[test]
    fn ends_exactly_on_target() {
        for (w, h, n) in [(200, 90, 1500), (131, 77, 40), (64, 64, 0), (3, 2, 9), (1, 1, 5), (0, 0, 5), (2, 50, 20)] {
            for style in ALL {
                for dark in [true, false] {
                    let s = set(w, h, 5);
                    let mut fx = Fx::new(w, h, n);
                    assert_eq!(fx.size(), (w, h));
                    // 画布外的列不许碰
                    let mut dst = vec![7; s.stride * h];
                    for dots in [&s.dots[..], &[]] {
                        fx.start(dots, style, (w as f32 / 3.0, 5.0));
                        run(&mut fx, &s, &s.from, &mut dst, dark, 9.0);
                        for (i, p) in dst.iter().enumerate() {
                            assert_eq!(*p, if i % s.stride < w { s.to[i] } else { 7 }, "{style:?} {w}x{h} 第 {i} 个");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wild_input_stays_inside() {
        let s = set(120, 60, 3);
        let odd = [f32::NAN, f32::INFINITY, -1e30, 1e30, -50.0, 119.9, 120.0, 400.0];
        let dots: Vec<Dot> = odd.iter().flat_map(|x| odd.iter().map(|y| Dot { x: *x, y: *y, rgb: 0xffff_ffff })).collect();
        let mut fx = Fx::new(120, 60, 700);
        let mut dst = s.from.clone();
        for style in ALL {
            fx.start(&dots, style, (f32::NAN, 1e20));
            run(&mut fx, &s, &s.from, &mut dst, true, 0.5);
            fx.start(&s.dots, style, (-900.0, 900.0));
            run(&mut fx, &s, &s.from, &mut dst, false, 9.0);
        }
    }

    /// 某一刻全部粒子的 x、y，各自排序
    fn places(fx: &Fx, t: f32) -> [Vec<f32>; 2] {
        let (mut x, mut y) = (Vec::new(), Vec::new());
        for i in (0..fx.dots.a.len()).step_by(L) {
            let s = fx.path.at(&fx.dots, i, t);
            for k in (0..L).filter(|k| fx.dots.z[i + k] >= 0.0) {
                x.push(s.x[k]);
                y.push(s.y[k]);
            }
        }
        x.sort_by(f32::total_cmp);
        y.sort_by(f32::total_cmp);
        [x, y]
    }
    #[test]
    fn restart_does_not_jump() {
        for next in [Style::Swirl, Style::Intro, Style::Rise, Style::Implode] {
            let s = set(400, 160, 0);
            let mut fx = Fx::new(400, 160, 3000);
            let mut dst = s.from.clone();
            fx.start(&s.dots, Style::Swirl, (0.0, 0.0));
            run(&mut fx, &s, &s.from, &mut dst, true, 9.0);
            fx.start(&s.dots, Style::Swirl, (0.0, 0.0));
            let t = run(&mut fx, &s, &s.from, &mut dst, true, 0.45);
            let old = places(&fx, t);
            fx.start(&s.dots, next, (300.0, 40.0));
            let new = places(&fx, 0.0);
            for (a, b) in old.iter().flatten().zip(new.iter().flatten()) {
                assert!((a - b).abs() < 0.05, "{next:?} 跳了 {a} → {b}");
            }
            // 紧接着的一帧也只走了一小步
            let soon = places(&fx, 1.0 / 144.0);
            let far = old.iter().flatten().zip(soon.iter().flatten()).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(far < 20.0, "{next:?} 第一帧走了 {far}");
        }
    }

    #[test]
    fn landing_is_exact() {
        let s = set(400, 160, 0);
        for style in [Style::Swirl, Style::Intro, Style::Rise, Style::Implode] {
            let mut fx = Fx::new(400, 160, s.dots.len());
            fx.start(&s.dots, style, (300.0, 40.0));
            let [x, _] = places(&fx, 5.0);
            let mut want: Vec<f32> = s.dots.iter().map(|d| d.x).collect();
            want.sort_by(f32::total_cmp);
            assert!(x.iter().zip(&want).all(|(a, b)| (a - b).abs() < 0.05), "{style:?}");
        }
    }

    #[test]
    fn both_builds_agree() {
        if !detect() {
            return;
        }
        for dark in [true, false] {
            for style in ALL {
                let s = set(301, 143, 2);
                let mut fx = [Fx::new(301, 143, 2500), Fx::new(301, 143, 2500)];
                fx[1].wide = false;
                let mut dst = [s.from.clone(), s.from.clone()];
                // 走完一遍，再起一遍并在半路改道
                for (st, until) in [(Style::Swirl, 9.0), (style, 0.4), (style, 9.0)] {
                    let from = if until > 1.0 { dst[0].clone() } else { s.from.clone() };
                    fx.iter_mut().for_each(|f| f.start(&s.dots, st, (50.0, 20.0)));
                    let mut t = 0.0;
                    while t < until {
                        let r: Vec<_> = fx.iter_mut().zip(&mut dst).map(|(f, d)| f.frame(t, &from, &s.blank, &s.to, d, s.stride, dark)).collect();
                        assert_eq!(r[0], r[1]);
                        assert!(dst[0] == dst[1], "{style:?} t={t}");
                        if fx[0].done(t) {
                            break;
                        }
                        t += 0.011;
                    }
                }
            }
        }
    }

    #[test]
    fn dab_matches_plain() {
        for i in 0..5000 {
            let r = |k: u32| hash(i * 8 + k);
            let (d, w) = ([r(0), r(1), r(2), r(3)], &WEIGHTS[r(4) as usize & 255]);
            assert_eq!(dab(d, r(5), r(6) % 257, w), dab_plain(d, r(5), r(6) % 257, w));
        }
    }

    #[test]
    fn rect_covers_every_change() {
        for style in ALL {
            let s = set(260, 120, 4);
            let mut fx = Fx::new(260, 120, 1200);
            let mut dst = s.from.clone();
            fx.start(&s.dots[..200], style, (200.0, 30.0));
            // 步子故意不匀，还有一次跳过整段
            for t in [0.0, 0.01, 0.03, 0.1, 0.11, 0.3, 0.32, 0.5, 0.7, 0.72, 0.9, 0.91, 0.93, 1.0, 1.05, 2.0, 2.1] {
                let old = dst.clone();
                let [x, y, w, h] = fx.frame(t, &s.from, &s.blank, &s.to, &mut dst, s.stride, true);
                for i in (0..dst.len()).filter(|i| old[*i] != dst[*i]) {
                    let (px, py) = (i % s.stride, i / s.stride);
                    assert!(px >= x && px < x + w && py >= y && py < y + h, "{style:?} t={t} 漏了 {px},{py}");
                }
            }
        }
    }

    #[test]
    fn rain_never_shows_blank() {
        let mut s = set(200, 90, 0);
        s.blank.fill(0xffff_00ff);
        let mut fx = Fx::new(200, 90, 500);
        let mut dst = s.from.clone();
        fx.start(&s.dots[..100], Style::Rain, (0.0, 0.0));
        let mut t = 0.0;
        while !fx.done(t) {
            fx.frame(t, &s.from, &s.blank, &s.to, &mut dst, s.stride, true);
            assert!(!dst.contains(&0xffff_00ff));
            t += 0.01;
        }
    }

    #[test]
    fn memory_stays_small() {
        let s = set(960, 330, 0);
        let mut fx = Fx::new(960, 330, 20_000);
        let mut dst = s.from.clone();
        // 半路改道用到的列最多
        for _ in 0..3 {
            fx.start(&s.dots, Style::Swirl, (0.0, 0.0));
            run(&mut fx, &s, &s.from, &mut dst, true, 0.3);
        }
        fn size<T>(v: &Vec<T>) -> usize {
            v.capacity() * size_of::<T>()
        }
        let d = &fx.dots;
        let cols: usize = [&d.a, &d.b, &d.da, &d.db, &d.mid, &d.dep, &d.inv, &d.z].iter().map(|v| size(v)).sum();
        let rest = size(&d.c0) + size(&d.c1) + size(&d.vel) + size(&d.src) + size(&d.ends) + size(&d.spare) + size(&d.order) + size(&d.keys);
        let all = cols + rest + size(&d.last[0]) * 2 + size(&fx.draft) + size(&fx.glow) + size(&fx.line) + size(&fx.span) + size(&fx.noise);
        println!("引擎内存 {all} 字节");
        assert!(all <= 3_000_000, "{all}");
    }
}

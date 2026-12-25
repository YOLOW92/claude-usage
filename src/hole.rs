//! 黑洞用量图的实时渲染引擎，只依赖 std。
//!
//! 画面里的东西都有含义：盘面一圈是一个会话，绕着转的恒星是正在跑的会话，恒星被扯进盘里是来了一次回复。
//!
//! 做法（从慢到快三层）：
//! 1. `new`：史瓦西光线只和撞击参数 b、走过的角度 ψ 有关，积分成一张 u(b, ψ) 小表（u = 1/r）。
//! 2. 大小变化时：每个像素 4 个采样点查这张表，得到穿过盘面的半径和角度，存成 `Block`（8 个像素一块）。
//! 3. 每帧：按 8 行一条从上到下画，工作内存都在 L2 里。先画盘面（从前往后叠），再把背后的恒星、星点垫在下面，
//!    最后画气流和身前的恒星，加柔光、色调映射、抖动。
//!
//! 长度单位都是黑洞质量 M。所有逐像素的代码写在泛型 `Lanes` 上，AVX2 和可移植版是同一份源码，结果逐位相同。
#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]
use std::f32::consts::{PI, TAU};
use std::ops::{Add, Div, Mul, Sub};

/// glibc 2.43 给单精度的 asinf、atan2f 换了新符号，直接用的话编出来的程序在旧系统上打不开；走双精度就没有这个问题
trait Old {
    fn atan2_(self, x: f32) -> f32;
    fn asin_(self) -> f32;
}
impl Old for f32 {
    fn atan2_(self, x: f32) -> f32 { (self as f64).atan2(x as f64) as f32 }
    fn asin_(self) -> f32 { (self as f64).asin() as f32 }
}

// ───────────────────────────── 场景常数 ─────────────────────────────
const R_IN: f32 = 5.2; // 盘面内缘
const R_OUT: f32 = 11.4; // 盘面外缘
const B_CRIT: f32 = 5.196_152; // 光子环的撞击参数 3√3
const B_DISK: f32 = 13.2; // 盘面的像不会超出这个半径
const SPAN: f32 = 45.5; // 画面半宽
const ASPECT: f32 = 960.0 / 300.0; // 画布比这更扁时按高度定大小，恒星轨道不会出界
/// 镜头绕着黑洞缓缓游动：视线和盘面法线的夹角、画面歪多少，各自的中间值、摆幅（弧度）和一个来回多少秒
const INC: (f32, f32, f64) = (72.0 * PI / 180.0, 5.5 * PI / 180.0, 46.0);
const ROLL: (f32, f32, f64) = (-0.08, 0.045, 71.0);
const EYE: f32 = 68.0; // 近大远小用的相机距离
const SPIN: f32 = 6.5; // 盘面角速度 SPIN·r^-1.5
const ORBIT: f32 = 10.5; // 恒星角速度 ORBIT·r^-1.5：里圈十几秒一圈，外圈一分钟
const WIDE: f32 = 2.05; // 恒星轨道左右拉长多少；越靠近盘越圆
const SINK: f32 = 2.7; // 恒星从失稳到流干用多少秒
const DRY: f32 = 1.3; // 之后气流的尾巴走完用多少秒
const EBB: f32 = 0.72; // 掉到这时恒星快没了，气流的尾巴开始收尖
const NO_RETURN: f32 = 0.9; // 过了这么多秒就拉不回来了，会话再跑起来算新的一颗
const PLUNGE: f32 = 1.5; // 行星掉进恒星用多少秒
const COME: f32 = 4.2; // 新恒星从画面外飞来、被捕获到自己的轨道上用多少秒
const SWING: f32 = 3.7; // 被捕获时绕着黑洞甩过多少弧度
const SKY: f32 = 22.0; // 背景星点在黑洞后方多远

pub const MAX_STARS: usize = 12;
/// 每颗恒星的轨道：半径、两个方向的倾角（度）。半径拉得开，转得快慢才分明；先来的几颗里外错开。第一个倾角接近 16° 时会从黑洞正后方经过
const ORBITS: [(f32, f32, f32); MAX_STARS] = [
    (12.2, 12.0, 2.0), (16.6, 5.0, -3.0), (9.6, 15.0, 4.0), (18.6, -1.0, 2.0), (14.4, 9.0, -4.0), (10.8, -4.0, 5.0),
    (17.8, 5.0, -1.5), (15.5, 1.0, 4.0), (13.3, -3.0, -3.0), (19.0, 2.0, 2.0), (10.2, 6.0, -5.0), (16.0, 8.0, -2.0),
];

// ───────────────────────────── 对外接口 ─────────────────────────────
/// 盘面的一段，从里到外排。`joined`：和下一段属于同一个会话，中间不留暗缝
#[derive(Clone, Copy, Debug)]
pub struct Ring { pub share: f32, pub rgb: u32, pub joined: bool }
/// 一颗恒星（正在跑的会话）。`size` 约 0.6–1.4，1 是标准大小；`ring` 是它的气流要汇入的那一段在 `set_rings` 里的下标。
/// `idle`：答完了在等人，恒星变暗、带子收走，留在轨道上
#[derive(Clone, Copy, Debug)]
pub struct Star { pub id: u64, pub rgb: u32, pub size: f32, pub ring: usize, pub idle: bool }
/// 一颗行星（正在跑的子代理），绕着 `star` 转。`size` 和恒星一样以 1 为标准
#[derive(Clone, Copy, Debug)]
pub struct Planet { pub id: u64, pub star: u64, pub rgb: u32, pub size: f32 }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pick { Ring(usize), Star(u64), Planet(u64) }

pub struct Hole {
    /// 画布像素；`cols` 是一行有几个 8 像素的格子
    w: usize, h: usize, cols: usize,
    /// 大小档 × 屏幕缩放
    scale: f32,
    avx: bool,
    rays: Rays,
    silk: Silk,
    /// 盘面的采样点，从上到下分成几份，换大小时可以几个线程同时算
    blocks: [Part; PARTS],
    built: f32,
    /// 镜头现在的角度（夹角、歪多少），和采样表是按哪个角度建的
    cam: (f32, f32), shot: (f32, f32),
    zones: Vec<Zone>,
    lit: Option<usize>,
    rows: Rows,
    field: Field,
    bodies: Vec<Body>,
    moons: Vec<Moon>,
    sky: Sky,
    clock: Clock,
    zoom: Zoom,
    bright: (f32, f32),
    bloom: Bloom,
    tone: Vec<f32>,
    dither: Vec<[f32; 8]>,
    fade: (Vec<[f32; 8]>, Vec<f32>),
    /// 一条 8 行的画布，和上下两行放宽了的柔光
    strip: Vec<Cell>,
    wide: [Vec<Wide>; 2],
    scene: Scene,
    last: [usize; 4],
    /// 连续多少帧状态没有变化；柔光晚一帧，所以要多等几帧才算静止
    quiet: u32,
    /// 上一帧恒星都在哪
    spots: Vec<(u64, f32, f32)>,
}

impl Hole {
    /// `w`、`h` 是画布像素，`scale` 是"大小档 × 屏幕缩放"，只决定星点粗细和点选余量这类尺度。
    /// 几十毫秒，可以在后台线程里调（`Hole` 是 `Send`）
    pub fn new(w: usize, h: usize, scale: f32) -> Hole {
        let scale = sane(scale, 0.1, 8.0);
        let (w, h) = (w.max(1), h.max(1));
        let cols = w.div_ceil(8);
        let rays = Rays::new();
        let silk = Silk::new();
        let sky = Sky::new();
        let mut hole = Hole {
            w, h, cols, scale,
            #[cfg(target_arch = "x86_64")]
            avx: is_x86_feature_detected!("avx2"),
            #[cfg(not(target_arch = "x86_64"))]
            avx: false,
            blocks: Default::default(), built: 0.0, cam: (INC.0, ROLL.0), shot: (INC.0, ROLL.0),
            zones: Vec::new(), lit: None, rows: Rows::new(silk.mean), field: Field::default(), bodies: Vec::new(), moons: Vec::new(), sky,
            clock: Clock::default(), zoom: Zoom::new(),
            bright: (1.0, 1.0), bloom: Bloom::new(w, h), tone: tone_table(), dither: dither_tile(),
            fade: (edge_fade(w, cols * 8, 0.06).as_chunks().0.to_vec(), edge_fade(h, h, 0.06)),
            strip: vec![Cell::default(); cols * STRIP], wide: [vec![Wide::default(); cols], vec![Wide::default(); cols]], scene: Scene::default(),
            last: [0, 0, w, h], quiet: 0, spots: Vec::new(), rays, silk,
        };
        hole.built = hole.zoom.now;
        hole.build();
        hole
    }

    pub fn set_rings(&mut self, r: &[Ring]) {
        let sum = r.iter().map(|b| b.share.max(0.0)).sum::<f32>().max(1e-9);
        let first = self.zones.is_empty();
        for (i, b) in r.iter().enumerate() {
            let (share, rgb, gap) = (b.share.max(0.0) / sum, linear(b.rgb), if b.joined { 0.0 } else { 1.0 });
            match self.zones.get_mut(i) {
                Some(o) => { o.share.1 = share; o.gap.1 = gap; for k in 0..3 { o.rgb[k].1 = rgb[k]; } }
                None => self.zones.push(Zone { share: (if first { share } else { 0.0 }, share), gap: (gap, gap), rgb: rgb.map(|v| (v, v)), lit: 1.0 }),
            }
        }
        for o in self.zones.iter_mut().skip(r.len()) { o.share.1 = 0.0; }
        self.rows.stale = true;
        self.quiet = 0;
    }

    /// 全部恒星。不在名单里的被黑洞撕开吸进去
    pub fn set_stars(&mut self, s: &[Star]) {
        for b in &mut self.bodies { b.gone = !s.iter().any(|n| n.id == b.id); }
        for n in s {
            let (rgb, size) = (linear(n.rgb), sane(n.size, 0.25, 1.8));
            if let Some(b) = self.bodies.iter_mut().find(|b| b.id == n.id && !b.lost) {
                b.rgb = rgb; b.size.1 = size; b.ring = n.ring; b.gone = false; b.idle = n.idle;
                continue;
            }
            // 轨道位置满了，先挤掉正在消失的那颗
            let free = (0..MAX_STARS).find(|&k| self.bodies.iter().all(|b| b.slot != k));
            let slot = match free {
                Some(k) => k,
                None => match self.bodies.iter().position(|b| b.gone) { Some(i) => self.bodies.swap_remove(i).slot, None => continue },
            };
            // 左右轮流从画面外飞来，甩过 `SWING` 之后落在 `phase`；一次来很多颗时一颗接一颗
            let side = if slot % 2 == 0 { 0.25 } else { 0.75 };
            let phase = (side + 0.05 * (slot as f64 * 0.618).fract()) * std::f64::consts::TAU + SWING as f64;
            let come = -0.3 * self.bodies.iter().filter(|b| b.come <= 0.0).count() as f32;
            self.bodies.push(Body {
                id: n.id, rgb, size: (size, size), ring: n.ring, slot, phase, come, from: if slot % 4 < 2 { 1.0 } else { -1.0 }, life: 1.0, gone: false, lost: false, idle: n.idle, fall: 0.0, awake: if n.idle { 0.0 } else { 1.0 }, link: (0.0, 0.0), flare: (0.0, 0.0),
                tank: 0.0, pipe: Pipe::default(), glow: 0.0,
                rate: (0.0, 0.0), run: 0.0, beat: 0.0,
            });
        }
        self.quiet = 0;
    }

    /// 全部行星。新来的从恒星里甩出来，不在名单里的螺旋坠进恒星；每颗恒星最多 8 颗，全场最多 24 颗，多出的忽略
    pub fn set_planets(&mut self, p: &[Planet]) {
        for m in &mut self.moons { m.gone = !p.iter().any(|n| n.id == m.id && n.star == m.star); }
        for n in p {
            let (rgb, size) = (linear(n.rgb), sane(n.size, 0.2, 2.0));
            if let Some(m) = self.moons.iter_mut().find(|m| m.id == n.id && m.star == n.star) {
                (m.rgb, m.size, m.gone) = (rgb, size, false);
                continue;
            }
            // 正在落回去的让位给新来的
            let free = |v: &[Moon]| (0..MOONS_EACH).find(|&k| v.iter().all(|m| m.star != n.star || m.slot != k));
            if self.moons.len() >= MAX_MOONS { if let Some(i) = self.moons.iter().position(|m| m.gone) { self.moons.swap_remove(i); } else { continue; } }
            if free(&self.moons).is_none() { if let Some(i) = self.moons.iter().position(|m| m.gone && m.star == n.star) { self.moons.swap_remove(i); } }
            let Some(slot) = free(&self.moons) else { continue };
            self.moons.push(Moon { id: n.id, star: n.star, rgb, size, slot, phase: MOON_SLOTS[slot].1 as f64, life: 0.0, gone: false, fall: 0.0, tank: 0.0, pipe: Pipe::default() });
        }
        self.quiet = 0;
    }

    /// 来了一次回复，`power` 0–1 是用量大小。`id` 是恒星：带子变粗，一股亮团流进盘里；是行星：先流到它的恒星，再顺着恒星的带子走
    pub fn feed(&mut self, id: u64, power: f32) {
        let power = sane(power, 0.0, 1.0);
        if let Some(b) = self.bodies.iter_mut().find(|b| b.id == id && !b.lost) { b.tank = (b.tank + 0.10 + 0.90 * power).min(2.2); }
        else if let Some(m) = self.moons.iter_mut().find(|m| m.id == id) { m.tank = (m.tank + 0.25 + 0.75 * power).min(1.6); }
        self.quiet = 0;
    }

    /// 这颗恒星最近的输出速率（token/秒），0 表示没有在流。带子上亮纹的快慢和疏密跟着它走
    pub fn set_rate(&mut self, id: u64, tok_per_s: f32) {
        if let Some(b) = self.bodies.iter_mut().find(|b| b.id == id && !b.lost) {
            let v = sane(tok_per_s, 0.0, 400.0);
            if b.rate.1 != v { b.rate.1 = v; self.quiet = 0; }
        }
    }

    /// 点亮某一圈（连同和它相连的段），其余变暗
    pub fn highlight(&mut self, ring: Option<usize>) { if ring != self.lit { self.lit = ring; self.quiet = 0; } }

    /// 黑洞的目标大小 0.12–1.15，平滑过渡。只管黑洞、光子环和盘面，恒星和行星的轨道不变，带子始终连到盘的外缘
    pub fn set_size(&mut self, size: f32) {
        let size = sane(size, SIZE_MIN, SIZE_MAX);
        if size == self.zoom.to { return; }
        self.zoom.to = size;
        self.quiet = 0;
    }

    /// 整体亮度，1 是标准，平滑过渡
    #[allow(dead_code)]
    pub fn set_brightness(&mut self, b: f32) { self.bright.1 = sane(b, 0.0, 2.0); self.quiet = 0; }

    /// 零点收场：缩成一个点，再从 0.12 重新开始；之后的 `set_size` 接着往上长
    pub fn reset(&mut self) { self.zoom.act = Act::Fall(0.0, self.zoom.now); self.zoom.to = SIZE_MIN; self.quiet = 0; }

    pub fn still(&self) -> bool { self.quiet > 6 }

    /// 画布像素坐标处是什么。`Ring` 里是 `set_rings` 数组的下标，相连的段也各算一个
    pub fn pick(&self, x: f32, y: f32) -> Option<Pick> {
        let k = self.unit();
        let (x, y) = ((x - self.w as f32 / 2.0) * k, (self.h as f32 / 2.0 - y) * k);
        let z = self.zoom.now;
        // 恒星给 4 个像素的余量，行星很小，放宽到 7 个像素
        let hit = |s: &Sun| {
            let l = self.rays.lens(len(x, y).max(0.1) / z, s.depth / z);
            len(x * l - s.x, y * l - s.y) < s.rad + 4.0 * self.scale * k && s.fade > 0.3
        };
        let moon = |front: bool| {
            let far = |o: &Orb| (len(x - o.x, y - o.y) / k - o.size).max(0.0);
            let near = |a: &&Orb, b: &&Orb| far(a).total_cmp(&far(b));
            self.scene.orbs.iter().filter(|o| (o.depth < 0.0) == front && !o.hidden && far(o) <= 7.0 * self.scale.max(1.0)).min_by(near).map(|o| Pick::Planet(o.id))
        };
        if let Some(p) = moon(true) { return Some(p); }
        if let Some(s) = self.scene.suns.iter().filter(|s| s.depth < 0.0 && hit(s)).min_by(|a, b| a.depth.total_cmp(&b.depth)) { return Some(Pick::Star(s.id)); }
        let u = self.rays.cross(x / z, y / z, self.cam);
        for r in [1.0 / u[0].max(0.01), 1.0 / u[1].max(0.01)] {
            if r <= R_IN || r >= R_OUT { continue; }
            let (q, mut a) = ((r - R_IN) / (R_OUT - R_IN), 0.0);
            let sum: f32 = self.zones.iter().map(|b| b.share.0).sum();
            for (i, b) in self.zones.iter().enumerate() {
                a += b.share.0 / sum.max(1e-9);
                if q < a { return Some(Pick::Ring(i)); }
            }
        }
        moon(false).or_else(|| self.scene.suns.iter().filter(|s| s.depth >= 0.0 && hit(s)).min_by(|a, b| a.depth.total_cmp(&b.depth)).map(|s| Pick::Star(s.id)))
    }

    /// 推进 `dt` 秒并画一帧。`speed` 是转动的快慢：0 渐渐停住，1 是平时，忙时可以到 2 以上。`dst` 是预乘 0xAARRGGBB，整张都会写；返回和上一帧相比可能变了的区域 [x, y, 宽, 高]（像素）
    pub fn frame(&mut self, dt: f32, speed: f32, dst: &mut [u32]) -> [usize; 4] {
        assert!(dst.len() >= self.w * self.h, "画布太小");
        self.step(sane(dt, 0.0, 0.25), sane(speed, 0.0, 4.0));
        // 柔光比画面晚一帧。有恒星飞得很快时会落在后面成个虚影，那几秒就先画一遍，只为取到这一帧的柔光
        let k = self.unit();
        let fast = self.scene.suns.iter().any(|a| self.spots.iter().any(|b| b.0 == a.id && len(a.x - b.1, a.y - b.2) > 6.0 * self.scale * k));
        self.spots.clear();
        self.spots.extend(self.scene.suns.iter().map(|s| (s.id, s.x, s.y)));
        if fast { self.draw(dst); }
        let now = self.draw(dst);
        let all = join(self.last, now);
        self.last = now;
        if self.still() { [0; 4] } else { all }
    }

    /// 每个像素在场景里多长。场景长度以"大小为 1 的黑洞的质量"计，轨道用它；和黑洞有关的长度再除以 `zoom.now`
    fn unit(&self) -> f32 { 2.0 * SPAN / (self.w as f32).min(self.h as f32 * ASPECT) }
}

fn join(a: [usize; 4], b: [usize; 4]) -> [usize; 4] {
    if a[2] == 0 { return b; }
    if b[2] == 0 { return a; }
    let (x, y) = (a[0].min(b[0]), a[1].min(b[1]));
    [x, y, (a[0] + a[2]).max(b[0] + b[2]) - x, (a[1] + a[3]).max(b[1] + b[3]) - y]
}
/// 夹到范围里，NaN 当作下限
fn sane(v: f32, lo: f32, hi: f32) -> f32 { v.max(lo).min(hi) }
fn linear(c: u32) -> [f32; 3] { [16, 8, 0].map(|s| ((c >> s & 255) as f32 / 255.0).powf(2.2)) }
fn len(x: f32, y: f32) -> f32 { (x * x + y * y).sqrt() }
fn smooth(a: f32, b: f32, x: f32) -> f32 { let t = ((x - a) / (b - a)).clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) }
/// 粗略的 log2（误差不到 0.09），只用来选纹理层级
fn log2(x: f32) -> f32 { x.to_bits() as f32 / 8_388_608.0 - 126.96 }
fn lerp(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }
/// 按时间常数 `tau` 靠近目标，足够近就直接到位；返回还在不在动
fn ease(v: &mut (f32, f32), dt: f32, tau: f32, snap: f32) -> bool {
    if v.0 == v.1 { return false; }
    v.0 = lerp(v.1, v.0, (-dt / tau).exp());
    if (v.0 - v.1).abs() < snap { v.0 = v.1; }
    true
}

// ───────────────────────────── 时间和状态 ─────────────────────────────
const HIST: usize = 192; // 每颗恒星流量的历史，决定气流各处和波纹各处现在有多亮
const TICK: f32 = 1.0 / 40.0;
const FALL: f32 = 1.7; // 气流从恒星到盘里走多少秒
const WAVE: f32 = 3.0; // 波纹往里传的速度

#[derive(Default)]
struct Clock {
    /// 随转速走的时间（盘面、恒星、星空）
    t: f64,
    /// 气流和波纹的时间：没人干活也没有回复时停住
    wave: f64,
    /// 开场后多久了，星空借它淡入
    dawn: f32,
    speed: f32, tick: f32, head: usize,
}
const SIZE_MIN: f32 = 0.12;
const SIZE_MAX: f32 = 1.15;
enum Act { Open(f32), Fall(f32, f32), Steady }
/// 黑洞现在多大。目标怎么跳，`aim` 都连同速度一起连续地跟过去；`bite` 是吃到东西时鼓的那一下
struct Zoom { now: f32, to: f32, aim: f32, vel: f32, bite: f32, act: Act, again: bool }
impl Zoom {
    const DOT: f32 = 0.018;
    fn new() -> Zoom { Zoom { now: Self::DOT, to: 1.0, aim: 1.0, vel: 0.0, bite: 0.0, act: Act::Open(0.0), again: false } }
    fn step(&mut self, dt: f32, eaten: f32, gulp: f32) -> bool {
        // 刚创建、还没画过：目标直接就位，开场就是长到它
        if matches!(self.act, Act::Open(t) if t == 0.0) { (self.aim, self.vel) = (self.to, 0.0); }
        // 对数上的临界阻尼，小的时候也长得均匀
        let (w, goal) = (4.5, self.to.ln());
        let e = self.aim.ln() - goal;
        let mut moving = e != 0.0 || self.vel != 0.0;
        if e.abs() < 1e-4 && self.vel.abs() < 1e-4 { (self.aim, self.vel) = (self.to, 0.0); } else {
            let (p, d) = ((self.vel + w * e) * dt, (-w * dt).exp());
            self.aim = (goal + (e + p) * d).exp();
            self.vel = (self.vel - w * p) * d;
        }
        let mut b = (self.bite, 0.045 * (1.0 - (-1.3 * eaten).exp()) + 0.10 * gulp);
        let tau = if b.1 > b.0 { 0.10 } else { 0.30 };
        moving |= ease(&mut b, dt, tau, 1e-4);
        self.bite = b.0;
        let base = match &mut self.act {
            Act::Steady => self.aim,
            Act::Open(t) => {
                *t += dt;
                let q = smooth(0.0, 1.0, (*t / 2.0).min(1.0).powf(0.8));
                let v = lerp(Self::DOT.ln(), self.aim.ln(), q).exp();
                if *t >= 2.0 { self.act = Act::Steady; }
                moving = true;
                v
            }
            Act::Fall(t, from) => {
                *t += dt;
                // 越缩越快，像被自己吸进去；停一小会儿再长
                let q = t.min(1.0);
                let v = lerp(*from, Self::DOT, q * q * (0.4 + 0.6 * q));
                if *t > 1.12 { self.act = Act::Open(0.0); self.again = true; }
                moving = true;
                v
            }
        };
        self.now = base * (1.0 + self.bite);
        moving
    }
    /// 收场时先亮一下，重新长出来时再落回去
    fn flash(&self) -> f32 { match self.act { Act::Fall(t, _) => 1.0 + 1.6 * smooth(0.0, 0.9, t), Act::Open(t) if self.again => 1.0 + 1.6 * (1.0 - smooth(0.0, 0.45, t)), _ => 1.0 } }
}

/// 一根管子：回复先攒在外面的 tank 里，经两级平滑流进来，`flow` 记住每个时刻的流量，沿途各处现在多亮就查它
struct Pipe { valve: f32, emit: f32, flow: [f32; HIST] }
impl Default for Pipe { fn default() -> Pipe { Pipe { valve: 0.0, emit: 0.0, flow: [0.0; HIST] } } }
impl Pipe {
    /// 连着来很多次也只是流得更满，不会一颗颗打架。历史按固定的时刻记，不管这一帧多长，流出去的形状都一样
    fn step(&mut self, tank: f32, dt: f32, tau: f32, clock: &Clock, ticks: usize) {
        let before = self.emit;
        let mut e = (self.valve, 1.0 - (-1.9 * tank).exp());
        ease(&mut e, dt, tau, 1e-3);
        self.valve = e.0;
        let mut e = (self.emit, self.valve);
        ease(&mut e, dt, tau, 1e-3);
        self.emit = e.0;
        for i in 0..ticks.min(HIST) { self.flow[(clock.head + HIST - i) % HIST] = lerp(self.emit, before, ((clock.tick + i as f32 * TICK) / dt).min(1.0)); }
    }
    /// `delay` 秒之前的流量
    fn past(&self, clock: &Clock, delay: f32) -> f32 {
        let x = ((delay - clock.tick) / TICK).max(0.0);
        let i = x as usize;
        if i + 1 >= HIST { return 0.0; }
        let at = |i: usize| self.flow[(clock.head + HIST - i) % HIST];
        lerp(at(i), at(i + 1), x - i as f32)
    }
    fn peak(&self) -> f32 { self.flow.iter().fold(self.valve.max(self.emit), |a, &v| a.max(v)) }
}
struct Zone { share: (f32, f32), gap: (f32, f32), rgb: [(f32, f32); 3], lit: f32 }
struct Body {
    id: u64, rgb: [f32; 3], size: (f32, f32), ring: usize, slot: usize, phase: f64,
    /// 出现了多少；不在名单里了；掉过头回不来了；答完了在等人
    life: f32, gone: bool, lost: bool, idle: bool,
    /// 飞来多少秒了，负数是还没轮到它；从画面的哪边来（1 或 −1 是上下）
    come: f32, from: f32,
    /// 往里掉了多少秒、有多亮（0 是暗着等）、带子的尾和头走到哪了、刚吃到行星时闪的那一下
    fall: f32, awake: f32, link: (f32, f32), flare: (f32, f32),
    /// 还没流出去的量、流量、所属那一圈的余辉
    tank: f32, pipe: Pipe, glow: f32,
    /// 速率（现在、目标）、丝纹走了多远（带子长度为 1）、亮纹走了几个
    rate: (f32, f32), run: f64, beat: f64,
}
/// 行星，绕着恒星转
struct Moon { id: u64, star: u64, rgb: [f32; 3], size: f32, slot: usize, phase: f64, life: f32, gone: bool, fall: f32, tank: f32, pipe: Pipe }
impl Body {
    /// 掉到哪了：轨道半径（`edge` 是盘的外缘）、离开原来轨道后还剩几成倾斜和拉长、还剩几成质量
    fn sink(&self, edge: f32) -> (f32, f32, f32) {
        let q = (self.fall / SINK).min(1.0);
        let left = 1.0 - q * q * (0.35 + 0.65 * q);
        (lerp(edge, self.fly(edge, 0.0).0, left), left, 1.0 - smooth(0.40, 0.98, q))
    }
    /// `ago` 秒前飞到哪了：半径、角度、离开轨道面多高。先直直地飞来，被拽弯后贴着黑洞甩过去，再升回自己的轨道
    fn fly(&self, edge: f32, ago: f32) -> (f32, f32, f32) {
        let (r, u) = (ORBITS[self.slot].0, ((self.come - ago) / COME).clamp(0.0, 1.0));
        if u >= 1.0 { return (r, self.phase as f32, 0.0); }
        let far = (1.0 - u).powf(2.4);
        let dip = 16.0 * (u * u * (1.0 - u) * (1.0 - u));
        let near = (r * (1.0 - 0.30 * dip)).max(edge * 1.2).min(r);
        (near + (SPAN * 1.16 / WIDE - near).max(0.0) * far, self.phase as f32 - SWING * (1.0 - smooth(0.12, 1.0, u)), self.from * 4.2 * far)
    }
    /// 带子在不在：0 是没有
    fn tied(&self) -> f32 { self.link.1 * (1.0 - self.link.0) }
}
const MOONS_EACH: usize = 8;
const MAX_MOONS: usize = 24;
/// 每个位置在第几层、起始角。同一层转得一样快，不会相撞
const MOON_SLOTS: [(usize, f32); MOONS_EACH] = [(0, 0.4), (1, 2.6), (2, 4.4), (0, 3.54), (1, 4.69), (2, 0.21), (1, 0.5), (2, 2.3)];
const MOON_PERIOD: [f32; 3] = [5.0, 8.0, 12.5]; // 每层转一圈几秒
const MOON_FALL: f32 = 0.7; // 细气流从行星到恒星走多少秒

/// 这一帧要画的东西，都换算到了屏幕方向、场景长度
#[derive(Default)]
struct Scene {
    suns: Vec<Sun>, lens: Vec<f32>, orbs: Vec<Orb>, segs: Vec<Seg>, wires: Vec<Wire>, arcs: Vec<Arc>,
    /// 按前后排好的东西，再按每条 8 行分桶：垫在盘面下的、星点、盖在上面的
    order: Vec<(f32, Thing, [i32; 2])>, under: Vec<Vec<Thing>>, dots: Vec<Vec<u16>>, over: Vec<Vec<Thing>>,
}
#[derive(Clone, Copy)]
enum Thing { Sun(u16), Orb(u16), Seg(u16), Wire(u16) }
#[derive(Clone, Copy)]
struct Sun {
    id: u64, x: f32, y: f32, depth: f32, rad: f32, fade: f32, front: f32, rgb: [f32; 3], spin: f32,
    /// 被扯的程度和方向
    pull: f32, dir: (f32, f32),
    /// 球面和日冕各有多亮，1 是平时
    heat: (f32, f32),
    /// 两个像各自的包围盒（像素），和透镜表在 `Scene::lens` 里的位置、步长
    boxes: [[i32; 4]; 2], table: usize, step: f32,
}
/// 行星的一个像。`e` 是从画面中心指向它的单位向量（像素方向），沿它和垂直它的半径不同：透镜把它拉扁
#[derive(Clone, Copy)]
struct Orb {
    id: u64, x: f32, y: f32, depth: f32, size: f32, hidden: bool,
    px: (f32, f32), b: f32, e: (f32, f32), rr: f32, rt: f32,
    /// 恒星在哪边：沿 e、垂直 e、朝我们
    light: [f32; 3], rgb: [f32; 3], glow: f32, fade: f32, area: [i32; 4],
}
/// 带子的一小段：两头的位置、法向截面、沿程参数
#[derive(Clone, Copy)]
struct Seg { a: Node, b: Node, rgb: [f32; 3], area: [i32; 4], lod: usize, flow: (f32, f32), beads: f32 }
/// `hard` 是把身后压暗的程度：越靠前越实。两条带子前后对调时两边都差不多，不会突然亮一截。`a` 是绕行角度的比例，`l` 是长度的比例，`beat` 是亮纹的相位，`sx`、`sy` 是没有透镜时的位置
#[derive(Clone, Copy, Default)]
struct Node { a: f32, sx: f32, sy: f32, x: f32, y: f32, tx: f32, ty: f32, l: f32, wide: f32, grain: f32, dens: f32, twist: f32, over: f32, beat: f32, depth: f32, hard: f32 }
/// 细线：行星的轨迹和它流向恒星的气流
#[derive(Clone, Copy)]
struct Wire { a: Node, b: Node, rgb: [f32; 3], area: [i32; 4], under: bool }
#[derive(Clone, Copy)]
struct Arc { b: f32, ex: f32, ey: f32, sr: f32, st: f32, rgb: [f32; 3], area: [i32; 4] }

const KNOTS: usize = 22; // 一条带子至少几个节点
const SWEEP: f32 = 2.7; // 带子从恒星往前绕多少弧度
const JOIN: f32 = 0.62; // 走到这里正好贴上盘的外缘，后面的一段卷进盘里
const SILK_CUT: f32 = 1.75; // 气流画到几倍宽度
const LENS_N: usize = 512;
/// 离得多远（后方为正）该有多大、多亮、多冷，黑洞那里是 (1, 1, 0)
fn depth_look(depth: f32) -> (f32, f32, f32) {
    let d = (depth / 20.0).clamp(-1.2, 1.2);
    if d < 0.0 { (1.0 - 0.32 * d, 1.0 - 0.18 * d, 0.0) } else { (1.0 - 0.20 * d, 1.0 - 0.42 * d, 0.45 * d) }
}
fn chill(c: [f32; 3], k: f32) -> [f32; 3] { [c[0] * (1.0 - 0.55 * k), c[1] * (1.0 - 0.25 * k), c[2]] }
const SUN_CUT: f32 = 3.0; // 日冕画到几倍半径
const PULL: f32 = 1.1; // 恒星最多被扯得多尖

/// 带子上同时有几道亮纹
fn beads(rate: f32) -> f32 { 2.0 + 0.0135 * rate }

impl Hole {
    fn step(&mut self, dt: f32, speed: f32) {
        let mut moving = false;
        let c = &mut self.clock;
        let mut v = (c.speed, speed);
        moving |= ease(&mut v, dt, 0.7, 2e-3);
        c.speed = v.0;
        moving |= c.speed > 0.0;
        c.t += (dt * c.speed) as f64;
        moving |= ease(&mut self.bright, dt, 0.35, 1e-3);

        // 圈：占比、颜色、高亮都平滑过渡
        let group = |i: usize| { // 和第 i 段相连的整圈
            let first = (0..i).rev().find(|&k| self.zones[k].gap.1 > 0.0).map_or(0, |k| k + 1);
            let last = (i..self.zones.len()).find(|&k| self.zones[k].gap.1 > 0.0).unwrap_or(self.zones.len());
            first..=last
        };
        let lit = self.lit.filter(|&i| i < self.zones.len()).map(group);
        let mut turned = false;
        for (i, b) in self.zones.iter_mut().enumerate() {
            let goal = match &lit { None => 1.0, Some(g) if g.contains(&i) => 1.45, _ => 0.15 };
            let mut l = (b.lit, goal);
            turned |= ease(&mut l, dt, 0.13, 2e-3);
            b.lit = l.0;
            turned |= ease(&mut b.share, dt, 0.45, 2e-5) | ease(&mut b.gap, dt, 0.45, 2e-3);
            for v in &mut b.rgb { turned |= ease(v, dt, 0.45, 1e-3); }
        }
        while self.zones.last().is_some_and(|b| b.share == (0.0, 0.0)) { self.zones.pop(); turned = true; }
        self.rows.stale |= turned;
        moving |= turned;

        // 有人干活或者有回复在路上，气流才走
        let c = &mut self.clock;
        let busy = self.bodies.iter().map(|b| &b.pipe).chain(self.moons.iter().map(|m| &m.pipe)).fold(0.0f32, |a, p| a.max(p.peak()));
        let drive = c.speed.min(1.0).max((busy * 4.0).min(1.0));
        c.wave += (dt * drive) as f64;
        if c.dawn < 1.0 { c.dawn = (c.dawn + dt / 1.8).min(1.0); moving = true; }
        c.tick += dt;
        let ticks = (c.tick / TICK) as usize;
        c.tick -= ticks as f32 * TICK;
        c.head = (c.head + ticks) % HIST;
        let c = &self.clock;

        // 行星：转得快，回复先流到自己的恒星
        for m in &mut self.moons {
            let Some(b) = self.bodies.iter_mut().rev().find(|b| b.id == m.star) else { (m.life, m.fall, m.tank, m.pipe) = (0.0, 0.0, 0.0, Pipe::default()); continue };
            if m.gone || b.gone || b.lost {
                m.fall = (m.fall + dt / PLUNGE).min(1.0);
                if m.fall == 1.0 && m.life > 0.0 {
                    // 撞上了：恒星闪一下，一团气顺着带子流进黑洞
                    b.flare.1 = 1.0;
                    b.tank = (b.tank + 0.9 * m.life).min(2.2);
                    m.life = 0.0;
                }
                moving |= m.life > 0.0;
            } else {
                if m.life == 0.0 { m.fall = 0.0; }
                moving |= m.life < 1.0 || m.fall > 0.0;
                (m.life, m.fall) = ((m.life + dt / 1.3).min(1.0), (m.fall - dt).max(0.0));
            }
            // 越往里转得越快
            let turn = TAU / MOON_PERIOD[MOON_SLOTS[m.slot].0] * (c.speed.sqrt() * (1.0 - m.fall)) + 9.0 * m.fall * (0.25 + 0.75 * m.fall);
            m.phase = (m.phase + (turn * dt) as f64) % std::f64::consts::TAU;
            m.pipe.step(m.tank, dt, 0.07, c, ticks);
            m.tank *= (-dt / 0.32).exp();
            if m.tank < 4e-3 { m.tank = 0.0; }
            b.tank = (b.tank + m.pipe.past(c, MOON_FALL) * dt * 1.5).min(2.2);
            moving |= m.tank > 0.0 || m.pipe.peak() > 0.0;
        }
        self.moons.retain(|m| !m.gone || m.life > 0.0);

        // 恒星：绕行、出现、变暗等着、被撕开吸进去、放出气流
        let (mut eaten, mut gulp) = (0.0, 0.0f32);
        for b in &mut self.bodies {
            if b.gone || b.lost { b.fall += dt; b.lost |= b.fall > NO_RETURN; } else { b.fall = (b.fall - dt * 1.5).max(0.0); }
            moving |= b.fall > 0.0;
            moving |= b.come < COME;
            b.come = (b.come + dt).min(COME);
            let q = (b.fall / SINK).min(1.0);
            let r = ORBITS[b.slot].0;
            b.phase = (b.phase + ((ORBIT * r.powf(-1.5) * c.speed + 2.6 * q * q) * dt) as f64) % std::f64::consts::TAU;
            // 流干之前一直往外涌
            if q < 1.0 { b.tank = b.tank.max(1.7 * smooth(0.18, 0.45, q)); }
            let mut lit = (b.awake, if b.idle && b.fall == 0.0 { 0.0 } else { 1.0 });
            moving |= ease(&mut lit, dt, 0.45, 2e-3);
            b.awake = lit.0;
            // 带子：等着的时候从恒星那头断开、流完；醒来重新长过去
            let old = b.link;
            if q > EBB { b.link.0 = ((b.fall - SINK * EBB) / (DRY + SINK * (1.0 - EBB))).min(1.0); }
            else if lit.1 == 0.0 || (b.link.0 > 0.0 && b.link.0 < 1.0) { b.link.0 = (b.link.0 + dt / 1.5).min(1.0); }
            else if b.link.0 == 1.0 { b.link = (0.0, 0.0); }
            else if b.come > COME * 0.72 || b.fall > 0.0 { b.link.1 = (b.link.1 + dt / 1.1).min(1.0); } // 快落定了才接上
            moving |= b.link != old;
            // 很快亮起来、慢慢落回去
            moving |= ease(&mut b.flare, dt, 0.09, 2e-3);
            b.flare.1 = if b.flare.1 > 4e-3 { b.flare.1 * (-dt / 0.35).exp() } else { 0.0 };
            moving |= ease(&mut b.size, dt, 0.4, 1e-3) | ease(&mut b.rate, dt, 1.2, 0.05);
            // 速率决定亮纹走多快（一秒走过带子的几分之几）、排多密
            let pace = (0.035 + 0.0018 * b.rate.0) * drive;
            b.run = (b.run + (pace * dt) as f64) % 1000.0;
            b.beat = (b.beat + (pace * beads(b.rate.0) * dt) as f64) % 64.0;
            b.pipe.step(b.tank, dt, 0.16, c, ticks);
            b.tank *= (-dt / if q < 1.0 { 0.75 } else { 0.15 }).exp();
            if b.tank < 4e-3 { b.tank = 0.0; }
            let landed = b.pipe.past(c, FALL * JOIN);
            eaten += landed;
            if b.lost { gulp = gulp.max(landed); }
            let mut g = (b.glow, landed);
            let tau = if g.1 > g.0 { 0.25 } else { 0.9 };
            ease(&mut g, dt, tau, 1e-3);
            b.glow = g.0;
            moving |= b.tank > 0.0 || b.glow > 0.0 || b.pipe.peak() > 0.0;
        }
        // 余辉散尽了才算走
        self.bodies.retain(|b| !b.lost || b.fall < SINK + DRY || b.pipe.peak() > 0.01 || b.glow > 0.01);
        moving |= self.zoom.step(dt, eaten, gulp);

        // 采样表容得下一两个百分点的缩放（平移行号就行），差得多了才重建。
        // 只能比现在大、不能比现在小：小了的话盘的外缘会被切平
        let off = (self.built / self.zoom.now).ln();
        let sway = |v: (f32, f32, f64), from: f64| v.0 + v.1 * (std::f64::consts::TAU * (self.clock.t / v.2 + from)).sin() as f32;
        self.cam = (sway(INC, 0.0), sway(ROLL, 0.2));
        // 镜头转得很慢：盘的外缘差出三分之一个像素才重算
        let turned = (self.cam.0 - self.shot.0).abs().max((self.cam.1 - self.shot.1).abs()) * B_DISK * self.zoom.now / self.unit() > 0.34;
        if turned || !(-0.002..=if moving { STRETCH } else { 0.01 }).contains(&off) {
            // 正在变大就建在前面一点，走过去的路上都够用
            if !(-0.002..=STRETCH).contains(&off) || !moving { self.built = self.zoom.now * if moving && off < 0.0 && off > -0.1 { (STRETCH * 0.9).exp() } else { 1.0 }; }
            self.shot = self.cam;
            self.build();
        }
        if self.rows.stale { self.rows.paint(&self.zones); self.rows.stale = false; }
        self.rows.turn(self.clock.t);
        self.stage();
        self.quiet = if moving { 0 } else { self.quiet.saturating_add(1) };
    }

    /// 某一段圈的中线半径和半宽
    fn ring_at(&self, i: usize) -> (f32, f32) {
        let sum = self.zones.iter().map(|b| b.share.0).sum::<f32>().max(1e-9);
        let n = i.min(self.zones.len().saturating_sub(1));
        let a: f32 = self.zones.iter().take(n).map(|b| b.share.0).sum::<f32>() / sum;
        let s = self.zones.get(n).map_or(1.0, |b| b.share.0 / sum);
        (R_IN + (R_OUT - R_IN) * (a + s / 2.0), (R_OUT - R_IN) * s / 2.0)
    }

    /// 把恒星、行星、带子、波纹、星点摆到画面上
    fn stage(&mut self) {
        let (k, z) = (self.unit(), self.zoom.now);
        let (cx, cy) = (self.w as f32 / 2.0, self.h as f32 / 2.0);
        let (rs, rc) = self.cam.1.sin_cos();
        let (si, ci) = self.cam.0.sin_cos();
        // 盘面坐标里的方向 → 屏幕上的 右、上、朝我们
        let look = |p: [f32; 3]| { let (x, y) = (p[1], p[2] * si - p[0] * ci); [x * rc + y * rs, y * rc - x * rs, p[0] * si + p[2] * ci] };
        // 盘面坐标 → 屏幕位置和离黑洞平面的深度（后方为正），带近大远小
        let project = |p: [f32; 3]| { let v = look(p); let m = EYE / (EYE - v[2].min(40.0)); (v[0] * m, v[1] * m, -v[2], m) };
        // 透镜按黑洞现在的大小缩放
        let image = |rho: f32, d: f32| self.rays.image(rho / z, d / z) * z;
        let t = self.clock.t;
        let (w, h) = (self.w, self.h);
        let edge = (R_OUT - 0.2) * z;
        let mut sc = std::mem::take(&mut self.scene);
        sc.suns.clear(); sc.lens.clear(); sc.orbs.clear(); sc.segs.clear(); sc.wires.clear(); sc.arcs.clear(); sc.order.clear();
        self.field.clear(self.clock.wave);
        for (nth, b) in self.bodies.iter().enumerate() {
            let (_, t1, t2) = ORBITS[b.slot];
            let (t1, t2) = (t1.to_radians().sin(), t2.to_radians().sin());
            let (r, tilt, mass) = b.sink(edge);
            // `lift` 是还剩几成倾斜和左右拉长：1 在轨道上，0 贴着盘
            let spot = |r: f32, a: f32, lift: f32| { let (s, c) = a.sin_cos(); let z = lift * (c * t1 + s * t2); let n = (1.0 + z * z).sqrt(); [r * c / n, r * s / n * (1.0 + (WIDE - 1.0) * lift), r * z / n] };
            if b.come <= 0.0 { continue; }
            let life = b.life;
            let (_, phase, high) = b.fly(edge, 0.0);
            let mut home = spot(r, phase, tilt);
            home[2] += high * tilt;
            let (x, y, depth, m) = project(home);
            let ball = 1.18 * b.size.0.sqrt() * mass.sqrt() * (1.0 + 0.10 * b.flare.0);
            // 近的更大更亮，远的更小更暗、偏冷：比真实透视夸张一些，前后才分得开
            let (big, bright, cold) = depth_look(depth);
            let rad = (ball * m * big * life).max(1e-3);
            // 被扯得越厉害越亮、越尖
            let torn = smooth(0.08, 0.55, b.fall / SINK);
            let tied = b.tied();
            let mut sun = Sun { id: b.id, x, y, depth, rad, fade: life * smooth(0.0, 0.06, mass), front: smooth(0.4, -0.4, depth), rgb: chill(b.rgb, cold), spin: ((t * 0.05 + b.slot as f64 * 0.37) % 100.0) as f32,
                pull: ((0.25 + 0.75 * b.pipe.emit) * life * tied + 0.6 * torn).min(PULL), dir: (1.0, 0.0),
                heat: ((lerp(0.26, 1.0, b.awake) + 0.35 * torn + 0.8 * b.flare.0) * bright, (lerp(0.10, 1.0, b.awake) + 0.5 * torn + 1.8 * b.flare.0) * bright * bright), boxes: [[0; 4]; 2], table: sc.lens.len(), step: 0.0 };

            // 带子：沿轨道方向往前绕，越来越贴着盘的外缘，再卷进自己那一圈
            let (ring, half) = self.ring_at(b.ring);
            let near = |a: f32| (1.0 - a / JOIN).max(0.0); // 1 在恒星，0 贴上盘
            // 沿带子走到 a（0–1）处：画面位置、没有透镜时的位置、深度
            let node = |a: f32| {
                let near = near(a);
                let r1 = if a < JOIN { edge + (r - edge) * near * near } else { lerp(edge, ring.max(R_IN + 0.6) * z, smooth(JOIN, 1.0, a)) };
                let p = spot(r1, phase + SWEEP * a, tilt * smooth(0.0, 1.0, near));
                let (px, py, pd, pm) = project(p);
                let rho = len(px, py).max(1e-3);
                let at = image(rho, pd) / rho / k;
                // 在后方又低于盘面的部分被盘挡住；到了盘上就在最上面
                let hide = smooth(0.0, 3.0, pd) * smooth(0.05, -0.9, p[2]) * smooth(0.0, 0.12, near);
                // 正好从黑洞背后擦过的一小段会被摊到整个光环上，淡得看不见
                let clear = lerp(1.0, smooth(0.1, 1.5 * z.max(0.3), rho), smooth(1.0, 4.0, pd) * (near > 0.0) as u8 as f32);
                Node { a, x: cx + px * at, y: cy - py * at, sx: px / k, sy: py / k, over: 1.0 - hide, depth: pd, wide: pm * depth_look(pd).0, dens: clear * depth_look(pd).1, hard: smooth(7.0, -8.0, pd), ..Node::default() }
            };
            let mut pts: Vec<Node> = Vec::with_capacity(KNOTS + 41);
            if tied > 0.0 { for i in 0..KNOTS {
                let n = node(i as f32 / (KNOTS - 1) as f32);
                // 透镜把这一段拉得很长时中间补几个点，弯过去才圆滑
                if let Some(&m) = pts.last() {
                    let parts = ((len(n.x - m.x, n.y - m.y) / (4.8 / k)) as usize).min(7) + 1;
                    for q in 1..parts { pts.push(node(lerp(m.a, n.a, q as f32 / parts as f32))); }
                }
                pts.push(n);
            } }
            // 急弯处加密，不然一小段就转过大半圈，外侧会被切平
            for _ in 0..3 {
                let sharp = |v: &[Node], i: usize| i > 0 && i + 1 < v.len() && {
                    let (ax, ay, bx, by) = (v[i].x - v[i - 1].x, v[i].y - v[i - 1].y, v[i + 1].x - v[i].x, v[i + 1].y - v[i].y);
                    let (la, lb) = (len(ax, ay), len(bx, by));
                    la.min(lb) > 1.0 && ax * bx + ay * by < 0.85 * la * lb
                };
                let mut i = 1;
                let mut old = sharp(&pts, 0);
                while i < pts.len() && pts.len() < KNOTS + 40 {
                    let now = sharp(&pts, i);
                    if old || now { let m = node((pts[i - 1].a + pts[i].a) / 2.0); pts.insert(i, m); i += 1; }
                    old = now;
                    i += 1;
                }
            }
            let count = pts.len();
            if count > 0 {
            // 水滴的尖朝着画面上带子离开的方向
            { let to = pts.iter().skip(2).find(|n| len(n.x - pts[0].x, n.y - pts[0].y) * k > 2.2 * rad).unwrap_or(&pts[2]); let (dx, dy) = (to.x - pts[0].x, pts[0].y - to.y); let l = len(dx, dy).max(1e-4); sun.dir = (dx / l, dy / l); }
            let start = pts[0];
            // 亮纹按没有透镜时的长度走，不会忽快忽慢
            for i in 1..count { pts[i].l = pts[i - 1].l + len(pts[i].sx - pts[i - 1].sx, pts[i].sy - pts[i - 1].sy); }
            let long = pts[count - 1].l.max(1e-3);
            for i in 0..count {
                let (p, q) = (pts[i.saturating_sub(1)], pts[(i + 1).min(count - 1)]);
                let d = len(q.x - p.x, q.y - p.y).max(1e-4);
                let n = &mut pts[i];
                let a = n.a;
                (n.tx, n.ty) = ((q.x - p.x) / d, (q.y - p.y) / d);
                n.l /= long;
                let power = b.pipe.past(&self.clock, FALL * a);
                // 丝带自己慢慢翻卷，有宽有窄
                let fold = ((n.l * 9.0) as f64 - self.clock.wave * 0.9 - b.slot as f64 * 1.7).sin() as f32;
                n.twist = 0.38 * ((n.l * 11.0) as f64 - self.clock.wave * 1.7 - b.slot as f64).sin() as f32;
                // 尾和头都收成细尖
                let whole = smooth(b.link.0 * 1.45 - 0.45, b.link.0 * 1.45, a.max(1e-3)) * smooth(b.link.1 * 1.3, b.link.1 * 1.3 - 0.3, a);
                // 细到两个像素以下的地方：宽度封底、按能量变暗，丝纹淡成平均值，慢慢移动时才不会一明一暗
                let body = 0.24 + 0.40 * smooth(0.0, 0.45, a) + 0.30 * smooth(0.45, 1.0, a);
                let shrink = lerp(1.0, z.clamp(0.22, 1.0), smooth(0.25, JOIN, a));
                let thin = body * (0.58 + 0.95 * power.sqrt()) * (1.0 + 0.24 * fold) * shrink * b.size.0.sqrt() * n.wide / k * (1.0 + 0.7 * torn);
                let thin = thin * (0.2 + 0.8 * whole);
                n.wide = thin.max(2.0);
                n.grain = smooth(1.5, 6.0, thin);
                n.dens *= (0.34 + 0.12 * (b.rate.0 / 150.0).min(1.0) + 0.85 * power) * life * (thin / n.wide) * (1.0 - smooth(JOIN - 0.04, 1.0, a))
                    // 从恒星表面长出来，不盖住它
                    * smooth(0.75, 1.7, len(n.x - start.x, n.y - start.y) * k / rad)
                    * whole;
                n.beat = (b.beat + 64.0) as f32 - n.l * beads(b.rate.0);
            }
            // 纹理层级只跟画面大小走。不能按每段当时的宽度选：宽度随流量起伏，跨过界限的那一帧会跳一下
            let lod = ((SILK_H as f32 * 0.05 * k).log2().ceil().max(1.0) as usize).min(SILK_LODS - 1);
            let turn = |v: f64| (v - v.floor() + 1.0) as f32;
            let flow = (turn(-0.30 * b.run), turn(0.4 - 0.13 * b.run));
            for p in pts.windows(2) {
                if p[0].dens.max(p[1].dens) < 2e-3 { continue; }
                let area = around(&p[0], &p[1], SILK_CUT * p[0].wide.max(p[1].wide) + bow(&p[0], &p[1]).2 + 1.0, w, h);
                if area[0] >= area[2] || area[1] >= area[3] { continue; }
                sc.order.push(((p[0].depth + p[1].depth) / 2.0, Thing::Seg(sc.segs.len() as u16), [area[1], area[3]]));
                sc.segs.push(Seg { a: p[0], b: p[1], rgb: b.rgb, area, lod, flow, beads: (b.rate.0 / 40.0).min(1.0) });
            }
            }
            // 贴上盘的地方亮起来，波纹往里传，自己那一圈留一点余辉
            self.field.ripple(b, &self.clock, phase + SWEEP * (JOIN + 0.05), ORBIT * ORBITS[b.slot].0.powf(-1.5), ring, half);

            if sun.fade <= 0.0 { continue; }

            // 飞来时身后拖一道光
            if b.come < COME {
                let show = b.awake * smooth(COME, COME * 0.7, b.come) * smooth(0.0, 0.15, b.come);
                let mut old = Node::default();
                for i in 0..14 {
                    let q = i as f32 / 13.0;
                    let (r, a, high) = b.fly(edge, 0.55 * q);
                    let mut p = spot(r, a, 1.0);
                    p[2] += high;
                    let (px, py, pd, _) = project(p);
                    let rho = len(px, py).max(1e-3);
                    let at = image(rho, pd) / rho / k;
                    let n = Node { x: cx + px * at, y: cy - py * at, depth: pd, wide: (rad / k * lerp(0.75, 0.10, q)).max(1.0), dens: 0.75 * show * (1.0 - q).powi(2) * lerp(1.0, smooth(0.8, 2.6, rho / z.max(0.3)), smooth(0.5, 3.0, pd)), ..Node::default() };
                    let d = len(n.x - old.x, n.y - old.y);
                    if i > 0 && d > 0.05 && d < 8.0 / k {
                        let (tx, ty) = ((n.x - old.x) / d, (n.y - old.y) / d);
                        // 切线取上一段和这一段的中间，拐弯处不露缝
                        let (a, b2) = (Node { tx: if i > 1 { old.tx } else { tx }, ty: if i > 1 { old.ty } else { ty }, ..old }, Node { tx, ty, ..n });
                        let area = around(&a, &b2, a.wide.max(b2.wide) + 1.0, w, h);
                        if area[0] < area[2] && area[1] < area[3] && a.dens > 4e-3 {
                            sc.order.push(((a.depth + b2.depth) / 2.0 + 0.02, Thing::Wire(sc.wires.len() as u16), [area[1], area[3]]));
                            sc.wires.push(Wire { a, b: b2, rgb: b.rgb, area, under: depth >= 0.0 });
                        }
                        old = b2;
                    } else { old = n; }
                }
            }

            // 透镜表：屏幕半径 → 缩放系数，乘上屏幕坐标就是光线在恒星那个深度的位置
            let g = rad * SUN_CUT;
            let rho = len(x, y);
            let reach = image(rho + g, depth) * 1.02 + 2.0 * k;
            sun.step = reach / LENS_N as f32;
            sc.lens.resize(sun.table + LENS_N + 8, 0.0); // 画之前再填
            let sector = |lo: f32, hi: f32, flip: f32| {
                let half = if rho > g * 1.02 { (g / rho).asin_() } else { PI };
                if half > 1.2 { return clip([cx - hi / k, cy - hi / k, cx + hi / k, cy + hi / k], w, h); }
                let mut o = [1e9f32, 1e9, -1e9, -1e9];
                for i in 0..=8 {
                    let (s, c) = (half * (i as f32 / 4.0 - 1.0)).sin_cos();
                    let (ux, uy) = ((x * c - y * s) / rho * flip, (x * s + y * c) / rho * flip);
                    for v in [lo * 0.98, hi * 1.03] { let (a, b) = (cx + ux * v / k, cy - uy * v / k); o = [o[0].min(a), o[1].min(b), o[2].max(a), o[3].max(b)]; }
                }
                clip([o[0] - 2.0, o[1] - 2.0, o[2] + 2.0, o[3] + 2.0], w, h)
            };
            sun.boxes[0] = sector(image((rho - g).max(0.0), depth), reach, 1.0);
            if depth > 1.0 && rho > g * 1.02 {
                let hi = image(g - rho, depth);
                if hi > B_CRIT * 1.01 * z { sun.boxes[1] = sector(image(-rho - g, depth), hi, -1.0); }
            }
            let (p, q) = (sun.boxes[0], sun.boxes[1]);
            let rows = if q[2] > q[0] { [p[1].min(q[1]), p[3].max(q[3])] } else { [p[1], p[3]] };
            sc.order.push((depth, Thing::Sun(sc.suns.len() as u16), rows));
            sc.suns.push(sun);

            if self.bodies[nth + 1..].iter().any(|o| o.id == b.id) { continue; } // 同一个会话又来了一颗，行星归新的
            for m in self.moons.iter().filter(|m| m.star == b.id && m.life > 0.0) { self.stage_moon(&mut sc, m, b, home, ball, depth, &look, &project, &image); }
        }
        self.field.seal();
        self.sky.arcs(&mut sc.arcs, &self.rays, self.cam.0 - INC.0, t, z, smooth(0.0, 1.0, self.clock.dawn), k, w, h, self.scale);

        // 前后关系：远的恒星一组垫在盘面下，从近到远；带子和近的恒星一组盖在上面，从远到近
        let n = h.div_ceil(STRIP);
        for bins in [&mut sc.under, &mut sc.over] { bins.resize(n, Vec::new()); for b in bins { b.clear(); } }
        sc.dots.resize(n, Vec::new());
        for b in &mut sc.dots { b.clear(); }
        let strips = |r: [i32; 2]| if r[0] < r[1] { r[0] as usize / STRIP..(r[1] as usize - 1) / STRIP + 1 } else { 0..0 };
        for (i, a) in sc.arcs.iter().enumerate() { for n in strips([a.area[1], a.area[3]]) { sc.dots[n].push(i as u16); } }
        sc.order.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, what, rows) in &sc.order { if !sc.is_under(*what) { for n in strips(*rows) { sc.over[n].push(*what); } } }
        for (_, what, rows) in sc.order.iter().rev() { if sc.is_under(*what) { for n in strips(*rows) { sc.under[n].push(*what); } } }
        self.scene = sc;
    }

    /// 一颗行星：两个像、身后的轨迹、流向恒星的细气流。`home`、`ball` 是恒星的位置和半径
    fn stage_moon(&self, sc: &mut Scene, m: &Moon, b: &Body, home: [f32; 3], ball: f32, star_depth: f32,
        look: &dyn Fn([f32; 3]) -> [f32; 3], project: &dyn Fn([f32; 3]) -> (f32, f32, f32, f32), image: &dyn Fn(f32, f32) -> f32) {
        let (k, z) = (self.unit(), self.zoom.now);
        let (cx, cy) = (self.w as f32 / 2.0, self.h as f32 / 2.0);
        let life = smooth(0.0, 1.0, m.life) * smooth(0.0, 0.6, b.life);
        let layer = MOON_SLOTS[m.slot].0 as f32;
        // 坠落：先慢后快地盘进恒星，个头不变，轨迹越拖越亮
        let dive = m.fall * m.fall * (0.4 + 0.6 * m.fall);
        let ring = lerp((ball * 1.75 + 0.45 + 0.85 * layer) * (0.25 + 0.75 * life), ball * 0.8, dive);
        // 每颗恒星的行星轨道朝向不同，同一颗恒星的几层只差一点
        let (ta, tb) = (0.55 * (b.slot as f32 * 2.1 + 0.9 + layer * 0.30).sin(), 0.45 * (b.slot as f32 * 1.7 + layer * 0.35).cos());
        let away = |a: f32, r: f32| { let (s, c) = a.sin_cos(); let z = c * ta + s * tb; let n = r / (1.0 + z * z).sqrt(); [c * n, s * n, z * n] };
        let place = |o: [f32; 3]| project([home[0] + o[0], home[1] + o[1], home[2] + o[2]]);
        let under = star_depth >= 0.0;
        let at = m.phase as f32;

        let out = away(at, ring);
        let (x, y, depth, near) = place(out);
        let rad = ((0.15 + 0.13 * m.size) * near).max(1.7 * k) * (0.2 + 0.8 * life);
        let rho = len(x, y).max(0.02);
        // 光从恒星来
        let sun = look([-out[0] / ring, -out[1] / ring, -out[2] / ring]);
        let glow = m.pipe.emit.max(0.9 * dive);
        for flip in [1.0f32, -1.0] {
            // 对面那个像只在恒星转到后方时才有
            if flip < 0.0 && depth < 2.0 { continue; }
            let b = image(rho * flip, depth);
            if flip < 0.0 && b < B_CRIT * 1.04 * z { continue; }
            let slope = ((image(rho * flip + 0.1, depth) - image(rho * flip - 0.1, depth)) / 0.2).abs();
            let (rr, rt) = (rad / k * slope.clamp(0.1, 1.5), (rad * b / rho).min(b * 1.5) / k);
            let show = (rr / 0.7).min(1.0) * if flip < 0.0 { smooth(2.0, 5.0, depth) } else { 1.0 };
            if show < 0.1 { continue; }
            let rr = rr.max(0.7);
            let e = (x / rho * flip, -y / rho * flip);
            let px = (cx + e.0 * b / k, cy + e.1 * b / k);
            let (gr, gt) = (rr * 3.0 + 1.5, rt * 3.0 + 1.5);
            let sag = if gt < b / k { b / k - ((b / k).powi(2) - gt * gt).sqrt() } else { b / k };
            let (hx, hy) = (gt * e.1.abs() + gr * e.0.abs(), gt * e.0.abs() + gr * e.1.abs());
            let (ix, iy) = (-e.0 * sag, -e.1 * sag);
            let area = clip([px.0 - hx + ix.min(0.0), px.1 - hy + iy.min(0.0), px.0 + hx + ix.max(0.0), px.1 + hy + iy.max(0.0)], self.w, self.h);
            if area[0] >= area[2] || area[1] >= area[3] { continue; }
            let light = [sun[0] * e.0 - sun[1] * e.1, sun[0] * e.1 + sun[1] * e.0, sun[2]];
            // 正被自己的恒星挡住的不能点
            let (sx, sy, sd, sm) = project(home);
            let hidden = depth > sd && len(x - sx, y - sy) < ball * sm;
            sc.order.push((depth, Thing::Orb(sc.orbs.len() as u16), [area[1], area[3]]));
            sc.orbs.push(Orb { id: m.id, x: e.0 * b, y: -e.1 * b, depth: if under { depth.max(1e-3) } else { depth.min(-1e-3) }, size: rad / k, hidden, px, b: b / k, e, rr, rt, light, rgb: m.rgb, glow, fade: life * show, area });
        }

        // 细线：沿一串三维点画过去
        let mut string = |n: usize, dot: &dyn Fn(f32) -> ([f32; 3], f32, f32)| {
            let mut pts = [Node::default(); 10];
            for i in 0..n {
                let (o, wide, dens) = dot(i as f32 / (n - 1) as f32);
                let (x, y, d, _) = place(o);
                let rho = len(x, y).max(1e-3);
                let s = image(rho, d) / rho / k;
                // 从黑洞正背后擦过的一小段会被甩到光环对面，淡掉，不然会拉出一条直线
                let dens = dens * lerp(1.0, smooth(0.8, 2.6, rho / z.max(0.3)), smooth(0.5, 3.0, d));
                pts[i] = Node { x: cx + x * s, y: cy - y * s, depth: d, wide, dens, ..Node::default() };
            }
            for i in 0..n {
                let (a, c) = (pts[i.saturating_sub(1)], pts[(i + 1).min(n - 1)]);
                let l = len(c.x - a.x, c.y - a.y).max(1e-4);
                (pts[i].tx, pts[i].ty) = ((c.x - a.x) / l, (c.y - a.y) / l);
            }
            for p in pts[..n].windows(2) {
                if p[0].dens.max(p[1].dens) < 4e-3 || len(p[0].x - p[1].x, p[0].y - p[1].y) > 5.3 / k { continue; }
                let area = around(&p[0], &p[1], p[0].wide.max(p[1].wide) + 1.0, self.w, self.h);
                if area[0] >= area[2] || area[1] >= area[3] { continue; }
                sc.order.push(((p[0].depth + p[1].depth) / 2.0 + 0.02, Thing::Wire(sc.wires.len() as u16), [area[1], area[3]]));
                sc.wires.push(Wire { a: p[0], b: p[1], rgb: m.rgb, area, under });
            }
        };
        let fat = self.scale.max(0.5);
        string(9, &|q| (away(at - (1.25 + 0.9 * m.fall) * q, ring * (1.0 + 0.5 * m.fall * q)), (1.5 - 0.5 * q + 0.7 * m.fall) * fat, (0.42 + 0.9 * m.fall) * life * (1.0 - q) * (1.0 - q)));
        if m.pipe.peak() > 4e-3 {
            string(8, &|q| (away(at + 1.1 * q, lerp(ring, ball * 0.85, q)), (1.7 + 1.1 * q) * fat, 1.5 * m.pipe.past(&self.clock, MOON_FALL * q)));
        }
    }

}
impl Scene {
    fn is_under(&self, t: Thing) -> bool {
        match t { Thing::Sun(i) => self.suns[i as usize].depth >= 0.0, Thing::Orb(i) => self.orbs[i as usize].depth >= 0.0, Thing::Wire(i) => self.wires[i as usize].under, Thing::Seg(_) => false }
    }
}
/// 中线两头的切线偏离弦多少，以及中线最多鼓出弦多远
fn bow(a: &Node, b: &Node) -> (f32, f32, f32) {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let (p, q) = (dx * a.ty - dy * a.tx, dx * b.ty - dy * b.tx);
    (p, q, 0.15 * (p.abs() + q.abs()))
}
fn around(a: &Node, b: &Node, g: f32, w: usize, h: usize) -> [i32; 4] { clip([a.x.min(b.x) - g, a.y.min(b.y) - g, a.x.max(b.x) + g, a.y.max(b.y) + g], w, h) }
fn clip(a: [f32; 4], w: usize, h: usize) -> [i32; 4] {
    [a[0].floor().clamp(0.0, w as f32) as i32, a[1].floor().clamp(0.0, h as f32) as i32, a[2].ceil().clamp(0.0, w as f32) as i32, a[3].ceil().clamp(0.0, h as f32) as i32]
}

// ───────────────────────────── 光线 ─────────────────────────────
/// u(b, ψ)：撞击参数 b 的光线从观察者出发绕过角度 ψ 时的 1/r。b 方向在光子环附近加密
struct Rays { u: Vec<f32>, corr: Vec<f32> }
const RB: usize = 400;
const RP: usize = 512;
const RB_LO: f32 = 2.28; // √B_CRIT，表从 b=0 开始
const RB_STEP: f32 = 6.2 / RB as f32;
const RP_STEP: f32 = TAU / (RP - 1) as f32;
const CORR_STEP: f32 = 1.0 / 16.0;

impl Rays {
    fn new() -> Rays {
        // u'' = 3u² − u，u(0)=0，u'(0)=1/b
        let rk = |u: f32, v: f32, h: f32| {
            let f = |u: f32| 3.0 * u * u - u;
            let (k1, l1) = (v, f(u));
            let (k2, l2) = (v + h / 2.0 * l1, f(u + h / 2.0 * k1));
            let (k3, l3) = (v + h / 2.0 * l2, f(u + h / 2.0 * k2));
            let (k4, l4) = (v + h * l3, f(u + h * k3));
            (u + h / 6.0 * (k1 + 2.0 * k2 + 2.0 * k3 + k4), v + h / 6.0 * (l1 + 2.0 * l2 + 2.0 * l3 + l4))
        };
        let mut u = vec![0.0; RB * RP];
        for (i, row) in u.chunks_exact_mut(RP).enumerate() {
            let s = i as f32 * RB_STEP - RB_LO;
            let b = (B_CRIT + s * s.abs()).max(0.02);
            let mut p = (0.0, 1.0 / b);
            for v in row { *v = p.0; p = if p.0 >= 0.6 { (0.6, 0.0) } else { rk(p.0, p.1, RP_STEP) }; p.0 = p.0.min(0.6); }
        }
        // 总偏折角和弱场公式 4/b 的比值，封顶在 1.6 弧度：再大就是贴着光子环的高阶像，由光子环代表
        let corr = (0..1025).map(|i| {
            let b = (i as f32 * CORR_STEP).max(0.01);
            let mut bend = 1.6f32;
            if b > B_CRIT {
                let (mut p, mut a) = ((0.0f32, 1.0 / b), 0.0f32);
                while a < 5.0 { let q = rk(p.0, p.1, 0.04); if q.0 < 0.0 { a += 0.04 * p.0 / (p.0 - q.0); break; } p = q; a += 0.04; if p.0 > 0.5 { a = 9.0; } }
                bend = (a - PI).min(1.6);
            }
            bend * b / 4.0
        }).collect();
        Rays { u, corr }
    }
    /// 深度 `d`（后方为正）处的光源平面：屏幕半径 b 乘上返回值就是光线到达的位置，负数表示绕到了对面
    fn lens(&self, b: f32, d: f32) -> f32 {
        let x = b / CORR_STEP;
        let strong = if x < 1023.0 { let i = x as usize; lerp(self.corr[i], self.corr[i + 1], x - i as f32) } else { 1.0 + 2.945 / b };
        let c = lerp(1.0, strong, smooth(-8.0, 4.0, d));
        let far = (d * d + b * b).sqrt();
        // (d + far) / b² 的两种写法，各自在一侧不丢精度
        1.0 - 2.0 * c * if d > 0.0 { (d + far) / (b * b) } else { 1.0 / (far - d) }
    }
    /// 每隔 `step` 算一个 `lens`，和逐个算的结果只差舍入
    #[inline(always)]
    fn fill<L: Lanes>(&self, out: &mut [f32], step: f32, d: f32) {
        let mixed = smooth(-8.0, 4.0, d);
        for (n, o) in out.chunks_exact_mut(8).enumerate() {
            let b = L::max((L::load(&RAMP) + L::f(n as f32 * 8.0 - 0.5)) * L::f(step), L::f(0.05));
            let x = L::min(b * L::f(1.0 / CORR_STEP), L::f(1023.0));
            let i = L::int(x);
            let near = beside::<L>(&self.corr, i, 0, x - L::float(i));
            let strong = L::pick(L::lt(x, L::f(1023.0)), near, L::f(1.0) + L::f(2.945) / b);
            let c = L::f(2.0) + (strong - L::f(1.0)) * L::f(2.0 * mixed);
            let far = L::sqrt(L::f(d * d) + b * b);
            let k = if d > 0.0 { (L::f(d) + far) / (b * b) } else { L::f(1.0) / (far - L::f(d)) };
            L::store(L::f(1.0) - c * k, o);
        }
    }
    /// 反过来：光源平面上的半径（负数是对面那个像）→ 屏幕半径。b·lens(b) 单调
    fn image(&self, rho: f32, d: f32) -> f32 {
        let miss = |b: f32| b * self.lens(b, d) - rho;
        // 同侧的像：从弱场公式出发，割线法几步就到
        if rho >= 0.0 {
            let c = 2.6 * (d + (d * d + rho * rho + 30.0).sqrt());
            let mut a = ((rho + (rho * rho + 4.0 * c).sqrt()) * 0.5).max(0.05);
            let mut b = a * 1.04 + 0.01;
            let (mut fa, mut fb) = (miss(a), miss(b));
            for _ in 0..6 {
                if fb.abs() < 1e-4 { return b; }
                if (fb - fa).abs() < 1e-7 { break; }
                let n = (b - fb * (b - a) / (fb - fa)).clamp(b * 0.05, b * 3.0 + 0.1);
                (a, fa) = (b, fb);
                b = n;
                fb = miss(b);
            }
            if fb.abs() < 2e-3 { return b; }
        }
        let (mut lo, mut hi) = (0.0, rho.abs() + 24.0);
        for _ in 0..18 { let m = (lo + hi) * 0.5; if miss(m) < 0.0 { lo = m; } else { hi = m; } }
        (lo + hi) * 0.5
    }
    /// 屏幕上一点（单位 M）的光线两次穿过盘面时的 1/r
    fn cross(&self, x: f32, y: f32, cam: (f32, f32)) -> [f32; 2] {
        let (rs, rc) = cam.1.sin_cos();
        let (si, ci) = cam.0.sin_cos();
        let (x, y) = (x * rc - y * rs, x * rs + y * rc);
        let b = len(x, y).max(1e-6);
        let p = (ci * b).atan2_(-y * si);
        [p, p + PI].map(|p| {
            let s = b - B_CRIT;
            let i = ((s.signum() * s.abs().sqrt() + RB_LO) / RB_STEP).clamp(0.0, RB as f32 - 1.001);
            let j = (p / RP_STEP).clamp(0.0, RP as f32 - 1.001);
            let (a, c, f, g) = (i as usize, j as usize, i.fract(), j.fract());
            let v = |a: usize, c: usize| self.u[a * RP + c];
            lerp(lerp(v(a, c), v(a, c + 1), g), lerp(v(a + 1, c), v(a + 1, c + 1), g), f)
        })
    }
}

const STRETCH: f32 = 0.018; // 采样表不重建时最多容得下多大的缩放（对数）
const ROW_UNIT: f32 = 8.0; // 行号存成 1/8 行
/// 8 个相邻像素、每像素 4 个采样点穿过盘面的位置。光线绕过的角度和黑洞大小无关，只有半径会变：
/// 所以存下半径随大小的变化率，小幅缩放时平移行号就行
#[repr(C, align(4))]
struct Block {
    row: [[i16; 8]; 4],  // 半径，对应丝绸纹理满尺寸的行号，1/8 行
    phi: [[u16; 8]; 4],  // 角度，`TURN` 是一整圈
    mid: [i16; 8],       // 像素中心的半径
    slope: [i16; 8],     // 撞击参数变大 1（自然对数）时行号变多少
    lod: [u16; 8],       // 低 8 位：丝绸纹理用第几层；高 8 位：颜色表用第几层
    gain: [u16; 8],      // 多普勒增亮，1/8192
    at: u32,             // 在这条 8 行里的第几格
}
const PARTS: usize = 4;
/// 每条 8 行在 `blocks` 里从哪到哪：先是第一次穿过盘面的，再是第二次（在后面）
#[derive(Default)]
struct Part { blocks: Vec<Block>, under: Vec<Block>, cuts: Vec<[u32; 2]> }
const STRIP: usize = 8;
/// 旋转网格的 4 个采样位置：横竖方向都有 4 个不同的取值
const SAMPLES: [(f32, f32); 4] = [(0.375, 0.125), (0.875, 0.375), (0.125, 0.625), (0.625, 0.875)];

impl Hole {
    /// 按现在的大小重新查光线表，不积分。盘大时分给几个线程，换大小的那一帧也不会卡
    fn build(&mut self) {
        let mut parts = std::mem::take(&mut self.blocks);
        let hole = &*self;
        if B_DISK * self.built / self.unit() < 90.0 {
            for (i, p) in parts.iter_mut().enumerate() { hole.trace(i, p); }
        } else {
            std::thread::scope(|s| for (i, p) in parts.iter_mut().enumerate() { s.spawn(move || hole.trace(i, p)); });
        }
        self.blocks = parts;
    }
    /// 一份有多少条 8 行
    fn share(&self) -> usize { self.h.div_ceil(STRIP).div_ceil(PARTS) }
    fn trace(&self, part: usize, out: &mut Part) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `avx` 只在检测到 AVX2 时为真
        if self.avx { return unsafe { self.trace_avx(part, out) }; }
        self.trace_with::<Soft>(part, out)
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn trace_avx(&self, part: usize, out: &mut Part) { self.trace_with::<Avx>(part, out) }

    #[inline(always)]
    fn trace_with<L: Lanes>(&self, part: usize, out: &mut Part) {
        let k = self.unit() / self.built;
        out.blocks.clear();
        out.under.clear();
        out.cuts.clear();
        let (rs, rc) = self.shot.1.sin_cos();
        let (si, ci) = self.shot.0.sin_cos();
        let (cx, cy) = (self.w as f32 / 2.0, self.h as f32 / 2.0);
        let reach = B_DISK / k + 1.0;
        let ramp = L::load(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        let first = part * self.share() * STRIP;
        for top in (first..self.h.min(first + self.share() * STRIP)).step_by(STRIP) {
            let start = out.blocks.len() as u32;
            for y in top..(top + STRIP).min(self.h) {
                let dy = (y as f32 + 0.5 - cy).abs();
                if dy > reach { continue; }
                let dx = (reach * reach - dy * dy).sqrt();
                let (x0, x1) = ((cx - dx).max(0.0) as usize & !7, ((cx + dx).max(0.0) as usize + 1).min(self.w));
                for x in (x0..x1).step_by(8) {
                    // [第几次穿过][采样点][像素]
                    let mut row = [[[0.0f32; 8]; 4]; 2];
                    let mut phi = [[0i32; 8]; 4];
                    // 第二次穿过盘面的像只在光子环外面一小圈
                    let gap = (x as f32 - cx).max(cx - x as f32 - 8.0).max(0.0);
                    let seen = if len(gap, y as f32 + 0.5 - cy) * k > 7.4 { 1 } else { 2 };
                    for (s, (ox, oy)) in SAMPLES.iter().enumerate() {
                        let sx = (ramp + L::f(x as f32 + ox - cx)) * L::f(k);
                        let sy = L::f((cy - y as f32 - oy) * k);
                        let (px, py) = (sx * L::f(rc) - sy * L::f(rs), sx * L::f(rs) + sy * L::f(rc));
                        let b = L::sqrt(px * px + py * py + L::f(1e-9));
                        let turn = atan2::<L>(L::f(ci) * px, L::f(0.0) - py);
                        L::store_i(L::int(turn * L::f(TURN as f32 / TAU)), &mut phi[s]);
                        let psi = atan2::<L>(L::f(ci) * b, py * L::f(-si));
                        for c in 0..seen { L::store(disk_row::<L>(&self.rays.u, b, psi, c), &mut row[c][s]); }
                    }
                    // 像素中心再往里、往外各取一点，得到"大小变一点，半径变多少"
                    let mut slope = [[0.0f32; 8]; 2];
                    {
                        let sx = (ramp + L::f(x as f32 + 0.5 - cx)) * L::f(k);
                        let sy = L::f((cy - y as f32 - 0.5) * k);
                        let (px, py) = (sx * L::f(rc) - sy * L::f(rs), sx * L::f(rs) + sy * L::f(rc));
                        let b = L::sqrt(px * px + py * py + L::f(1e-9));
                        let psi = atan2::<L>(L::f(ci) * b, py * L::f(-si));
                        for c in 0..seen { L::store((disk_row::<L>(&self.rays.u, b * L::f(1.02), psi, c) - disk_row::<L>(&self.rays.u, b * L::f(0.98), psi, c)) * L::f(25.0), &mut slope[c]); }
                    }
                    let at = ((y - top) * self.cols + x / 8) as u32;
                    for c in 0..seen {
                        let mut b = Block { row: [[0; 8]; 4], phi: [[0; 8]; 4], mid: [i16::MIN; 8], slope: [0; 8], lod: [0; 8], gain: [0; 8], at };
                        let mut any = false;
                        for l in 0..8 {
                            // 放宽到盘外一点：大小变化时行号会平移进来
                            let r: [f32; 4] = std::array::from_fn(|s| row[c][s][l].clamp(-500.0, LAST + 500.0));
                            let (lo, hi) = (r.iter().fold(9e9f32, |a, &v| a.min(v)), r.iter().fold(-9e9f32, |a, &v| a.max(v)));
                            let tilt = slope[c][l].clamp(-30000.0, 30000.0);
                            let slack = tilt.abs() * STRETCH;
                            if lo - slack >= LAST || hi + slack <= 0.0 { continue; }
                            any = true;
                            let mid = r.iter().sum::<f32>() / 4.0;
                            let foot = (hi.min(LAST + 40.0) - lo.max(-40.0)).max(0.0) * 1.35 + 0.5;
                            // 压得很扁的地方多糊一点，丝才连成线，不会碎成点
                            let lod = (log2(foot * lerp(0.95, 1.6, smooth(3.0, 12.0, foot))).max(0.0) as usize).min(SILK_LODS - 1);
                            b.lod[l] = (Rows::level(foot * 1.35) * SILK_H + lod) as u16;
                            (b.mid[l], b.slope[l]) = ((mid * ROW_UNIT) as i16, tilt as i16);
                            for s in 0..4 {
                                b.row[s][l] = (r[s] * ROW_UNIT) as i16;
                                b.phi[s][l] = ((phi[s][l] + TURN / 2 * c as i32) & (TURN - 1)) as u16;
                            }
                            // 朝我们转过来的一侧更亮
                            let rad = R_IN + mid.clamp(0.0, LAST) * (R_OUT - R_IN) / LAST;
                            let (px, py) = ((x as f32 + l as f32 + 0.5 - cx) * k, (cy - y as f32 - 0.5) * k);
                            let g = (1.0 - 3.0 / rad).max(0.05).sqrt() / (1.0 + (px * rc - py * rs) * si / (rad * rad.sqrt())).max(0.2);
                            b.gain[l] = (g * g * g.sqrt() * 8192.0).min(65535.0) as u16;
                        }
                        if any { if c == 0 { out.blocks.push(b); } else { out.under.push(b); } }
                    }
                }
            }
            out.blocks.append(&mut out.under);
            out.cuts.push([start, out.blocks.len() as u32]);
        }
    }
}
/// 撞击参数 `b`、第一次穿过盘面的角度 `psi` → 第 `c` 次穿过时的半径，换成行号（可以超出盘面）
#[inline(always)]
fn disk_row<L: Lanes>(table: &[f32], b: L::F, psi: L::F, c: usize) -> L::F {
    let zero = L::f(0.0);
    let d = b - L::f(B_CRIT);
    let root = L::sqrt(L::max(d, zero - d));
    let i = (L::pick(L::lt(d, zero), zero - root, root) + L::f(RB_LO)) * L::f(1.0 / RB_STEP);
    let i = L::min(L::max(i, zero), L::f(RB as f32 - 1.01));
    let j = L::min(L::max((psi + L::f(PI * c as f32)) * L::f(1.0 / RP_STEP), zero), L::f(RP as f32 - 1.01));
    let (ib, jb) = (L::int(i), L::int(j));
    let (fi, fj) = (i - L::float(ib), j - L::float(jb));
    let at = L::add(L::mul_small(ib, RP as i32), jb);
    let (a, e) = (beside::<L>(table, at, 0, fj), beside::<L>(table, at, RP as i32, fj));
    let u = L::max(a + (e - a) * fi, L::f(0.03));
    (L::f(1.0) / u - L::f(R_IN)) * L::f(LAST / (R_OUT - R_IN))
}
/// 表里下标 `i + o` 和后一格之间插值
#[inline(always)]
fn beside<L: Lanes>(t: &[f32], i: L::I, o: i32, f: L::F) -> L::F {
    let (a, b) = (L::gather(t, L::add(i, L::i(o))), L::gather(t, L::add(i, L::i(o + 1))));
    a + (b - a) * f
}
#[inline(always)]
fn atan2<L: Lanes>(y: L::F, x: L::F) -> L::F {
    let zero = L::f(0.0);
    let (ax, ay) = (L::max(x, zero - x), L::max(y, zero - y));
    let a = L::min(ax, ay) / L::max(L::max(ax, ay), L::f(1e-12));
    let s = a * a;
    let r = ((s * L::f(-0.046_496_474_9) + L::f(0.159_314_22)) * s - L::f(0.327_622_764)) * s * a + a;
    let r = L::pick(L::lt(ax, ay), L::f(PI / 2.0) - r, r);
    let r = L::pick(L::lt(x, zero), L::f(PI) - r, r);
    L::pick(L::lt(y, zero), zero - r, r)
}

// ───────────────────────────── 丝绸纹理 ─────────────────────────────
const SILK_W: usize = 512; // 丝在角度方向很长，512 格加插值足够；再宽只会多占缓存
const TURN: i32 = SILK_W as i32 * 64; // 角度单位：一圈，低 6 位是插值系数
const SILK_H: usize = 256;
const LAST: f32 = SILK_H as f32 - 1.0;
const SILK_LODS: usize = 6;
const SILK_ROWS: usize = SILK_H * 2 - (SILK_H >> (SILK_LODS - 1));
const SILK_STRIDE: usize = SILK_W + 4; // 右边重复 4 列，插值和一次取 4 字节都不用绕回

/// 横向是角度（循环），纵向是半径；往下接着放 1/2、1/4 … 行数的缩小版，给被压扁的地方用
struct Silk { tex: Vec<u8>, mean: f32, skin: Vec<u8>, beads: Vec<f32> }
impl Silk {
    fn new() -> Silk {
        const OCT: [(usize, usize, f32); 6] = [(5, 17, 0.30), (9, 38, 0.24), (17, 70, 0.19), (31, 112, 0.13), (56, 165, 0.09), (90, 235, 0.05)];
        let noise: Vec<Vec<f32>> = OCT.iter().enumerate().map(|(i, o)| random(o.0 * o.1, 5 + i as u32 * 77)).collect();
        let warp = random(9 * 9, 1004);
        let mut full = vec![0.0f32; SILK_W * SILK_H];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        let part = SILK_H.div_ceil(threads);
        std::thread::scope(|scope| for (n, rows) in full.chunks_mut(part * SILK_W).enumerate() {
            let (noise, warp) = (&noise, &warp);
            scope.spawn(move || for (j, row) in rows.chunks_exact_mut(SILK_W).enumerate() {
                let y0 = (n * part + j) as f32 / SILK_H as f32;
                for (i, v) in row.iter_mut().enumerate() {
                    let x = i as f32 / SILK_W as f32;
                    let y = y0 + (value_noise(warp, 9, 9, x, y0) - 0.5) * 0.07;
                    // 折成一道道脊线，像拉丝
                    *v = noise.iter().zip(OCT).map(|(t, (n, m, a))| { let q = 1.0 - (2.0 * value_noise(t, n, m, x, y) - 1.0).abs(); a * q * q.sqrt() }).sum();
                }
            });
        });
        let stat = |v: &[f32]| { let m = v.iter().sum::<f32>() / v.len() as f32; (m, (v.iter().map(|x| (x - m) * (x - m)).sum::<f32>() / v.len() as f32).sqrt()) };
        let (mean, dev) = stat(&full);
        let mut tex = Vec::with_capacity(SILK_ROWS * SILK_STRIDE);
        let mut lod = full;
        for l in 0..SILK_LODS {
            if l > 0 { lod = (0..lod.len() / 2).map(|i| { let (x, y) = (i % SILK_W, i / SILK_W * 2); (lod[y * SILK_W + x] + lod[(y + 1) * SILK_W + x]) / 2.0 }).collect(); }
            // 平均会把丝抹平，补回大部分反差，压扁的地方也看得见一缕缕
            let boost = lerp(1.0, dev / stat(&lod).1, 0.72);
            for row in lod.chunks_exact(SILK_W) {
                let q = |v: f32| ((mean + (v - mean) * boost) * 255.0).clamp(0.0, 255.0) as u8;
                tex.extend(row.iter().chain(&row[..4]).map(|&v| q(v)));
            }
        }
        Silk { tex, mean, skin: skin(), beads: random(64, 31) }
    }
}
const SKIN: usize = 256;
/// 恒星表面：亮的米粒和暗的缝，两个方向都循环
fn skin() -> Vec<u8> {
    let oct = [(9usize, 0.40f32), (18, 0.34), (37, 0.18), (70, 0.08)];
    let noise = oct.map(|(n, _)| random(n * n, 900 + n as u32));
    let v: Vec<f32> = (0..SKIN * SKIN).map(|i| {
        let (x, y) = ((i % SKIN) as f32 / SKIN as f32, (i / SKIN) as f32 / SKIN as f32);
        oct.iter().zip(&noise).map(|(&(n, a), t)| { let v = value_noise(t, n, n, x, y); a * if n == 18 { 1.0 - (2.0 * v - 1.0).abs() } else { v } }).sum()
    }).collect();
    let (lo, hi) = v.iter().fold((9.0f32, 0.0f32), |a, &v| (a.0.min(v), a.1.max(v)));
    let mut out = Vec::with_capacity(SKIN * (SKIN + 4));
    for row in v.chunks_exact(SKIN) { out.extend(row.iter().chain(&row[..4]).map(|v| (255.0 * smooth(0.15, 0.85, (v - lo) / (hi - lo))) as u8)); }
    out
}
/// n×m 格、两个方向都循环的平滑噪声，x、y 在 0–1
fn value_noise(t: &[f32], n: usize, m: usize, x: f32, y: f32) -> f32 {
    let wave = |f: f32| f * f * (3.0 - 2.0 * f);
    let (x, y) = (x * n as f32, y.rem_euclid(1.0) * m as f32);
    let (a, b) = (x as usize % n, y as usize % m);
    let (f, g) = (wave(x.fract()), wave(y.fract()));
    let (c, d) = ((a + 1) % n, (b + 1) % m);
    lerp(lerp(t[b * n + a], t[b * n + c], f), lerp(t[d * n + a], t[d * n + c], f), g)
}
fn random(n: usize, seed: u32) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x9e37_79b9) | 1;
    (0..n).map(|_| { s ^= s << 13; s ^= s >> 17; s ^= s << 5; (s >> 8) as f32 / 16_777_216.0 }).collect()
}

// ───────────────────────────── 分圈颜色 ─────────────────────────────
/// 半径 → 颜色、亮度、纹理转到哪了。同一条半径按不同模糊宽度存多份，远近压扁的地方查宽的那份，圈和缝不会闪
struct Rows {
    /// [红·亮度, 绿·亮度, 蓝·亮度, 不透明度, 两层转角, 两层权重, 纹理偏置, 波纹表的行首]
    rec: Vec<[f32; 8]>,
    omega: Vec<f32>,
    mean: f32,
    stale: bool,
}
const ROW_LODS: usize = 15; // 每层宽 √2 倍
const TWIST_T: f64 = 26.0; // 一层纹理用多少秒：差速旋转会越拧越紧，两层错开半周期轮流淡入淡出

impl Rows {
    fn level(foot: f32) -> usize { ((log2(foot) * 2.0 + 0.5).max(0.0) as usize).min(ROW_LODS - 1) }
    fn new(mean: f32) -> Rows {
        let omega = (0..SILK_H).map(|i| SPIN * (R_IN + (R_OUT - R_IN) * i as f32 / LAST).powf(-1.5)).collect();
        Rows { rec: vec![[0.0; 8]; SILK_H * ROW_LODS], omega, mean, stale: true }
    }
    /// 圈的占比、颜色、高亮变了才重算
    fn paint(&mut self, bands: &[Zone]) {
        let total = bands.iter().map(|b| b.share.0).sum::<f32>().max(1e-9);
        let mut c = [[0.0f32; 5]; SILK_H]; // 颜色、权重、缝
        for v in &mut c { v[4] = 1.0; }
        let mut a = 0.0;
        for (i, b) in bands.iter().enumerate() {
            let z = a + b.share.0 / total;
            let e = 0.007;
            let lit = b.lit;
            let row = |q: f32| (q * LAST).clamp(0.0, LAST) as usize;
            for j in row(a - e)..=row(z + e) {
                let q = j as f32 / LAST;
                let n = if i == 0 { 1.0 } else { smooth(a - e, a + e, q) } * if i + 1 == bands.len() { 1.0 } else { 1.0 - smooth(z - e, z + e, q) };
                for k in 0..3 { c[j][k] += b.rgb[k].0 * lit * n; }
                c[j][3] += n;
            }
            if i + 1 < bands.len() {
                for j in row(z - 0.04)..=row(z + 0.04) { let d = (j as f32 / LAST - z) / 0.0125; c[j][4] *= 1.0 - 0.93 * b.gap.0 * (-d * d).exp(); }
            }
            a = z;
        }
        // 前缀和，任意宽度的平均都是一次减法
        let mut sum = vec![[0.0f32; 4]; SILK_H + 1];
        for (j, v) in c.iter().enumerate() {
            let q = j as f32 / LAST;
            let r = R_IN + (R_OUT - R_IN) * q;
            let e = (R_IN / r).powf(1.0) * smooth(R_IN, R_IN * 1.13, r) * (1.0 - smooth(R_OUT * 0.93, R_OUT, r)) * 2.1 * v[4];
            let hot = (1.0 - q).powf(2.2) * 0.35;
            let lit = if v[3] > 0.0 { 1.0 / v[3] } else { 0.0 };
            let own: [f32; 3] = std::array::from_fn(|k| v[k] * lit);
            // 越靠里越热，往暖白偏；变暗的圈按同样比例变暗
            let level = own.iter().fold(0.0f32, |a, &b| a.max(b));
            let out: [f32; 3] = std::array::from_fn(|k| lerp(own[k], [1.0, 0.86, 0.66][k] * level.min(1.5), hot) * e);
            // 不透明度跟着亮度走：变暗的圈也变透明
            let dim = if v[3] > 0.0 { bands_lit(bands, q, total) } else { 0.0 };
            for k in 0..3 { sum[j + 1][k] = sum[j][k] + out[k]; }
            sum[j + 1][3] = sum[j][3] + e * dim;
        }
        for l in 0..ROW_LODS {
            let wide = 2f32.powf(l as f32 / 2.0);
            // 每层的第一行和最后一行留作全零：盘外的像素都夹到那里
            for i in 1..SILK_H - 1 {
                let mid = i as f32 + 0.5;
                let at = |x: f32| { let x = x.clamp(0.0, SILK_H as f32); let j = (x as usize).min(SILK_H - 1); std::array::from_fn::<f32, 4, _>(|k| lerp(sum[j][k], sum[j + 1][k], x - j as f32)) };
                let (p, q) = (at(mid - wide / 2.0), at(mid + wide / 2.0));
                for k in 0..4 { self.rec[l * SILK_H + i][k] = (q[k] - p[k]) / wide; }
            }
        }
    }
    /// 每帧：每个半径算一次转角
    fn turn(&mut self, t: f64) {
        let mut now = [[0.0f32; 3]; SILK_H];
        let tau = TWIST_T as f32;
        for (i, v) in now.iter_mut().enumerate() {
            // 不同半径错开一点，不会整张盘一起换
            let p = t / TWIST_T + 0.45 * i as f64 / LAST as f64;
            let (mut off, mut wt) = ([0u32; 2], [0.0f32; 2]);
            for k in 0..2 {
                let p = p + 0.5 * k as f64;
                let round = p as i64 as f64; // p 是正的，截断就是向下取整
                let f = (p - round) as f32;
                wt[k] = 1.0 - (2.0 * f - 1.0).abs();
                // 每轮换一个起始角，图案不会每 26 秒重复一次
                let jump = (round * 0.381_966 + 0.37 * k as f64) % 1.0;
                let turn = self.omega[i] * (f - 0.5) * tau / TAU + jump as f32;
                off[k] = ((turn + 64.0) * TURN as f32) as u32 & (TURN as u32 - 1);
            }
            // 两层混合时方差会掉，除以权重的模长，反差始终一样，看不出换层
            let n = 1.0 / (wt[0] * wt[0] + wt[1] * wt[1]).sqrt();
            let w = wt.map(|w| w * n);
            *v = [f32::from_bits(off[0] | off[1] << 16), f32::from_bits((w[0] * 16384.0) as u32 | ((w[1] * 16384.0) as u32) << 16), self.mean * (1.0 - w[0] - w[1])];
        }
        for level in self.rec.chunks_exact_mut(SILK_H) {
            for (b, (r, now)) in level.iter_mut().zip(&now).enumerate() {
                r[4..7].copy_from_slice(now);
                r[7] = f32::from_bits((b * FIELD_H / SILK_H * FIELD_STRIDE) as u32);
            }
        }
    }
}
fn bands_lit(bands: &[Zone], q: f32, total: f32) -> f32 {
    let mut a = 0.0;
    for b in bands { a += b.share.0 / total; if q <= a { return b.lit.min(1.0); } }
    bands.last().map_or(0.0, |b| b.lit.min(1.0))
}

// ───────────────────────────── 波纹 ─────────────────────────────
const FIELD_W: usize = TURN as usize / 128;
const FIELD_H: usize = 64;
const FIELD_STRIDE: usize = FIELD_W + 4;
/// 盘面上此刻多出来的亮度，极坐标，由各颗恒星的流量历史直接算出，没有粒子
#[derive(Default)]
struct Field { sum: Vec<f32>, tex: Vec<u8>, on: bool, rows: Vec<Ripple> }
/// 某个半径上、和是哪颗恒星无关的部分
struct Ripple { r: f32, gone: f32, near: f32, calm: f32, spin: f32 }
impl Field {
    fn clear(&mut self, wave: f64) {
        if self.tex.is_empty() { self.sum = vec![0.0; FIELD_W * FIELD_H]; self.tex = vec![0; FIELD_STRIDE * FIELD_H]; }
        if self.on { self.sum.fill(0.0); }
        let land = R_OUT - 0.7;
        self.rows.clear();
        self.rows.extend((0..FIELD_H).map(|j| {
            let r = R_IN + (R_OUT - R_IN) * (j as f32 + 0.5) / FIELD_H as f32;
            let near = if r > land { (-((r - land) / 0.4).powi(2)).exp() } else { (-(land - r) / 3.6).exp() };
            // 一道道往里走的波峰
            let crest = 0.55 + 0.45 * ((land - r) * 4.2 - (wave * 6.0 % std::f64::consts::TAU) as f32).cos();
            // 没有回复时只在带子贴上来的地方淡淡亮着
            Ripple { r, gone: ((land - r) / WAVE).max(0.0), near: near * crest, calm: 0.16 * (-((r - land) / 1.1).powi(2)).exp(), spin: SPIN * r.powf(-1.5) }
        }));
        self.on = false;
    }
    /// 气流在 (`ring`, `phi`) 落进盘里：从那里亮起来，一边随盘面转一边往里传，越传越宽越淡
    fn ripple(&mut self, b: &Body, clock: &Clock, phi: f32, follow: f32, ring: f32, half: f32) {
        self.on = true;
        for (row, n) in self.sum.chunks_exact_mut(FIELD_W).zip(&self.rows) {
            let (r, gone) = (n.r, n.gone);
            let amp = b.pipe.past(clock, FALL * (JOIN + 0.05) + gone) * n.near + n.calm * b.life * b.tied();
            let own = 0.30 * b.glow * smooth(half + 0.25, half * 0.6, (r - ring).abs());
            if own > 1e-3 { for v in row.iter_mut() { *v += own; } }
            if amp < 2e-3 { continue; }
            let mid = (phi + (n.spin - follow) * gone) * FIELD_W as f32 / TAU;
            let wide = (0.75 + 0.55 * gone).min(PI) * FIELD_W as f32 / TAU;
            let from = (mid - wide).ceil() as i32;
            for i in from..=(mid + wide) as i32 {
                let d = (i as f32 - mid) / wide;
                let g = 1.0 - d * d;
                row[i.rem_euclid(FIELD_W as i32) as usize] += amp * g * g;
            }
        }
    }
    fn seal(&mut self) {
        if !self.on { return; }
        for (s, d) in self.sum.chunks_exact(FIELD_W).zip(self.tex.chunks_exact_mut(FIELD_STRIDE)) {
            // 很多次叠在一起时慢慢饱和，不会炸白
            for i in 0..FIELD_W { d[i] = (255.0 * s[i] / (1.0 + 0.9 * s[i])).min(255.0) as u8; }
            d.copy_within(0..4, FIELD_W);
        }
    }
}

// ───────────────────────────── 背景星点 ─────────────────────────────
/// 远处的星点。每颗直接解出透镜的两个像，再画成顺着圆周拉长的小弧：比逐像素反查便宜，也不闪
struct Sky { dots: Vec<Dot> }
struct Dot { x: f32, y: f32, speed: f32, size: f32, rgb: [f32; 3] }
impl Sky {
    fn new() -> Sky {
        let r = random(6 * 480, 4242);
        let dots = r.chunks_exact(6).map(|v| {
            let lum = 0.10 + 0.9 * v[3].powi(7);
            let tint = [[0.72, 0.84, 1.0], [1.0, 0.95, 0.88], [0.86, 0.90, 1.0], [1.0, 0.88, 0.76]][(v[4] * 3.99) as usize];
            // 三层：大多很远、几乎不动，少数近处的又大又快。层次靠快慢不同显出来
            let near = if v[5] < 0.70 { 0.0 } else if v[5] < 0.93 { 1.0 } else { 2.0 };
            Dot { x: v[0], y: v[1], speed: [0.35, 1.3, 3.6][near as usize] * (0.85 + 0.3 * v[2]), size: (0.46 + 0.36 * v[3].powi(4)) * (1.0 + 0.45 * near), rgb: tint.map(|c: f32| c * (lum * (0.8 + 0.35 * near)).min(1.3)) }
        }).collect();
        Sky { dots }
    }
    /// `z` 是黑洞现在的大小，扭曲跟着它走；`show` 是淡入
    fn arcs(&self, out: &mut Vec<Arc>, rays: &Rays, pitch: f32, t: f64, z: f32, show: f32, k: f32, w: usize, h: usize, scale: f32) {
        let (fw, fh) = (w as f32, h as f32);
        if show <= 0.0 { return; }
        // 屏幕半径 → 光线在星空那个深度的位置（负数是对面的像），单调；每颗星点二分反查。近黑洞处取得密
        let far = (len(fw, fh) * k * 0.7).max(1.0);
        let mut table = [(0.0f32, 0.0f32); 200];
        for (i, v) in table.iter_mut().enumerate() { let q = i as f32 / 199.0; let b = B_CRIT * z * 0.99 + far * q * q; *v = (b, b * rays.lens(b / z, SKY / z)); }
        let find = |rho: f32| {
            let i = table.partition_point(|v| v.1 < rho).clamp(1, 199);
            let (a, c) = (table[i - 1], table[i]);
            let slope = (c.0 - a.0) / (c.1 - a.1).max(1e-4);
            ((a.0 + (rho - a.1) * slope).max(a.0), slope)
        };
        for d in &self.dots {
            // 星空缓缓横移，经过黑洞时弧线就跟着流动
            let u = (d.x as f64 + t * 0.0042 * d.speed as f64).rem_euclid(1.0) as f32 - 0.5;
            // 镜头抬高压低时，近处的星点挪得多
            let (x, y) = (u * fw * 1.25 * k, ((d.y - 0.5 + 0.03 * (u * 3.0).sin()) * fh * 1.25) * k + pitch * d.speed * 9.0);
            let rho = len(x, y).max(0.02);
            let (ex, ey) = (x / rho, y / rho);
            for (flip, (b, slope)) in [(1.0, find(rho)), (-1.0, find(-rho))] {
                // 近处的在黑洞前面，光不经过黑洞，不弯
                let (b, slope) = if d.speed < 2.5 { (b, slope) } else if flip > 0.0 { (rho, 1.0) } else { continue };
                let (ex, ey) = (ex * flip, ey * flip);
                let (px, py, bp) = (ex * b / k, -ey * b / k, b / k);
                // 向四周淡出，看不出窗口边界
                let mask = 1.0 - smooth(0.45, 0.97, len(px / fw * 2.0, py / fh * 2.0));
                if mask <= 0.004 { continue; }
                let s = d.size * scale.powf(0.6);
                let thin = s * slope.clamp(0.1, 1.0);
                let sr = thin.max(0.56);
                let st = (s * b / rho).clamp(sr, bp * 0.9 + sr);
                // 比一个像素还细的按能量变暗；透镜拉长的弧更显眼
                let amp = 1.25 * show * mask * (thin / sr) * (st / sr).min(12.0).powf(0.35);
                if amp * d.rgb[2].max(d.rgb[0]) < 0.004 { continue; }
                let (gr, gt) = (sr * 2.2, (st * 2.2).min(bp * 1.6 + 2.0));
                // 弧的包围盒：弦长加上弯下去的那段
                let sag = if gt < bp { bp - (bp * bp - gt * gt).sqrt() } else { bp };
                let (cx, cy) = (fw / 2.0 + px, fh / 2.0 + py);
                let (hx, hy) = (gt * ey.abs() + gr, gt * ex.abs() + gr);
                let (ix, iy) = (-ex * sag, ey * sag);
                let area = clip([cx - hx + ix.min(0.0), cy - hy + iy.min(0.0), cx + hx + ix.max(0.0), cy + hy + iy.max(0.0)], w, h);
                if area[0] < area[2] && area[1] < area[3] { out.push(Arc { b: bp, ex, ey: -ey, sr: 1.0 / (sr * 2.2), st: 1.0 / (st * 2.2), rgb: d.rgb.map(|c| c * amp), area }); }
            }
        }
    }
}

// ───────────────────────────── 柔光 ─────────────────────────────
/// 四分之一分辨率，比画面晚一帧
struct Bloom { w: usize, h: usize, src: Vec<f32>, out: Vec<f32>, tmp: Vec<f32>, /// `out` 过了色调映射的样子，给没有别的内容的地方直接用
    toned: Vec<f32>, half: Vec<f32>, quarter: Vec<f32>, fade: (Vec<f32>, Vec<f32>) }
impl Bloom {
    fn new(w: usize, h: usize) -> Bloom {
        let (w, h) = (w.next_multiple_of(8) / 4 + 2, h.div_ceil(4) + 2); // 四周各留一格
        let n = (w * h * 3).next_multiple_of(8);
        Bloom { w, h, src: vec![0.0; n], out: vec![0.0; n], tmp: vec![0.0; n], toned: vec![0.0; n], half: Vec::new(), quarter: Vec::new(), fade: (edge_fade(w, w, 0.24), edge_fade(h, h, 0.24)) }
    }
    #[inline(always)]
    fn blur<L: Lanes>(&mut self, tone: &[f32]) {
        let (w, h) = (self.w, self.h);
        let (w2, h2) = (w.div_ceil(2) + 2, h.div_ceil(2) + 2);
        let (w4, h4) = (w2.div_ceil(2) + 2, h2.div_ceil(2) + 2);
        self.half.resize(w2 * h2 * 3, 0.0);
        self.quarter.resize(w4 * h4 * 3, 0.0);
                let plane = |v: &mut [f32], n: usize, p: usize| -> std::ops::Range<usize> { debug_assert!(v.len() >= 3 * n); p * n..(p + 1) * n };
        for p in 0..3 {
            let s = plane(&mut self.src, w * h, p);
            let a = plane(&mut self.half, w2 * h2, p);
            let b = plane(&mut self.quarter, w4 * h4, p);
            shrink(&self.src[s.clone()], w, h, &mut self.half[a.clone()], w2, h2);
            soften(&mut self.half[a.clone()], &mut self.tmp, w2, h2, 1);
            shrink(&self.half[a.clone()], w2, h2, &mut self.quarter[b.clone()], w4, h4);
            soften(&mut self.half[a.clone()], &mut self.tmp, w2, h2, 1);
            soften(&mut self.quarter[b.clone()], &mut self.tmp, w4, h4, 3);
            self.out[s.clone()].copy_from_slice(&self.src[s.clone()]);
            soften(&mut self.out[s.clone()], &mut self.tmp, w, h, 1);
            // 近处一圈亮边、中等的光晕、很远很淡的一层
            grow(&self.quarter[b], &mut self.tmp, w4, h4, &mut self.half[a.clone()], w2, h2, 0.55, 0.38);
            grow(&self.half[a], &mut self.tmp, w2, h2, &mut self.out[s.clone()], w, h, 0.42, 1.0);
            // 光晕早早淡出，靠近窗口边缘时看不出被切断
            for (row, fy) in self.out[s].chunks_exact_mut(w).zip(&self.fade.1) { for (v, fx) in row.iter_mut().zip(&self.fade.0) { *v *= fx * fy; } }
        }
        for (o, t) in self.out.chunks_exact(8).zip(self.toned.chunks_exact_mut(8)) { L::store(toned::<L>(tone, L::load(o)), t); }
    }
}
impl Bloom {
    /// 第 `j` 行横向放宽 4 倍
    #[inline(always)]
    fn widen<L: Lanes>(&self, j: usize, out: &mut [Wide]) {
        let j = j.min(self.h - 1);
        for p in 0..6 {
            let row = &if p < 3 { &self.out } else { &self.toned }[(p % 3 * self.h + j) * self.w..][..self.w];
            for (o, c) in out.iter_mut().zip(row.windows(4).step_by(2)) { L::store(L::widen(c), &mut o.0[p]); }
        }
        for o in out { let v = L::max(L::load(&o.0[3]), L::max(L::load(&o.0[4]), L::load(&o.0[5]))); L::store(v, &mut o.0[6]); }
    }
}
/// 长宽各缩一半（四格平均），目标四周留一格
#[inline(always)]
fn shrink(s: &[f32], w: usize, h: usize, d: &mut [f32], dw: usize, dh: usize) {
    d.fill(0.0);
    for y in 0..h / 2 {
        if y + 1 >= dh { break; }
        let (a, b) = (&s[2 * y * w..][..w], &s[(2 * y + 1) * w..][..w]);
        let o = &mut d[(y + 1) * dw + 1..][..w / 2];
        for (x, o) in o.iter_mut().enumerate() { *o = (a[2 * x] + a[2 * x + 1] + b[2 * x] + b[2 * x + 1]) * 0.25; }
    }
}
/// d = d·own + 放大两倍的 s·add，双线性
#[inline(always)]
fn grow(s: &[f32], tmp: &mut [f32], sw: usize, sh: usize, d: &mut [f32], w: usize, h: usize, own: f32, add: f32) {
    // 先竖着混成一行，再横着放大：没有逐格的越界判断，编译器能一次算 8 个
    let half = w / 2;
    let row = &mut tmp[..half + 2];
    for y in 0..h {
        // 源格子 (y/2)+1 的中心对着目标 y=2j+0.5
        let (j, f) = if y & 1 == 0 { (y / 2, 0.75) } else { (y / 2 + 1, 0.25) };
        let (a, b) = (&s[j * sw..][..sw], &s[(j + 1).min(sh - 1) * sw..][..sw]);
        let o = &mut d[y * w..][..w];
        let n = sw.min(half + 2);
        for ((v, a), b) in row.iter_mut().zip(&a[..n]).zip(&b[..n]) { *v = a + (b - a) * f; }
        for i in n..half + 2 { row[i] = row[n - 1]; }
        let (l, m, r) = (&row[..half], &row[1..][..half], &row[2..][..half]);
        for (((o, l), m), r) in o.as_chunks_mut::<2>().0.iter_mut().zip(l).zip(m).zip(r) {
            *o = [o[0] * own + (l * 0.25 + m * 0.75) * add, o[1] * own + (m * 0.75 + r * 0.25) * add];
        }
    }
}
/// 1-4-6-4-1 横竖各一遍，重复几次就很接近高斯；边外当作黑
#[inline(always)]
fn soften(v: &mut [f32], tmp: &mut [f32], w: usize, h: usize, times: usize) {
    if w < 5 || h < 5 { return; }
    let k = [0.0625f32, 0.25, 0.375];
    for _ in 0..times {
        let t = &mut tmp[..w * h];
        for y in 0..h {
            let (s, d) = (&v[y * w..][..w], &mut t[y * w..][..w]);
            for x in 0..w - 4 { d[x + 2] = (s[x] + s[x + 4]) * k[0] + (s[x + 1] + s[x + 3]) * k[1] + s[x + 2] * k[2]; }
            for x in [0, 1, w - 2, w - 1] {
                let g = |i: isize| if i >= 0 && (i as usize) < w { s[i as usize] } else { 0.0 };
                let x = x as isize;
                d[x as usize] = (g(x - 2) + g(x + 2)) * k[0] + (g(x - 1) + g(x + 1)) * k[1] + g(x) * k[2];
            }
        }
        for y in 0..h {
            let line = |o: isize| { let y = y as isize + o; if y >= 0 && (y as usize) < h { Some(&t[y as usize * w..][..w]) } else { None } };
            let d = &mut v[y * w..][..w];
            let c = line(0).unwrap_or(&[]);
            for x in 0..w { d[x] = c[x] * k[2]; }
            for (o, k) in [(-2, k[0]), (2, k[0]), (-1, k[1]), (1, k[1])] { if let Some(l) = line(o) { for x in 0..w { d[x] += l[x] * k; } } }
        }
    }
}

// ───────────────────────────── 每帧绘制 ─────────────────────────────
/// 相邻 8 个像素的线性光：红绿蓝、不透明度、露出来的黑洞影子。放在一起，一次算完
#[derive(Clone, Copy, Default)]
#[repr(C, align(32))]
struct Cell { rgb: [[f32; 8]; 3], a: [f32; 8], veil: [f32; 8] }
/// 放宽到全分辨率的一行柔光：红绿蓝，过了色调映射的红绿蓝，以及后三个里最亮的
#[derive(Clone, Copy, Default)]
#[repr(C, align(32))]
struct Wide([[f32; 8]; 7]);
const TONE_EPS: f32 = 1.0 / 512.0;
const TONE_BASE: i32 = (0x3f80_0000 - (9 << 23)) >> 16; // TONE_EPS 的浮点位模式
const TONE_N: usize = 13 * 128 + 1;
/// 线性光 → 0–255。按浮点数的位模式分格：越暗格子越细，查一次就够
fn tone_table() -> Vec<f32> {
    (0..TONE_N).map(|i| {
        let at = |o: u32| f32::from_bits((((TONE_BASE + i as i32) as u32) << 16) + o);
        let x = (at(0x8000) - TONE_EPS - if i == 0 { at(0x8000) - TONE_EPS } else { 0.0 }).max(0.0);
        // 最暗的一段压成直线（和 sRGB 一样）：不然很淡的光晕会在边上突然亮起来，浅色桌面上看得见轮廓
        255.0 * (1.0 - (-x * 1.55).exp()).powf(1.0 / 2.2) * (x / (x + 0.006))
    }).collect()
}
/// 64×64 的固定抖动：大片很淡的光晕量化成 8 位时不出现一圈圈台阶
fn dither_tile() -> Vec<[f32; 8]> {
    let v: Vec<f32> = (0..64 * 64).map(|i| { let v = 0.067_110_56 * (i % 64) as f32 + 0.005_837_15 * (i / 64) as f32; (52.982_918 * v.fract()).fract() * 0.98 + 0.01 }).collect();
    v.as_chunks().0.to_vec()
}
/// 靠近窗口边缘淡到 0，哪里都看不出方框
fn edge_fade(n: usize, len: usize, part: f32) -> Vec<f32> {
    let m = n as f32 * part;
    (0..len).map(|i| smooth(0.0, m, (i as f32 + 0.5).min(n as f32 - i as f32 - 0.5))).collect()
}

impl Hole {
    fn draw(&mut self, dst: &mut [u32]) -> [usize; 4] {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `avx` 只在检测到 AVX2 时为真
        if self.avx { return unsafe { self.draw_avx(dst) }; }
        self.draw_with::<Soft>(dst)
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn draw_avx(&mut self, dst: &mut [u32]) -> [usize; 4] { self.draw_with::<Avx>(dst) }

    #[inline(always)]
    fn draw_with<L: Lanes>(&mut self, dst: &mut [u32]) -> [usize; 4] {
        let k = self.unit();
        let z = self.zoom.now;
        let level = self.bright.0 * self.zoom.flash();
        // 小的时候盘面只有十几个像素宽，亮一点才认得出
        let small = level * (1.0 + 0.45 * smooth(0.5, 0.12, z));
        let shift = (self.built / z).ln() * ROW_UNIT;
        for u in &self.scene.suns { self.rays.fill::<L>(&mut self.scene.lens[u.table..][..LENS_N + 8], u.step / z, u.depth / z); }
        // 柔光用上一帧的画面算。必须每帧更新：隔帧更新省 0.1 毫秒，但 48 帧下亮度会两帧一跳
        self.bloom.blur::<L>(&self.tone);
        let mut seen = [usize::MAX, usize::MAX, 0, 0];
        let mut wide_at = usize::MAX;
        let share = self.share();
        for (n, top) in (0..self.h).step_by(STRIP).enumerate() {
            let s = &mut self.strip[..];
            let v = View { cx: self.w as f32 / 2.0, cy: self.h as f32 / 2.0, k, level, top, rows: STRIP.min(self.h - top), cols: self.cols };
            // 从前往后：盘面第一次、第二次穿过，影子和光子环，背后的恒星一组（近的先），星点
            let part = &self.blocks[n / share];
            let [a, e] = part.cuts[n % share];
            let (blocks, sc) = (&part.blocks[a as usize..e as usize], &self.scene);
            if self.field.on { disk::<L, true>(s, blocks, &self.rows.rec, &self.silk.tex, &self.field.tex, small, shift); }
            else { disk::<L, false>(s, blocks, &self.rows.rec, &self.silk.tex, &self.field.tex, small, shift); }
            core::<L>(s, &v, z);
            for what in &sc.under[n] { match *what {
                Thing::Sun(i) => sun::<L>(s, &v, &sc.suns[i as usize], &sc.lens, &self.silk.skin),
                Thing::Orb(i) => orb::<L>(s, &v, &sc.orbs[i as usize]),
                Thing::Wire(i) => wire::<L>(s, &v, &sc.wires[i as usize]),
                Thing::Seg(_) => {}
            } }
            for &i in &sc.dots[n] { arc::<L>(s, &v, &sc.arcs[i as usize]); }
            // 再从后往前盖上：带子、身前的恒星和行星
            for what in &sc.over[n] { match *what {
                Thing::Seg(i) => {
                    let g = &sc.segs[i as usize];
                    if g.a.tx * g.b.tx + g.a.ty * g.b.ty < 0.5 { stream::<L, true>(s, &v, g, &self.silk.tex, &self.silk.beads); }
                    else { stream::<L, false>(s, &v, g, &self.silk.tex, &self.silk.beads); }
                }
                Thing::Sun(i) => sun::<L>(s, &v, &sc.suns[i as usize], &sc.lens, &self.silk.skin),
                Thing::Orb(i) => orb::<L>(s, &v, &sc.orbs[i as usize]),
                Thing::Wire(i) => wire::<L>(s, &v, &sc.wires[i as usize]),
            } }
            gather_glow::<L>(s, &mut self.bloom, &v);
            for (y, cells) in (top..top + v.rows).zip(s.chunks_exact_mut(self.cols)) {
                // 柔光的第 j、j+1 行夹着这一行；每 4 行才往下换一次
                let at = (y as f32 + 0.5) / 4.0 + 0.5;
                let j = at as usize;
                if j != wide_at {
                    self.wide.swap(0, 1);
                    if j != wide_at.wrapping_add(1) { self.bloom.widen::<L>(j, &mut self.wide[0]); }
                    self.bloom.widen::<L>(j + 1, &mut self.wide[1]);
                    wide_at = j;
                }
                let dither: &[[f32; 8]; 8] = self.dither[(y & 63) * 8..][..8].try_into().unwrap();
                let out = &mut dst[y * self.w..][..self.w];
                if let Some((x0, x1)) = finish::<L>(cells, &self.wide, at.fract(), &self.tone, dither, &self.fade.0, self.fade.1[y], out) {
                    seen = [seen[0].min(x0), seen[1].min(y), seen[2].max(x1), seen[3].max(y + 1)];
                }
            }
        }
        if seen[2] == 0 { [0; 4] } else { [seen[0], seen[1], seen[2] - seen[0], seen[3] - seen[1]] }
    }
}
/// 正在画的这一条
struct View { cx: f32, cy: f32, k: f32, level: f32, top: usize, rows: usize, cols: usize }
impl View {
    /// 包围盒落在这一条里的行，和横向第几格到第几格
    #[inline(always)]
    fn cut(&self, a: &[i32; 4]) -> Option<(std::ops::Range<usize>, usize, usize)> {
        let (y0, y1) = ((a[1] as usize).max(self.top), (a[3] as usize).min(self.top + self.rows));
        if y0 >= y1 || a[0] >= a[2] { return None; }
        Some((y0..y1, a[0] as usize / 8, (a[2] as usize).div_ceil(8)))
    }
    /// 第 `y` 行第 `from`..`to` 格，连同格子的序号
    #[inline(always)]
    fn cells<'a>(&self, s: &'a mut [Cell], y: usize, from: usize, to: usize) -> impl Iterator<Item = (usize, &'a mut Cell)> {
        let to = to.min(self.cols);
        let from = from.min(to);
        (from..to).zip(&mut s[(y - self.top) * self.cols..][from..to])
    }
}
const RAMP: [f32; 8] = [0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5];
/// 第 `col` 格 8 个像素中心的横坐标，减去 `from`
#[inline(always)]
fn across<L: Lanes>(col: usize, from: f32) -> L::F { L::load(&RAMP) + L::f((col * 8) as f32 - from) }
/// p = p·keep + v
#[inline(always)]
fn blend<L: Lanes>(p: &mut [f32; 8], keep: L::F, v: L::F) { L::store(L::load(p) * keep + v, p); }

#[inline(always)]
fn disk<L: Lanes, const FIELD: bool>(s: &mut [Cell], blocks: &[Block], rec: &[[f32; 8]], tex: &[u8], field: &[u8], level: f32, shift: f32) {
    let (mask, one) = (L::i(TURN - 1), L::f(1.0));
    for b in blocks {
        // 大小和建表时不同：按变化率平移行号，再换到各自那一层
        let move_by = L::int(L::float(L::load_i16(&b.slope)) * L::f(shift));
        let lods = L::load_u16(&b.lod);
        let lod = L::and(lods, L::i(255));
        let tall = L::shrv(L::i(2 * SILK_H as i32), lod);
        let (base, end) = (L::sub(L::i(2 * SILK_H as i32), tall), L::sub(L::shr::<1>(tall), L::i(1)));
        let down = L::add(lod, L::i(3));
        let mid = L::imin(L::shr::<3>(L::imax(L::add(L::load_i16(&b.mid), move_by), L::i(0))), L::i(SILK_H as i32 - 1));
        let c = L::records(rec, L::add(L::sub(lods, lod), mid));
        let (off, w) = (L::bits(c[4]), L::bits(c[5]));
        let (off0, off1) = (L::and(off, L::i(0xffff)), L::shr::<16>(off));
        let bias = c[6] - L::f(0.36);
        let (mut sum, mut sq) = (L::f(0.0), L::f(0.0));
        for n in 0..4 {
            let row = L::shrv(L::imax(L::add(L::load_i16(&b.row[n]), move_by), L::i(0)), down);
            let row = L::mul_small(L::add(L::imin(row, end), base), SILK_STRIDE as i32);
            let phi = L::load_u16(&b.phi[n]);
            let (p0, p1) = (L::and(L::sub(phi, off0), mask), L::and(L::sub(phi, off1), mask));
            let v = L::silk(tex, L::add(row, L::shr::<6>(p0)), L::and(p0, L::i(63)), L::add(row, L::shr::<6>(p1)), L::and(p1, L::i(63)), w);
            let v = L::max(v + bias, L::f(0.0));
            sum = sum + v;
            sq = sq + v * v;
        }
        let mut lum = L::f(0.07) + sq * L::f(3.3);
        if FIELD {
            let phi = L::load_u16(&b.phi[0]);
            let f = L::pair(field, L::add(L::bits(c[7]), L::shr::<7>(phi)), L::shl::<1>(L::and(phi, L::i(127))));
            lum = lum * (one + f * L::f(2.3)) + f * L::f(0.10);
        }
        let d = &mut s[b.at as usize];
        let a = L::load(&d.a);
        let open = one - a;
        let lum = lum * L::float(L::load_u16(&b.gain)) * L::f(level / 8192.0) * open;
        for (p, c) in d.rgb.iter_mut().zip(c) { blend::<L>(p, one, c * lum); }
        L::store(a + open * L::min(c[3] * (L::f(0.35) + sum * L::f(0.45)), L::f(0.93)), &mut d.a);
    }
}

/// 黑洞的影子和光子环：只看离中心多远，每帧直接算
#[inline(always)]
fn core<L: Lanes>(s: &mut [Cell], v: &View, z: f32) {
    let (one, zero) = (L::f(1.0), L::f(0.0));
    let k = v.k / z;
    let reach = 6.6 / k + 2.0;
    // 光子环真实宽度不到一个像素：按能量守恒摊到至少 0.6 个像素宽，锐利又没有锯齿；黑洞很小时再提亮一些
    let wide = (0.6 * k).max(0.055);
    let peak = (0.13 / wide).max(0.35 + 0.45 * smooth(0.15, 0.6, k));
    let (y0, y1) = ((v.cy - reach).max(0.0) as usize, (v.cy + reach).max(0.0) as usize + 1);
    let (c0, c1) = ((v.cx - reach).max(0.0) as usize / 8, ((v.cx + reach).max(0.0) as usize / 8 + 1).min(v.cols));
    for y in v.top.max(y0)..(v.top + v.rows).min(y1) {
        let py = L::f((v.cy - y as f32 - 0.5) * k);
        for (c, d) in v.cells(s, y, c0, c1) {
            let px = across::<L>(c, v.cx) * L::f(k);
            let b = L::sqrt(px * px + py * py + L::f(1e-6));
            let out = b - L::f(B_CRIT + 0.05);
            // (1 − t²)⁴ ≈ 高斯
            let (t1, t2) = (out * L::f(0.5 / wide), out * L::f(0.5 / 0.42));
            let (g1, g2) = (L::max(one - t1 * t1, zero), L::max(one - t2 * t2, zero));
            let (g1, g2) = (g1 * g1, g2 * g2);
            let ring = g1 * g1 * L::f(peak) + g2 * g2 * L::pick(L::lt(L::f(B_CRIT), b), L::f(0.10), L::f(0.05));
            let a = L::load(&d.a);
            let open = one - a;
            let e = ring * (one - px * L::f(0.38) / b) * open * L::f(v.level);
            for (p, c) in d.rgb.iter_mut().zip([1.0, 0.89, 0.76]) { blend::<L>(p, one, e * L::f(c)); }
            let dark = L::min(L::max((L::f(B_CRIT) - b) * L::f(1.0 / k) + L::f(0.5), zero), one) * open;
            L::store(dark, &mut d.veil);
            L::store(a + dark, &mut d.a);
        }
    }
}
/// 横向最多记多少块，更宽的画面右边那部分不筛
const WIDEST: usize = 512;
/// 从第 `x0` 块起，这一条里的每一块有没有可能照到。
/// 透镜只改变离黑洞中心的距离、不改变方向，而且单调：块里的点离块中心映过去的位置不会超过 `far`，据此只会多留、不会漏掉
#[inline(always)]
fn near<L: Lanes>(v: &View, u: &Sun, table: &[f32], x0: usize, lit: &mut [bool]) {
    let half = L::f(5.7 * v.k); // 半条对角线，8 像素见方的块
    let py = L::f((v.cy - v.top as f32 - 4.0) * v.k);
    let zero = L::f(0.0);
    for (i, out) in lit.chunks_mut(8).enumerate() {
        let px = (L::load(&RAMP) * L::f(8.0) + L::f(((x0 + i * 8) * 8) as f32 - v.cx)) * L::f(v.k);
        let b = L::sqrt(px * px + py * py);
        let (b0, b1) = (L::max(b - half, zero), b + half);
        let (l, l0, l1) = (lens_at::<L>(table, b, u.step), lens_at::<L>(table, b0, u.step), lens_at::<L>(table, b1, u.step));
        let (f, f0, f1) = (b * l, b0 * l0, b1 * l1);
        let size = |v: L::F| L::max(v, zero - v);
        let turn = L::min(half * L::f(1.6) / L::max(b, L::f(1e-3)), L::f(2.0));
        let far = L::max(f1 - f, f - f0) + L::max(size(f0), size(f1)) * turn;
        let (dx, dy) = (px * l - L::f(u.x), py * l - L::f(u.y));
        // 离黑洞中心太近的地方角度没有意义，一律留下
        let gap = L::pick(L::lt(b, half * L::f(2.0)), zero, L::sqrt(dx * dx + dy * dy) - far);
        let mut t = [0.0; 8];
        L::store(gap, &mut t);
        for (o, g) in out.iter_mut().zip(t) { *o = g < u.rad * SUN_CUT * 1.001; }
    }
}
/// 透镜表在屏幕半径 `b` 处的值
#[inline(always)]
fn lens_at<L: Lanes>(table: &[f32], b: L::F, step: f32) -> L::F {
    let i = L::min(b * L::f(1.0 / step), L::f(LENS_N as f32));
    let n = L::int(i);
    let (p, q) = (L::gather(table, n), L::gather(table, L::add(n, L::i(1))));
    p + (q - p) * (i - L::float(n))
}

/// 恒星：每个像素先过透镜表，找到光线在恒星那个深度的位置，再按普通圆球着色。
/// 拉成弧、对面第二个像、正后方成环都由这一步自然得到
#[inline(always)]
fn sun<L: Lanes>(s: &mut [Cell], v: &View, u: &Sun, lens: &[f32], skin: &[u8]) {
    let table = &lens[u.table..][..LENS_N + 2];
    let (one, zero) = (L::f(1.0), L::f(0.0));
    let inv = 1.0 / u.rad;
    let hot = [1.0, 0.95, 0.88];
    // 圆球（含拉长的尖和最软的边）不会超出的距离，外面只有日冕
    let body2 = ((1.0 + 2.0 * v.k * inv) / (1.0 - 0.58 * u.pull.min(PULL))).powi(2);
    for (n, area) in u.boxes.iter().enumerate() {
        let Some((ys, x0, x1)) = v.cut(area) else { continue };
        // 转到黑洞背后时包围盒里大半是空的：先整块（8×8）看一遍，照不到的跳过
        let mut lit = [true; WIDEST];
        near::<L>(v, u, table, x0, &mut lit[x0.min(WIDEST)..x1.min(WIDEST)]);
        for y in ys {
            let py = L::f((v.cy - y as f32 - 0.5) * v.k);
            for (c, d) in v.cells(s, y, x0, x1) {
                if c < WIDEST && !lit[c] { continue; }
                // 两个包围盒重叠的地方只画一次
                if n == 1 { let a = &u.boxes[0]; let y = y as i32; if y >= a[1] && y < a[3] && c >= a[0] as usize / 8 && c < (a[2] as usize).div_ceil(8) { continue; } }
                let px = across::<L>(c, v.cx) * L::f(v.k);
                let b = L::sqrt(px * px + py * py);
                let i = L::min(b * L::f(1.0 / u.step), L::f(LENS_N as f32));
                let ib = L::int(i);
                let (l0, l1) = (L::gather(table, ib), L::gather(table, L::add(ib, L::i(1))));
                let l = l0 + (l1 - l0) * (i - L::float(ib));
                let (dx, dy) = ((px * l - L::f(u.x)) * L::f(inv), (py * l - L::f(u.y)) * L::f(inv));
                let d2 = dx * dx + dy * dy;
                if !L::any(L::lt(d2, L::f(SUN_CUT * SUN_CUT))) { continue; }
                let edge = L::max(one - d2 * L::f(1.0 / (SUN_CUT * SUN_CUT)), zero);
                let halo = edge * edge * edge * L::f(0.50 * u.heat.1) / (L::f(0.35) + d2 * L::f(0.85));
                let a = L::load(&d.a);
                let vis = one - a * L::f(1.0 - u.front);
                let vis = vis * vis * L::f(u.fade * v.level); // 平方：恒星太亮，盘面得挡得更实
                if !L::any(L::lt(d2, L::f(body2))) {
                    let e = halo * vis;
                    for (p, c) in d.rgb.iter_mut().zip(u.rgb) { blend::<L>(p, one, e * L::f(c)); }
                    continue;
                }
                // 被扯的时候朝气流方向拉成水滴
                let (al, sd) = (dx * L::f(u.dir.0) + dy * L::f(u.dir.1), dy * L::f(u.dir.0) - dx * L::f(u.dir.1));
                let ahead = L::max(al, zero) * L::f(u.pull);
                let (al, sd) = (al / (one + ahead * L::f(0.58)), sd * (one + ahead * ahead * L::f(0.75)));
                let e2 = al * al + sd * sd;
                let e = L::sqrt(e2);
                // 边缘宽度按这里的放大率换算，弧线两侧一样锐利
                let grad = L::max(l + b * (l1 - l0) * L::f(1.0 / u.step), L::max(l, zero - l));
                let soft = L::f(v.k * inv) * L::max(grad, L::f(0.35));
                // 比一个像素还细的弧按宽度变淡，不会断成虚线
                let fine = one / soft;
                let disc = L::min(L::max((one - e) * fine + L::f(0.5), zero), one) * L::min(fine * L::f(1.3), one);
                let limb = L::f(0.32) + L::f(0.68) * L::sqrt(L::max(one - e2, zero));
                let mut lit = limb;
                if L::any(L::lt(zero, disc)) {
                    // 两层流向不同的纹理相乘，表面像在翻滚；越靠边越挤，像球面
                    let bulge = one + e2 * L::f(0.40);
                    let (gx, gy) = (dx * bulge, dy * bulge);
                    let a = skin_at::<L>(gx * L::f(0.19) + L::f(wrap(u.spin * 0.31)), gy * L::f(0.19) + L::f(2.0 + wrap(u.spin * 0.07)));
                    let b = skin_at::<L>(gx * L::f(0.13) + L::f(wrap(0.4 - u.spin * 0.23)), gy * L::f(0.13) + L::f(2.3));
                    let g = L::silk(skin, a.0, a.1, b.0, b.1, L::i(9216 | 7168 << 16));
                    lit = limb * (L::f(0.66) + g * L::f(0.62));
                }
                let halo = halo * (one - disc);
                let keep = one - disc * L::f(u.front * u.fade);
                let body = disc * lit * L::f(1.85 * u.heat.0);
                let white = L::f(0.32) * lit;
                for i in 0..3 {
                    let c = L::f(u.rgb[i]);
                    let e = body * (c + (L::f(hot[i]) - c) * white) + halo * c;
                    blend::<L>(&mut d.rgb[i], keep, e * vis);
                }
                L::store(one - (one - a) * (one - disc * L::f(u.fade)), &mut d.a);
                // 身前的恒星也挡住身后盘面的柔光，不然边缘会被冲淡
                blend::<L>(&mut d.veil, keep, disc * L::f(0.45 * u.front * u.fade));
            }
        }
    }
}
/// 第 `lod` 层丝绸在 (`x` 圈, `y` 0–1) 处的双线性取值；`x` 须为正，`last` 是这层最后一行的行号
#[inline(always)]
fn silk_smooth<L: Lanes>(tex: &[u8], x: L::F, y: L::F, lod: usize, last: f32) -> L::F {
    let y = L::min(L::max(y * L::f(last), L::f(0.0)), L::f(last - 0.01));
    let row = L::int(y);
    let w = L::int((y - L::float(row)) * L::f(16384.0));
    let p = L::and(L::int(x * L::f(TURN as f32)), L::i(TURN - 1));
    let at = L::add(L::mul_small(L::add(row, L::i((2 * SILK_H - ((2 * SILK_H) >> lod)) as i32)), SILK_STRIDE as i32), L::shr::<6>(p));
    let f = L::and(p, L::i(63));
    L::silk(tex, at, f, L::add(at, L::i(SILK_STRIDE as i32)), f, L::or(L::sub(L::i(16384), w), L::shl::<16>(w)))
}
/// 同上，但行取最近的一行：给变化很缓的底层用，少取一次
#[inline(always)]
fn silk_coarse<L: Lanes>(tex: &[u8], x: L::F, y: L::F, lod: usize, last: f32) -> L::F {
    let row = L::int(L::min(L::max(y * L::f(last) + L::f(0.5), L::f(0.0)), L::f(last)));
    let p = L::and(L::int(x * L::f(TURN as f32)), L::i(TURN - 1));
    let at = L::add(L::mul_small(L::add(row, L::i((2 * SILK_H - ((2 * SILK_H) >> lod)) as i32)), SILK_STRIDE as i32), L::shr::<6>(p));
    L::pair(tex, at, L::shl::<2>(L::and(p, L::i(63))))
}
#[inline(always)]
fn skin_at<L: Lanes>(x: L::F, y: L::F) -> (L::I, L::I) {
    let (x, y) = (L::int(x * L::f(256.0 * 64.0)), L::and(L::int(y * L::f(256.0)), L::i(255)));
    (L::add(L::mul_small(y, SKIN as i32 + 4), L::and(L::shr::<6>(x), L::i(255))), L::and(x, L::i(63)))
}
/// 只留小数部分再加 1：不管往哪边流都是正数
fn wrap(v: f32) -> f32 { v - v.floor() + 1.0 }
#[inline(always)]
fn mix<L: Lanes>(p: f32, q: f32, t: L::F) -> L::F { L::f(p) + L::f(q - p) * t }
/// `mix` 的两个系数先备好，用很多次时不必每次重算
struct Line<L: Lanes>(L::F, L::F);
impl<L: Lanes> Line<L> {
    #[inline(always)]
    fn new(p: f32, q: f32) -> Self { Line(L::f(p), L::f(q - p)) }
    #[inline(always)]
    fn at(&self, t: L::F) -> L::F { self.0 + self.1 * t }
}

#[inline(always)]
fn arc<L: Lanes>(s: &mut [Cell], v: &View, a: &Arc) {
    let Some((ys, x0, x1)) = v.cut(&a.area) else { return };
    let (one, zero) = (L::f(1.0), L::f(0.0));
    for y in ys {
        let py = L::f(y as f32 + 0.5 - v.cy);
        for (c, d) in v.cells(s, y, x0, x1) {
            let px = across::<L>(c, v.cx);
            let b = L::sqrt(px * px + py * py);
            let dr = (b - L::f(a.b)) * L::f(a.sr);
            // 沿圆周的距离：用正切半角，绕过大半圈也对
            let along = px * L::f(a.ex) + py * L::f(a.ey);
            let side = px * L::f(a.ey) - py * L::f(a.ex);
            let dt = side * L::f(2.0 * a.st * a.b) / L::max(b + along, L::f(1e-3));
            let g = L::max(one - dr * dr - dt * dt, zero);
            if !L::any(L::lt(zero, g)) { continue; }
            let e = g * g * (one - L::load(&d.a));
            for (p, c) in d.rgb.iter_mut().zip(a.rgb) { blend::<L>(p, one, e * L::f(c)); }
        }
    }
}

/// 四边形在 y0..y1 这一条里的左右范围；够不到时返回空范围
fn span(q: &[(f32, f32); 4], y0: f32, y1: f32) -> (f32, f32) {
    let (mut lo, mut hi) = (f32::MAX, -1.0f32);
    for i in 0..4 {
        let (a, b) = (q[i], q[(i + 1) % 4]);
        let (a, b) = if a.1 <= b.1 { (a, b) } else { (b, a) };
        if b.1 < y0 || a.1 > y1 { continue; }
        let k = (b.0 - a.0) / (b.1 - a.1).max(1e-4);
        let (p, r) = (a.0 + (y0 - a.1).max(0.0) * k, b.0 - (b.1 - y1).max(0.0) * k);
        (lo, hi) = (lo.min(p.min(r)), hi.max(p.max(r)));
    }
    (lo, hi)
}
/// 气流的一小段。相邻两段共用同一条截面线，像素只属于其中一段，所以没有接缝也不会重叠
/// `TURN`：这一段转过 60° 以上，两头的切线会互相抵消
#[inline(always)]
fn stream<L: Lanes, const TURN: bool>(s: &mut [Cell], v: &View, g: &Seg, tex: &[u8], beads: &[f32]) {
    let Some((ys, x0, x1)) = v.cut(&g.area) else { return };
    let (one, zero) = (L::f(1.0), L::f(0.0));
    let (a, b) = (&g.a, &g.b);
    let (bow0, bow1, pad) = bow(a, b);
    let (ga, gb) = (SILK_CUT * a.wide + pad, SILK_CUT * b.wide + pad);
    let quad = [(a.x - a.ty * ga, a.y + a.tx * ga), (a.x + a.ty * ga, a.y - a.tx * ga), (b.x + b.ty * gb, b.y - b.tx * gb), (b.x - b.ty * gb, b.y + b.tx * gb)];
    let bend = ((SILK_H >> g.lod) as f32 - 1.0, (SILK_H >> (g.lod - 1)) as f32 - 1.0);
    // 沿这一段线性变化的量：起点和差只算一次
    let m0 = Line::<L>::new(a.x, b.x);
    let m1 = Line::<L>::new(a.y, b.y);
    let m2 = Line::<L>::new(a.tx, b.tx);
    let m3 = Line::<L>::new(a.ty, b.ty);
    let m4 = Line::<L>::new(1.0 / a.wide, 1.0 / b.wide);
    let m5 = Line::<L>::new(a.twist, b.twist);
    let m6 = Line::<L>::new(a.l, b.l);
    let m7 = Line::<L>::new(a.grain, b.grain);
    let m8 = Line::<L>::new(a.beat, b.beat);
    let m9 = Line::<L>::new(a.dens, b.dens);
    let m10 = Line::<L>::new(a.over, b.over);
    let m11 = Line::<L>::new(a.hard, b.hard);
    let (ax, ay, atx, aty) = (L::f(a.x), L::f(a.y), L::f(a.tx), L::f(a.ty));
    let (bx, by, btx, bty) = (L::f(b.x), L::f(b.y), L::f(b.tx), L::f(b.ty));
    let hue = [0, 1, 2].map(|i| (L::f(g.rgb[i]), L::f([1.0, 0.93, 0.84][i]) - L::f(g.rgb[i])));
    let gain = L::f(1.12 * v.level);
    for y in ys {
        let yy = y as f32 + 0.5;
        let py = L::f(yy);
        // 掉头的那一段，四边形盖不住外侧，按整个包围盒画
        let (lo, hi) = if TURN { (0.0, f32::MAX) } else { span(&quad, yy - 0.5, yy + 0.5) };
        let (c0, c1) = (x0.max(lo as usize / 8), x1.min((hi as usize / 8).saturating_add(1)));
        for (c, d) in v.cells(s, y, c0, c1) {
            let px = across::<L>(c, 0.0);
            let d0 = (px - ax) * atx + (py - ay) * aty;
            let d1 = (px - bx) * btx + (py - by) * bty;
            // 在两条截面线之间：d0 ≥ 0 且 d1 < 0
            let inside = L::pick(L::lt(d0, zero), zero, L::pick(L::lt(d1, zero), one, zero));
            if !L::any(L::lt(zero, inside)) { continue; }
            let t = L::min(L::max(d0 / L::max(d0 - d1, L::f(1e-4)), zero), one);
            let (ox, oy) = (px - m0.at(t), py - m1.at(t));
            // 中线按两头的切线弯成三次曲线，段数少也看不出折角
            let u = one - t;
            let bow = t * u * (L::f(bow0) * u - L::f(bow1) * t);
            let (tx, ty, thin) = (m2.at(t), m3.at(t), m4.at(t));
            let ac = (oy * tx - ox * ty - bow) * thin;
            let mut e = one - ac * ac * L::f(1.0 / (SILK_CUT * SILK_CUT));
            if TURN {
                // 切线抵消的地方改看到中线的距离，见 `wire`
                let lost = L::max(L::f(0.75) - tx * tx - ty * ty, zero) * L::f(1.0 / 0.75);
                e = e - (ox * ox + oy * oy) * thin * thin * lost * L::f(1.0 / (SILK_CUT * SILK_CUT));
            }
            let body = L::pick(L::lt(zero, e), inside, zero) * L::max(e, zero);
            if !L::any(L::lt(zero, body)) { continue; }
            let inside = if TURN { L::pick(L::lt(zero, e), inside, zero) } else { inside };
            let e2 = body * body;
            let body = e2 * e2; // 约等于 exp(−1.3·ac²)
            let tw = ac + m5.at(t) * L::max(one - ac * ac * L::f(0.144), zero);
            let l = m6.at(t);
            let m = silk_smooth::<L>(tex, l * L::f(0.30) + L::f(g.flow.0), tw * L::f(0.060) + L::f(0.50), g.lod, bend.0);
            let n = silk_coarse::<L>(tex, l * L::f(0.13) + L::f(g.flow.1), tw * L::f(0.028) + L::f(0.25), g.lod - 1, bend.1);
            let silk = L::max((m * L::f(0.6) + n * L::f(0.4) - L::f(0.36)) * L::f(2.7), zero);
            let silk = L::f(0.45) + (silk - L::f(0.45)) * m7.at(t);
            // 顺流而下的亮纹：头亮尾淡，中间走得快、两边拖后，每道亮度略有不同
            let beat = m8.at(t) - ac * ac * L::f(0.16);
            let nth = L::int(beat);
            let f = beat - L::float(nth);
            let tail = one - f;
            let bead = tail * tail * L::min(f * L::f(3.4), one) * (L::f(0.6) + L::f(0.8) * L::gather(beads, L::and(nth, L::i(63))));
            let pulse = one + (bead * L::f(2.3) - L::f(0.45)) * L::f(g.beads);
            // 两条边各有一道细亮线，交错时看得出是两条带子
            let side = (L::max(ac, zero - ac) - L::f(0.98)) * L::f(2.6);
            let hem = L::max(one - side * side, zero);
            let dens = m9.at(t);
            let lum = dens * (body * (L::f(0.16) + L::f(2.4) * silk * silk) * pulse + hem * hem * inside * L::f(0.20));
            let white = L::min(silk * body * L::f(0.40) + bead * body * L::f(0.35 * g.beads), L::f(0.7));
            let al = L::load(&d.a);
            let vis = one - al * (one - m10.at(t));
            // 比发光的部分宽一圈，把身后的亮光压暗：从盘和别的带子前面掠过时轮廓清楚
            let solid = L::min(dens * L::f(3.0), one) * vis * m11.at(t);
            let keep = one - e2 * solid * L::f(0.66);
            let e = lum * vis * gain;
            for i in 0..3 {
                let (c, hot) = hue[i];
                blend::<L>(&mut d.rgb[i], keep, (c + hot * white) * e);
            }
            L::store(one - (one - al) * (one - body * solid * L::f(0.5)), &mut d.a);
            blend::<L>(&mut d.veil, keep, body * solid * L::f(0.35));
        }
    }
}

/// 细线：行星身后的轨迹、它流向恒星的气流
#[inline(always)]
fn wire<L: Lanes>(s: &mut [Cell], v: &View, g: &Wire) {
    let Some((ys, x0, x1)) = v.cut(&g.area) else { return };
    let (one, zero) = (L::f(1.0), L::f(0.0));
    let (a, b) = (&g.a, &g.b);
    for y in ys {
        let py = L::f(y as f32 + 0.5);
        for (c, d) in v.cells(s, y, x0, x1) {
            let px = across::<L>(c, 0.0);
            let d0 = (px - L::f(a.x)) * L::f(a.tx) + (py - L::f(a.y)) * L::f(a.ty);
            let d1 = (px - L::f(b.x)) * L::f(b.tx) + (py - L::f(b.y)) * L::f(b.ty);
            let inside = L::pick(L::lt(d0, zero), zero, L::pick(L::lt(d1, zero), one, zero));
            let t = L::min(L::max(d0 / L::max(d0 - d1, L::f(1e-4)), zero), one);
            let (ox, oy) = (px - mix::<L>(a.x, b.x, t), py - mix::<L>(a.y, b.y, t));
            let (tx, ty) = (mix::<L>(a.tx, b.tx, t), mix::<L>(a.ty, b.ty, t));
            // 线在这里掉头时两头的切线相反、抵消得很短，方向不可信，改用到中线的距离；不然会涂满一个方块
            let (l2, off, w) = (tx * tx + ty * ty, oy * tx - ox * ty, mix::<L>(a.wide, b.wide, t));
            let far = L::max(off * off / L::max(l2, L::f(1e-3)), (ox * ox + oy * oy) * (one - l2));
            let e = L::max(one - far / (w * w), zero) * inside;
            if !L::any(L::lt(zero, e)) { continue; }
            let e = e * e * mix::<L>(a.dens, b.dens, t) * L::f(v.level);
            let e = if g.under { e * (one - L::load(&d.a)) } else { e };
            for (p, c) in d.rgb.iter_mut().zip(g.rgb) { blend::<L>(p, one, e * L::f(c)); }
        }
    }
}

/// 行星：一颗小球，朝恒星的半边亮、背面暗。转到黑洞后方时顺着圆周弯成小弧
#[inline(always)]
fn orb<L: Lanes>(s: &mut [Cell], v: &View, o: &Orb) {
    let Some((ys, x0, x1)) = v.cut(&o.area) else { return };
    let (one, zero) = (L::f(1.0), L::f(0.0));
    let (ex, ey) = o.e;
    let bent = o.rt > o.rr * 1.6 && o.rt * 3.0 > o.b * 0.12;
    let edge = o.rr.min(o.rt);
    for y in ys {
        let py = y as f32 + 0.5;
        for (c, d) in v.cells(s, y, x0, x1) {
            // 沿 e 和垂直 e 的坐标，以半径为 1
            let (p, q) = if bent {
                let (x, y) = (across::<L>(c, v.cx), L::f(py - v.cy));
                let b = L::sqrt(x * x + y * y);
                let turn = (x * L::f(ey) - y * L::f(ex)) * L::f(2.0 * o.b) / L::max(b + x * L::f(ex) + y * L::f(ey), L::f(1e-3));
                (b - L::f(o.b), turn)
            } else {
                let (x, y) = (across::<L>(c, o.px.0), L::f(py - o.px.1));
                (x * L::f(ex) + y * L::f(ey), x * L::f(ey) - y * L::f(ex))
            };
            let (p, q) = (p * L::f(1.0 / o.rr), q * L::f(1.0 / o.rt));
            let r2 = p * p + q * q;
            if !L::any(L::lt(r2, L::f(9.0))) { continue; }
            let disc = L::min(L::max((one - L::sqrt(r2)) * L::f(edge) + L::f(0.5), zero), one) * L::f(o.fade);
            let up = L::sqrt(L::max(one - r2, zero));
            let day = L::max(p * L::f(o.light[0]) + q * L::f(o.light[1]) + up * L::f(o.light[2]) + L::f(0.12), zero);
            let glint = day * day;
            let glint = glint * glint * L::f(0.22);
            let halo = L::max(one - r2 * L::f(1.0 / 9.0), zero);
            let halo = halo * halo * (one - disc) * L::f((0.10 + 1.1 * o.glow) * o.fade);
            let lum = L::f(0.13) + day * L::f(1.25 + 1.6 * o.glow);
            let a = L::load(&d.a);
            let (vis, keep) = if o.depth >= 0.0 { (one - a, one) } else { (one, one - disc) };
            for i in 0..3 {
                let c = L::f(o.rgb[i]);
                blend::<L>(&mut d.rgb[i], keep, ((c * lum + glint) * disc + c * halo) * vis * L::f(v.level));
            }
            L::store(one - (one - a) * (one - disc), &mut d.a);
            // 挡住恒星的柔光，暗面才暗得下去
            blend::<L>(&mut d.veil, keep, disc * vis * L::f(0.75));
        }
    }
}

/// 把这条 8 行缩成两行柔光的输入，只留亮的部分
#[inline(always)]
fn gather_glow<L: Lanes>(s: &[Cell], bloom: &mut Bloom, v: &View) {
    for half in 0..v.rows.div_ceil(4) {
        let (r0, rest) = s[half * 4 * v.cols..][..4 * v.cols].split_at(v.cols);
        let (r1, rest) = rest.split_at(v.cols);
        let (r2, r3) = rest.split_at(v.cols);
        for p in 0..3 {
            let out = &mut bloom.src[(p * bloom.h + v.top / 4 + half + 1) * bloom.w + 1..][..v.cols * 2];
            for (o, ((a, b), (c, d))) in out.as_chunks_mut::<2>().0.iter_mut().zip(r0.iter().zip(r1).zip(r2.iter().zip(r3))) {
                let mut sum = [0.0; 8];
                let cap = L::f(2.5);
                L::store((L::min(L::load(&a.rgb[p]), cap) + L::min(L::load(&b.rgb[p]), cap) + L::min(L::load(&c.rgb[p]), cap) + L::min(L::load(&d.rgb[p]), cap)) * L::f(1.0 / 16.0), &mut sum);
                for i in 0..2 { let m = sum[4 * i] + sum[4 * i + 1] + sum[4 * i + 2] + sum[4 * i + 3]; o[i] = m * m / (m + 0.30); }
            }
        }
    }
}

/// 加柔光、色调映射、抖动、边缘淡出，写成预乘像素。返回这一行有内容的列范围
#[inline(always)]
fn finish<L: Lanes>(cells: &mut [Cell], wide: &[Vec<Wide>; 2], f: f32, tone: &[f32], dither: &[[f32; 8]; 8], fade: &[[f32; 8]], fy: f32, out: &mut [u32]) -> Option<(usize, usize)> {
    let (mut first, mut last) = (usize::MAX, 0);
    let len = out.len();
    let (one, f, fy) = (L::f(1.0), L::f(f), L::f(fy));
    // 每格都要走一遍，下标比一长串迭代器省一半多的指令；长度先切齐，编译器就不用再查越界
    let n = cells.len();
    let (ups, downs, fade) = (&wide[0][..n], &wide[1][..n], &fade[..n]);
    let mut spare = [0u32; 8];
    let whole = len / 8;
    let mut tail = false;
    for i in 0..n {
        let (c, up, down, fx, d) = (&mut cells[i], &ups[i], &downs[i], &fade[i], &dither[i & 7]);
        let out: &mut [u32; 8] = if i < whole { (&mut out[i * 8..i * 8 + 8]).try_into().unwrap() } else { tail = true; &mut spare };
        let m = fy * L::load(fx);
        let [mut r, mut g, mut b] = [L::load(&c.rgb[0]), L::load(&c.rgb[1]), L::load(&c.rgb[2])];
        let mut a = L::load(&c.a);
        if L::zero(L::or(L::or(L::bits(r), L::bits(g)), L::or(L::bits(b), L::bits(a)))) {
            if !L::any(L::lt(L::f(0.02), L::max(L::load(&up.0[6]), L::load(&down.0[6])))) { *out = [0; 8]; continue; } // 全黑的地方很多，早点走
            // 只有柔光的地方，直接用映射好的
            r = between::<L>(&up.0[3], &down.0[3], f) * m;
            g = between::<L>(&up.0[4], &down.0[4], f) * m;
            b = between::<L>(&up.0[5], &down.0[5], f) * m;
        } else {
            let dim = one - L::load(&c.veil) * L::f(0.98);
            r = toned::<L>(tone, r + between::<L>(&up.0[0], &down.0[0], f) * dim) * m;
            g = toned::<L>(tone, g + between::<L>(&up.0[1], &down.0[1], f) * dim) * m;
            b = toned::<L>(tone, b + between::<L>(&up.0[2], &down.0[2], f) * dim) * m;
            a = L::min(a, one) * L::f(255.0) * m;
            *c = Cell::default(); // 趁还在缓存里顺手擦掉，下一条从空白开始
        }
        // 光有多亮就有多不透明；再加抖动取整，四个通道用同一个抖动值，颜色不会超过不透明度
        let a = L::max(a, L::max(r, L::max(g, b)));
        let d = L::load(d);
        let (a, r, g, b) = (L::imin(L::int(a + d), L::i(255)), L::int(r + d), L::int(g + d), L::int(b + d));
        let px = L::or(L::or(L::shl::<24>(a), L::shl::<16>(r)), L::or(L::shl::<8>(g), b));
        L::store_u32(px, out);
        if !L::zero(px) { first = first.min(i * 8); last = (i * 8 + 8).min(len); }
    }
    if tail { let rest = &mut out[whole * 8..]; rest.copy_from_slice(&spare[..rest.len()]); } // 最后不满 8 个像素的一格
    (last > 0).then_some((first, last))
}
#[inline(always)]
fn between<L: Lanes>(a: &[f32; 8], b: &[f32; 8], f: L::F) -> L::F { let a = L::load(a); a + (L::load(b) - a) * f }
#[inline(always)]
fn toned<L: Lanes>(tone: &[f32], v: L::F) -> L::F {
    let i = L::sub(L::shr::<16>(L::bits(v + L::f(TONE_EPS))), L::i(TONE_BASE));
    L::gather(tone, L::imin(i, L::i(TONE_N as i32 - 1)))
}

// ───────────────────────────── 八路向量 ─────────────────────────────
/// 一次 8 个像素。AVX2 的内联只有在整条调用链都内联时才生效，所以逐像素的函数一律 `inline(always)`，里面不用闭包。
/// 两份实现逐位等价（不用 FMA 和近似倒数），所以画出来的图也完全一样。
/// 所有查表都把下标夹在表内，越界不会读到别处。
trait Lanes {
    type F: Copy + Add<Output = Self::F> + Sub<Output = Self::F> + Mul<Output = Self::F> + Div<Output = Self::F>;
    type I: Copy;
    type M: Copy;
    fn f(v: f32) -> Self::F;
    fn i(v: i32) -> Self::I;
    fn load(s: &[f32]) -> Self::F;
    fn store(v: Self::F, d: &mut [f32]);
    fn store_i(v: Self::I, d: &mut [i32; 8]);
    fn store_u32(v: Self::I, d: &mut [u32]);
    fn load_u16(s: &[u16; 8]) -> Self::I;
    fn load_i16(s: &[i16; 8]) -> Self::I;
    fn min(a: Self::F, b: Self::F) -> Self::F;
    fn max(a: Self::F, b: Self::F) -> Self::F;
    fn sqrt(a: Self::F) -> Self::F;
    fn lt(a: Self::F, b: Self::F) -> Self::M;
    fn pick(m: Self::M, a: Self::F, b: Self::F) -> Self::F;
    fn any(m: Self::M) -> bool;
    /// 向零取整、转浮点、位模式
    fn int(a: Self::F) -> Self::I;
    fn float(a: Self::I) -> Self::F;
    fn bits(a: Self::F) -> Self::I;
    fn add(a: Self::I, b: Self::I) -> Self::I;
    fn sub(a: Self::I, b: Self::I) -> Self::I;
    fn and(a: Self::I, b: Self::I) -> Self::I;
    fn or(a: Self::I, b: Self::I) -> Self::I;
    fn imin(a: Self::I, b: Self::I) -> Self::I;
    fn imax(a: Self::I, b: Self::I) -> Self::I;
    /// 每一路各移各的位数，n 在 0..32
    fn shrv(a: Self::I, n: Self::I) -> Self::I;
    fn shr<const N: i32>(a: Self::I) -> Self::I;
    fn shl<const N: i32>(a: Self::I) -> Self::I;
    /// a·b，两个都在 0..32768
    fn mul_small(a: Self::I, b: i32) -> Self::I;
    fn zero(a: Self::I) -> bool;
    fn gather(t: &[f32], i: Self::I) -> Self::F;
    /// 两处纹理各取相邻两个字节插值（f 是 0..64），再按 w 的低、高 16 位（1/16384）加权相加
    fn silk(t: &[u8], i0: Self::I, f0: Self::I, i1: Self::I, f1: Self::I, w: Self::I) -> Self::F;
    /// 相邻两个字节插值，f 是 0..256
    fn pair(t: &[u8], i: Self::I, f: Self::I) -> Self::F;
    /// 取 8 行记录并转置：返回第 0..8 列
    fn records(t: &[[f32; 8]], i: Self::I) -> [Self::F; 8];
    /// 4 个相邻的四分之一分辨率格子 → 中间两格对应的 8 个像素，线性插值
    fn widen(s: &[f32]) -> Self::F;
}
const SILK_SCALE: f32 = 1.0 / (255.0 * 64.0 * 16384.0);
const PAIR_SCALE: f32 = 1.0 / (255.0 * 256.0);
const WIDEN: [f32; 8] = [0.625, 0.875, 0.125, 0.375, 0.625, 0.875, 0.125, 0.375];

/// 可移植版
struct Soft;
#[derive(Clone, Copy)]
#[repr(align(32))]
struct F8([f32; 8]);
macro_rules! soft_op { ($t:ident, $f:ident, $o:tt) => { impl $t for F8 { type Output = F8; #[inline(always)] fn $f(self, b: F8) -> F8 { F8(std::array::from_fn(|i| self.0[i] $o b.0[i])) } } } }
soft_op!(Add, add, +);
soft_op!(Sub, sub, -);
soft_op!(Mul, mul, *);
soft_op!(Div, div, /);
#[inline(always)]
fn zip<A: Copy, B>(a: [A; 8], b: [A; 8], f: impl Fn(A, A) -> B) -> [B; 8] { std::array::from_fn(|i| f(a[i], b[i])) }
impl Lanes for Soft {
    type F = F8;
    type I = [i32; 8];
    type M = [bool; 8];
    #[inline(always)] fn f(v: f32) -> F8 { F8([v; 8]) }
    #[inline(always)] fn i(v: i32) -> [i32; 8] { [v; 8] }
    #[inline(always)] fn load(s: &[f32]) -> F8 { let mut o = [0.0; 8]; o.copy_from_slice(&s[..8]); F8(o) }
    #[inline(always)] fn store(v: F8, d: &mut [f32]) { d[..8].copy_from_slice(&v.0); }
    #[inline(always)] fn store_i(v: [i32; 8], d: &mut [i32; 8]) { *d = v; }
    #[inline(always)] fn store_u32(v: [i32; 8], d: &mut [u32]) { d[..8].copy_from_slice(&v.map(|v| v as u32)); }
    #[inline(always)] fn load_u16(s: &[u16; 8]) -> [i32; 8] { s.map(|v| v as i32) }
    #[inline(always)] fn load_i16(s: &[i16; 8]) -> [i32; 8] { s.map(|v| v as i32) }
    #[inline(always)] fn imax(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, |a, b| if a > b { a } else { b }) }
    #[inline(always)] fn shrv(a: [i32; 8], n: [i32; 8]) -> [i32; 8] { zip(a, n, |a, n| (a as u32 >> (n & 31)) as i32) }
    #[inline(always)] fn min(a: F8, b: F8) -> F8 { F8(zip(a.0, b.0, |a, b| if a < b { a } else { b })) }
    #[inline(always)] fn max(a: F8, b: F8) -> F8 { F8(zip(a.0, b.0, |a, b| if a > b { a } else { b })) }
    #[inline(always)] fn sqrt(a: F8) -> F8 { F8(a.0.map(f32::sqrt)) }
    #[inline(always)] fn lt(a: F8, b: F8) -> [bool; 8] { zip(a.0, b.0, |a, b| a < b) }
    #[inline(always)] fn pick(m: [bool; 8], a: F8, b: F8) -> F8 { F8(std::array::from_fn(|i| if m[i] { a.0[i] } else { b.0[i] })) }
    #[inline(always)] fn any(m: [bool; 8]) -> bool { m.iter().fold(false, |a, &b| a | b) }
    #[inline(always)] fn int(a: F8) -> [i32; 8] { a.0.map(|v| v as i32) }
    #[inline(always)] fn float(a: [i32; 8]) -> F8 { F8(a.map(|v| v as f32)) }
    #[inline(always)] fn bits(a: F8) -> [i32; 8] { a.0.map(|v| v.to_bits() as i32) }
    #[inline(always)] fn add(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, i32::wrapping_add) }
    #[inline(always)] fn sub(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, i32::wrapping_sub) }
    #[inline(always)] fn and(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, |a, b| a & b) }
    #[inline(always)] fn or(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, |a, b| a | b) }
    #[inline(always)] fn imin(a: [i32; 8], b: [i32; 8]) -> [i32; 8] { zip(a, b, |a, b| if a < b { a } else { b }) }
    #[inline(always)] fn shr<const N: i32>(a: [i32; 8]) -> [i32; 8] { a.map(|v| (v as u32 >> N) as i32) }
    #[inline(always)] fn shl<const N: i32>(a: [i32; 8]) -> [i32; 8] { a.map(|v| v << N) }
    #[inline(always)] fn mul_small(a: [i32; 8], b: i32) -> [i32; 8] { a.map(|v| v.wrapping_mul(b)) }
    #[inline(always)] fn zero(a: [i32; 8]) -> bool { a.iter().fold(0, |a, &b| a | b) == 0 }
    #[inline(always)] fn gather(t: &[f32], i: [i32; 8]) -> F8 { F8(i.map(|i| t[(i as u32 as usize).min(t.len() - 1)])) }
    #[inline(always)]
    fn silk(t: &[u8], i0: [i32; 8], f0: [i32; 8], i1: [i32; 8], f1: [i32; 8], w: [i32; 8]) -> F8 {
        F8(std::array::from_fn(|n| {
            let at = |i: i32, f: i32| { let i = (i as u32 as usize).min(t.len() - 4); t[i] as i32 * (64 - f) + t[i + 1] as i32 * f };
            (at(i0[n], f0[n]) * (w[n] & 0xffff) + at(i1[n], f1[n]) * (w[n] >> 16)) as f32 * SILK_SCALE
        }))
    }
    #[inline(always)]
    fn pair(t: &[u8], i: [i32; 8], f: [i32; 8]) -> F8 {
        F8(std::array::from_fn(|n| { let i = (i[n] as u32 as usize).min(t.len() - 4); (t[i] as i32 * (256 - f[n]) + t[i + 1] as i32 * f[n]) as f32 * PAIR_SCALE }))
    }
    #[inline(always)] fn records(t: &[[f32; 8]], i: [i32; 8]) -> [F8; 8] { let r = i.map(|i| &t[i as usize]); std::array::from_fn(|c| F8(r.map(|r| r[c]))) }
    #[inline(always)]
    fn widen(s: &[f32]) -> F8 {
        let s = &s[..4];
        F8(std::array::from_fn(|i| { let c = (i + 2) / 4; s[c] + (s[c + 1] - s[c]) * WIDEN[i] }))
    }
}

/// AVX2 版。只在 `is_x86_feature_detected!("avx2")` 为真时、从带 `#[target_feature(enable = "avx2")]` 的函数里用
#[cfg(target_arch = "x86_64")]
use avx::Avx;
#[cfg(target_arch = "x86_64")]
mod avx {
    use super::*;
    use std::arch::x86_64::*;
    pub struct Avx;
    #[derive(Clone, Copy)]
    pub struct V(__m256);
    // SAFETY（本模块所有 unsafe 块共用）：
    // 1. 指令集：`Avx` 只经 `draw_avx`、`trace_avx` 使用，两者只在运行时检测到 AVX2 后调用。
    // 2. 内存：连续读写前都先切出足够长的切片（长度不够会 panic）；gather 的下标先按无符号数夹到表内，
    //    字节表按 4 字节读，所以夹到 len − 4。
    macro_rules! op { ($t:ident, $f:ident, $i:ident) => { impl $t for V { type Output = V; #[inline(always)] fn $f(self, b: V) -> V { unsafe { V($i(self.0, b.0)) } } } } }
    op!(Add, add, _mm256_add_ps);
    op!(Sub, sub, _mm256_sub_ps);
    op!(Mul, mul, _mm256_mul_ps);
    op!(Div, div, _mm256_div_ps);
    impl Lanes for Avx {
        type F = V;
        type I = __m256i;
        type M = __m256;
        #[inline(always)] fn f(v: f32) -> V { unsafe { V(_mm256_set1_ps(v)) } }
        #[inline(always)] fn i(v: i32) -> __m256i { unsafe { _mm256_set1_epi32(v) } }
        #[inline(always)] fn load(s: &[f32]) -> V { let s = &s[..8]; unsafe { V(_mm256_loadu_ps(s.as_ptr())) } }
        #[inline(always)] fn store(v: V, d: &mut [f32]) { let d = &mut d[..8]; unsafe { _mm256_storeu_ps(d.as_mut_ptr(), v.0) } }
        #[inline(always)] fn store_i(v: __m256i, d: &mut [i32; 8]) { unsafe { _mm256_storeu_si256(d.as_mut_ptr().cast(), v) } }
        #[inline(always)] fn store_u32(v: __m256i, d: &mut [u32]) { let d = &mut d[..8]; unsafe { _mm256_storeu_si256(d.as_mut_ptr().cast(), v) } }
        #[inline(always)] fn load_u16(s: &[u16; 8]) -> __m256i { unsafe { _mm256_cvtepu16_epi32(_mm_loadu_si128(s.as_ptr().cast())) } }
        #[inline(always)] fn load_i16(s: &[i16; 8]) -> __m256i { unsafe { _mm256_cvtepi16_epi32(_mm_loadu_si128(s.as_ptr().cast())) } }
        #[inline(always)] fn imax(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_max_epi32(a, b) } }
        #[inline(always)] fn shrv(a: __m256i, n: __m256i) -> __m256i { unsafe { _mm256_srlv_epi32(a, n) } }
        #[inline(always)] fn min(a: V, b: V) -> V { unsafe { V(_mm256_min_ps(a.0, b.0)) } }
        #[inline(always)] fn max(a: V, b: V) -> V { unsafe { V(_mm256_max_ps(a.0, b.0)) } }
        #[inline(always)] fn sqrt(a: V) -> V { unsafe { V(_mm256_sqrt_ps(a.0)) } }
        #[inline(always)] fn lt(a: V, b: V) -> __m256 { unsafe { _mm256_cmp_ps::<_CMP_LT_OQ>(a.0, b.0) } }
        #[inline(always)] fn pick(m: __m256, a: V, b: V) -> V { unsafe { V(_mm256_blendv_ps(b.0, a.0, m)) } }
        #[inline(always)] fn any(m: __m256) -> bool { unsafe { _mm256_movemask_ps(m) != 0 } }
        #[inline(always)] fn int(a: V) -> __m256i { unsafe { _mm256_cvttps_epi32(a.0) } }
        #[inline(always)] fn float(a: __m256i) -> V { unsafe { V(_mm256_cvtepi32_ps(a)) } }
        #[inline(always)] fn bits(a: V) -> __m256i { unsafe { _mm256_castps_si256(a.0) } }
        #[inline(always)] fn add(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_add_epi32(a, b) } }
        #[inline(always)] fn sub(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_sub_epi32(a, b) } }
        #[inline(always)] fn and(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_and_si256(a, b) } }
        #[inline(always)] fn or(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_or_si256(a, b) } }
        #[inline(always)] fn imin(a: __m256i, b: __m256i) -> __m256i { unsafe { _mm256_min_epi32(a, b) } }
        #[inline(always)] fn shr<const N: i32>(a: __m256i) -> __m256i { unsafe { _mm256_srli_epi32::<N>(a) } }
        #[inline(always)] fn shl<const N: i32>(a: __m256i) -> __m256i { unsafe { _mm256_slli_epi32::<N>(a) } }
        #[inline(always)] fn mul_small(a: __m256i, b: i32) -> __m256i { unsafe { _mm256_madd_epi16(a, _mm256_set1_epi32(b)) } }
        #[inline(always)] fn zero(a: __m256i) -> bool { unsafe { _mm256_testz_si256(a, a) != 0 } }
        #[inline(always)]
        fn gather(t: &[f32], i: __m256i) -> V {
            assert!(!t.is_empty());
            unsafe { V(_mm256_i32gather_ps::<4>(t.as_ptr(), _mm256_min_epu32(i, _mm256_set1_epi32(t.len() as i32 - 1)))) }
        }
        #[inline(always)]
        fn silk(t: &[u8], i0: __m256i, f0: __m256i, i1: __m256i, f1: __m256i, w: __m256i) -> V {
            assert!(t.len() >= 4);
            unsafe {
                let end = _mm256_set1_epi32(t.len() as i32 - 4);
                // 每路低 16 位：左边字节 ×(64−f) + 右边字节 ×f
                macro_rules! two { ($i:expr, $f:expr) => {{
                    let v = _mm256_and_si256(_mm256_i32gather_epi32::<1>(t.as_ptr().cast(), _mm256_min_epu32($i, end)), _mm256_set1_epi32(0xffff));
                    _mm256_maddubs_epi16(v, _mm256_add_epi32(_mm256_set1_epi32(64), _mm256_sub_epi32(_mm256_slli_epi32::<8>($f), $f)))
                }} }
                let v = _mm256_or_si256(two!(i0, f0), _mm256_slli_epi32::<16>(two!(i1, f1)));
                V(_mm256_mul_ps(_mm256_cvtepi32_ps(_mm256_madd_epi16(v, w)), _mm256_set1_ps(SILK_SCALE)))
            }
        }
        #[inline(always)]
        fn pair(t: &[u8], i: __m256i, f: __m256i) -> V {
            assert!(t.len() >= 4);
            unsafe {
                let v = _mm256_i32gather_epi32::<1>(t.as_ptr().cast(), _mm256_min_epu32(i, _mm256_set1_epi32(t.len() as i32 - 4)));
                let v = _mm256_or_si256(_mm256_and_si256(v, _mm256_set1_epi32(0xff)), _mm256_slli_epi32::<8>(_mm256_and_si256(v, _mm256_set1_epi32(0xff00))));
                let w = _mm256_add_epi32(_mm256_set1_epi32(256), _mm256_sub_epi32(_mm256_slli_epi32::<16>(f), f));
                V(_mm256_mul_ps(_mm256_cvtepi32_ps(_mm256_madd_epi16(v, w)), _mm256_set1_ps(PAIR_SCALE)))
            }
        }
        #[inline(always)]
        fn records(t: &[[f32; 8]], at: __m256i) -> [V; 8] {
            let mut i = [0i32; 8];
            Avx::store_i(at, &mut i);
            unsafe {
                macro_rules! row { ($n:expr) => { _mm256_loadu_ps(t[i[$n] as usize].as_ptr()) } }
                let r = [row!(0), row!(1), row!(2), row!(3), row!(4), row!(5), row!(6), row!(7)];
                let (a0, a1) = (_mm256_unpacklo_ps(r[0], r[1]), _mm256_unpackhi_ps(r[0], r[1]));
                let (a2, a3) = (_mm256_unpacklo_ps(r[2], r[3]), _mm256_unpackhi_ps(r[2], r[3]));
                let (a4, a5) = (_mm256_unpacklo_ps(r[4], r[5]), _mm256_unpackhi_ps(r[4], r[5]));
                let (a6, a7) = (_mm256_unpacklo_ps(r[6], r[7]), _mm256_unpackhi_ps(r[6], r[7]));
                let (b0, b1) = (_mm256_shuffle_ps::<0x44>(a0, a2), _mm256_shuffle_ps::<0xee>(a0, a2));
                let (b2, b3) = (_mm256_shuffle_ps::<0x44>(a1, a3), _mm256_shuffle_ps::<0xee>(a1, a3));
                let (b4, b5) = (_mm256_shuffle_ps::<0x44>(a4, a6), _mm256_shuffle_ps::<0xee>(a4, a6));
                let (b6, b7) = (_mm256_shuffle_ps::<0x44>(a5, a7), _mm256_shuffle_ps::<0xee>(a5, a7));
                macro_rules! half { ($s:literal, $a:expr, $b:expr) => { V(_mm256_permute2f128_ps::<$s>($a, $b)) } }
                [half!(0x20, b0, b4), half!(0x20, b1, b5), half!(0x20, b2, b6), half!(0x20, b3, b7), half!(0x31, b0, b4), half!(0x31, b1, b5), half!(0x31, b2, b6), half!(0x31, b3, b7)]
            }
        }
        #[inline(always)]
        fn widen(s: &[f32]) -> V {
            let s = &s[..4];
            unsafe {
                let v = _mm256_castps128_ps256(_mm_loadu_ps(s.as_ptr()));
                let a = _mm256_permutevar8x32_ps(v, _mm256_setr_epi32(0, 0, 1, 1, 1, 1, 2, 2));
                let b = _mm256_permutevar8x32_ps(v, _mm256_setr_epi32(1, 1, 2, 2, 2, 2, 3, 3));
                V(_mm256_add_ps(a, _mm256_mul_ps(_mm256_sub_ps(b, a), _mm256_loadu_ps(WIDEN.as_ptr()))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rings(n: usize, seed: u32) -> Vec<Ring> { random(n * 3, seed + 1).chunks_exact(3).map(|v| Ring { share: v[0], rgb: (v[1] * 16_777_215.0) as u32, joined: v[2] > 0.6 }).collect() }
    fn stars(n: usize) -> Vec<Star> { (0..n).map(|i| Star { id: i as u64, rgb: 0x46b4ff ^ i as u32 * 0x1234, size: 0.4 + i as f32 * 0.1, ring: i, idle: false }).collect() }
    /// 跳过飞来的过程，都已经在轨道上、连着带子
    fn settle(o: &mut Hole) { for (i, b) in o.bodies.iter_mut().enumerate() { b.come = COME; b.link = (0.0, 1.0); b.phase = (0.12 + i as f64 * 0.381_966).fract() * std::f64::consts::TAU; } }
    /// 有几颗恒星连着带子
    fn tied(o: &Hole) -> usize { o.bodies.iter().filter(|b| !b.gone && !b.lost && b.tied() > 0.0).count() }
    fn hole(w: usize, h: usize, scale: f32, r: usize, s: usize) -> (Hole, Vec<u32>) {
        let mut o = Hole::new(w, h, scale);
        o.set_rings(&rings(r, 3));
        o.set_stars(&stars(s));
        settle(&mut o);
        let n = o.w * o.h;
        (o, vec![0; n])
    }

    /// 可移植版和 AVX2 版逐位相同，容差 0
    #[test]
    fn soft_equals_avx() {
        for scale in [1.0, 1.5] {
            let (mut a, mut pa) = hole(280, 190, scale, 9, 7);
            if !a.avx { return; }
            let (mut b, mut pb) = hole(280, 190, scale, 9, 7);
            b.avx = false;
            b.build();
            for f in 0..150 {
                for o in [&mut a, &mut b] {
                    if f == 0 { o.set_planets(&planets(12)); for i in 0..7 { o.set_rate(i, 40.0 * i as f32); } }
                    if f % 9 == 0 { o.feed(f as u64 / 9 % 7, 0.8); o.feed(1000 + f as u64 % 12, 0.8); }
                    if f == 60 { o.set_size(0.6); }
                    if f == 100 { o.highlight(Some(2)); o.set_rings(&rings(5, 9)); }
                }
                let (ra, rb) = (a.frame(0.1, 1.0, &mut pa), b.frame(0.1, 1.0, &mut pb));
                assert_eq!(ra, rb);
                assert!(f < 30 || pa.iter().any(|p| p >> 24 == 255));
                let worst = pa.iter().zip(&pb).flat_map(|(x, y)| [0, 8, 16, 24].map(|s| (x >> s & 255).abs_diff(y >> s & 255))).max().unwrap();
                assert_eq!(worst, 0, "第 {f} 帧");
            }
        }
    }

    /// 各种尺寸、数量、乱序操作：不越界、颜色不超过不透明度、画布外不动、返回的区域盖住所有变化
    #[test]
    fn any_input() {
        for (w, h, scale) in [(0, 0, 1.0), (1, 1, 1.0), (3, 2, 2.0), (7, 40, 1.0), (40, 7, 1.0), (33, 17, 1.5), (64, 64, 0.1), (201, 133, 1.25), (960, 300, 1.0)] {
            for avx in [true, false] {
                let (mut o, mut p) = hole(w, h, scale, 0, 0);
                o.avx &= avx;
                o.build();
                p.extend([0xdead_beef; 16]);
                let n = p.len() - 16;
                let mut old = p.clone();
                let r = random(400, w as u32 + 7);
                for (f, v) in r.chunks_exact(4).enumerate() {
                    if f % 7 == 3 { o.set_planets(&planets((v[1] * 40.0) as usize)); }
                    if f % 5 == 1 { o.set_rate((v[2] * 12.0) as u64, [v[1] * 400.0, f32::NAN, -5.0, 1e30][f % 4]); }
                    match (v[0] * 9.0) as usize {
                        0 => o.set_rings(&rings((v[1] * 40.0) as usize, f as u32)),
                        1 => o.set_stars(&stars((v[1] * 20.0) as usize)),
                        2 => o.set_size([0.0, 0.3, 1.0, 9.0, f32::NAN][(v[1] * 4.9) as usize]),
                        3 => o.highlight(Some((v[1] * 50.0) as usize)),
                        4 => o.reset(),
                        5 => o.highlight(None),
                        6 => o.feed(3, f32::NAN),
                        _ => for i in 0..12 { o.feed(i, v[1]); },
                    }
                    let [x, y, rw, rh] = o.frame([0.016, 0.25, 3.0, 0.0][(v[2] * 3.9) as usize], v[3] * 3.0, &mut p);
                    o.pick(v[1] * w as f32, v[2] * h as f32);
                    assert!(o.moons.len() <= MAX_MOONS);
                    assert!(p[n..].iter().all(|&v| v == 0xdead_beef));
                    for (i, (&c, &q)) in p[..n].iter().zip(&old).enumerate() {
                        let a = c >> 24;
                        assert!(a >= c >> 16 & 255 && a >= c >> 8 & 255 && a >= c & 255, "{c:08x}");
                        let (px, py) = (i % o.w, i / o.w);
                        assert!(c == q || (px >= x && px < x + rw && py >= y && py < y + rh), "区域外变了 {px},{py}");
                    }
                    old.copy_from_slice(&p);
                }
            }
        }
    }

    #[test]
    fn can_move_between_threads() { fn send<T: Send>() {} send::<Hole>(); }

    /// 逐帧跑一段，返回最大的一处突跳 (分量, 第几帧, 第几块)，和最大的持续隔帧闪烁（一亮一暗连着 8 帧）。平稳变化时都接近 0；星在正后方合成一个环时变化最大，约 2 和 0.4
    fn flicker(o: &mut Hole, fps: f32, speed: f32, frames: usize, skip: usize, mut each: impl FnMut(&mut Hole, usize)) -> ((f32, usize, usize), f32) {
        let mut p = vec![0; o.w * o.h];
        let (cols, rows) = (o.w / 20, o.h / 20);
        let mut past: Vec<Vec<f32>> = Vec::new();
        let mut worst = (0.0f32, 0, 0);
        let (mut beat, mut wave) = (vec![0.0f32; cols * rows], 0.0f32);
        for f in 0..frames {
            each(o, f);
            o.frame(1.0 / fps, speed, &mut p);
            // 20×20 一块的平均亮度，0–255
            let mut m = vec![0.0f32; cols * rows];
            for (i, v) in p.iter().enumerate() { let (x, y) = (i % o.w / 20, i / o.w / 20); if x < cols && y < rows { m[y * cols + x] += ((v >> 16 & 255) + (v >> 8 & 255) + (v & 255)) as f32 / 1200.0; } }
            past.push(m);
            if f < skip + 4 { continue; }
            for i in 0..cols * rows {
                let g = |k: usize| past[f - k][i];
                let e = (g(0) - 3.0 * g(1) + 3.0 * g(2) - g(3)) / 8.0;
                beat[i] = beat[i] * 0.875 + if f % 2 == 0 { e } else { -e } * 0.125;
                wave = wave.max(beat[i].abs());
                let e = e.abs();
                if e > worst.0 { worst = (e, f, i); }
            }
        }
        (worst, wave)
    }
    fn planets(n: usize) -> Vec<Planet> { (0..n).map(|i| Planet { id: 1000 + i as u64, star: i as u64 % 5, rgb: 0xff7a2e, size: 0.5 + i as f32 % 3.0 * 0.4 }).collect() }

    /// 忙时（每秒几次回复、两倍转速、速率 300）：每小块的亮度都平稳变化，没有一帧亮一帧暗。
    /// 星从黑洞背后掠过时像走得很快，按 192 帧走才分得清是真在动还是在闪
    #[test]
    fn no_flicker_when_busy() {
        let (mut o, _) = hole(960, 300, 1.0, 12, 4);
        o.set_planets(&planets(8));
        for i in 0..4 { o.set_rate(i, 75.0 * (i + 1) as f32); }
        let mut p = vec![0; o.w * o.h];
        for _ in 0..110 { o.frame(1.0 / 48.0, 2.0, &mut p); }
        let (worst, wave) = flicker(&mut o, 192.0, 2.0, 2000, 0, |o, f| if f % 44 == 0 { o.feed(f as u64 / 44 % 4, 0.7); });
        println!("忙时：突跳最大 {:.3}/255，第 {} 帧第 {} 块；持续闪烁 {wave:.3}/255", worst.0, worst.1, worst.2);
        assert!(worst.0 < 2.2 && wave < 0.45, "{worst:?} {wave}");
    }

    /// 吸进去、变暗、行星坠落的全程也不闪。恒星飞得快，按 192 帧走，真在动的东西每帧变得很少，跳变藏不住
    #[test]
    fn swallowing_is_smooth() {
        let (mut o, mut p) = hole(960, 300, 1.0, 12, 4);
        o.set_planets(&planets(8));
        for _ in 0..110 { o.frame(1.0 / 48.0, 1.0, &mut p); }
        let (worst, wave) = flicker(&mut o, 192.0, 1.0, 1700, 0, |o, f| {
            let mut s = stars(4);
            match f {
                40 => o.set_planets(&planets(4)),
                200 => { s.remove(1); o.set_stars(&s) }
                1000 => { s[3].idle = true; s.remove(1); o.set_stars(&s) }
                1400 => { s.remove(1); o.set_stars(&s) }
                _ => {}
            }
        });
        println!("吸入：突跳最大 {:.3}/255，第 {} 帧第 {} 块；持续闪烁 {wave:.3}/255", worst.0, worst.1, worst.2);
        assert!(worst.0 < 2.2 && wave < 0.45, "{worst:?} {wave}");
    }

    /// 从 0.12 一路长到 1.15，边长边吃：同样不闪
    #[test]
    fn growth_is_smooth() {
        let (mut o, _) = hole(960, 300, 1.0, 12, 2);
        o.set_size(0.12);
        let mut p = vec![0; o.w * o.h];
        for _ in 0..110 { o.frame(1.0 / 48.0, 0.3, &mut p); }
        let (worst, wave) = flicker(&mut o, 192.0, 0.3, 2300, 0, |o, f| {
            o.set_size(0.12 + 1.03 * f as f32 / 1920.0);
            if f % 92 == 0 { o.feed(f as u64 / 92 % 2, 0.6); }
        });
        println!("长大：突跳最大 {:.3}/255，第 {} 帧第 {} 块；持续闪烁 {wave:.3}/255", worst.0, worst.1, worst.2);
        assert!((o.zoom.aim - 1.15).abs() < 0.01 && worst.0 < 1.4 && wave < 0.45, "{worst:?} {wave}");
    }

    /// 透镜的正反两个方向对得上，向量填的表和逐个算的一致
    #[test]
    fn lens_round_trip() {
        let rays = Rays::new();
        for d in [-60.0, -18.0, -3.0, 0.0, 0.5, 4.0, 18.0, 150.0] { for i in 0..200 {
            let rho = i as f32 * 0.3 + 0.01;
            let b = rays.image(rho, d);
            assert!((b * rays.lens(b, d) - rho).abs() < 0.02, "d={d} rho={rho} b={b}");
        } }
        let mut t = vec![0.0; LENS_N + 8];
        for d in [-18.0, 0.0, 18.0, 150.0] {
            rays.fill::<Soft>(&mut t, 0.17, d);
            for (i, v) in t.iter().enumerate() { let w = rays.lens((i as f32 * 0.17).max(0.05), d); assert!((v - w).abs() < 1e-3 * w.abs().max(1.0), "d={d} i={i} {v} {w}"); }
        }
    }

    /// 每颗恒星最多 8 颗、全场 24 颗；没有恒星的不画；恒星先消失时跟着落回去；名单里去掉的也会收走
    #[test]
    fn planets_come_and_go() {
        let (mut o, mut p) = hole(280, 190, 1.0, 5, 5);
        let mut run = |o: &mut Hole, n: usize| for _ in 0..n { o.frame(0.05, 1.0, &mut p); };
        o.set_planets(&(0..20).map(|i| Planet { id: i, star: 1, rgb: 0xff7a2e, size: 1.0 }).collect::<Vec<_>>());
        run(&mut o, 60);
        assert_eq!(o.moons.len(), 8);
        o.set_planets(&(0..60).map(|i| Planet { id: 100 + i, star: i % 5, rgb: 0xff7a2e, size: 1.0 }).collect::<Vec<_>>());
        run(&mut o, 60);
        assert!(o.moons.len() <= 24 && (0..5).all(|s| o.moons.iter().filter(|m| m.star == s).count() <= 8));
        o.set_planets(&[Planet { id: 1, star: 777, rgb: 0xff7a2e, size: 1.0 }, Planet { id: 2, star: 1, rgb: 0xff7a2e, size: 1.0 }]);
        run(&mut o, 60);
        o.feed(1, 1.0);
        run(&mut o, 3);
        assert!(o.moons.len() == 2 && o.scene.orbs.iter().all(|m| m.id == 2) && !o.scene.orbs.is_empty());
        // 行星的回复会流到它的恒星
        o.feed(2, 1.0);
        run(&mut o, 30);
        assert!(o.bodies.iter().find(|b| b.id == 1).unwrap().pipe.peak() > 0.2);
        // 点得中
        let m = *o.scene.orbs.iter().find(|m| !m.hidden).unwrap();
        let k = o.unit();
        assert_eq!(o.pick(140.0 + m.x / k + 3.0, 95.0 - m.y / k + 3.0), Some(Pick::Planet(2)));
        // 恒星先走，行星还在名单里；恒星回来时重新甩出来
        o.set_stars(&[]);
        run(&mut o, 240);
        assert!(o.scene.orbs.is_empty() && o.bodies.is_empty() && tied(&o) == 0);
        o.set_stars(&stars(2));
        run(&mut o, 60);
        assert!(!o.scene.orbs.is_empty());
        o.set_planets(&[]);
        run(&mut o, 60);
        assert!(o.moons.is_empty() && o.scene.orbs.is_empty());
    }

    /// 新恒星从画面外飞来，甩过黑洞后落在自己的轨道上，落定那一刻位置和快慢都接得上；飞来途中关掉也收得干净
    #[test]
    fn new_stars_are_captured() {
        for size in [0.12, 0.6] {
            let (mut o, mut p) = hole(960, 300, 1.0, 6, 1);
            o.set_size(size);
            for _ in 0..140 { o.frame(1.0 / 48.0, 1.0, &mut p); }
            o.set_stars(&stars(4));
            let edge = (R_OUT - 0.2) * size;
            let far = |b: &Body| b.fly(edge, 0.0).0 * WIDE;
            assert!(o.bodies[1..].iter().all(|b| far(b) > SPAN && b.tied() == 0.0));
            assert!(o.bodies[3].come < o.bodies[2].come && o.bodies[2].come < o.bodies[1].come);
            let mut old: Vec<(f32, f32)> = Vec::new();
            for f in 0..260 {
                o.frame(1.0 / 48.0, 1.0, &mut p);
                let now: Vec<_> = o.scene.suns.iter().map(|s| (s.x, s.y)).collect();
                for (a, b) in now.iter().zip(&old) { assert!(len(a.0 - b.0, a.1 - b.1) < 1.6, "第 {f} 帧跳了 {a:?} {b:?}"); }
                if f < 30 { assert!(o.bodies[1].tied() == 0.0); }
                old = now;
            }
            assert!(o.bodies.iter().all(|b| b.come == COME && b.tied() == 1.0 && far(b) == ORBITS[b.slot].0 * WIDE));
            o.set_stars(&(0..6).map(|i| Star { id: i, ..stars(1)[0] }).collect::<Vec<_>>());
            for _ in 0..60 { o.frame(1.0 / 48.0, 1.0, &mut p); }
            o.set_stars(&stars(4));
            for _ in 0..620 { o.frame(1.0 / 48.0, 0.0, &mut p); }
            assert_eq!(o.bodies.len(), 4);
        }
    }

    /// 会话结束：恒星只往里掉、不往外飘，掉完黑洞鼓一下，收得干干净净；行星掉进恒星，恒星闪一下
    #[test]
    fn ended_stars_are_swallowed() {
        for size in [0.12, 0.7, 1.15] {
            let (mut o, mut p) = hole(960, 300, 1.0, 6, 3);
            o.set_size(size);
            o.set_planets(&[Planet { id: 9, star: 0, rgb: 0xff7a2e, size: 1.0 }, Planet { id: 10, star: 1, rgb: 0xff7a2e, size: 1.0 }]);
            for _ in 0..240 { o.frame(1.0 / 48.0, 1.0, &mut p); }
            o.set_planets(&[Planet { id: 10, star: 1, rgb: 0xff7a2e, size: 1.0 }]);
            let mut flare = 0.0f32;
            for _ in 0..90 { o.frame(1.0 / 48.0, 1.0, &mut p); flare = flare.max(o.bodies[0].flare.0); }
            assert!(o.moons.len() == 1 && flare > 0.5, "{flare}");
            let keep = stars(3);
            o.set_stars(&keep[..1]);
            let edge = (R_OUT - 0.2) * size;
            let (mut last, mut top) = (f32::MAX, 0.0f32);
            for f in 0..600 {
                o.frame(1.0 / 48.0, 0.0, &mut p); // 别的都停了也照样吸完
                if let Some(b) = o.bodies.iter().find(|b| b.id == 1) { let r = b.sink(edge).0; assert!(r <= last, "第 {f} 帧往外飘了"); last = r; }
                assert!(o.scene.suns.iter().all(|s| s.x.is_finite() && s.y.is_finite()) && tied(&o) == 1);
                top = top.max(o.zoom.now);
            }
            assert!(last <= edge * 1.001 && top > size * 1.05 && top < size * 1.16, "{last} {top}");
            assert!(o.bodies.len() == 1 && (o.zoom.now / size - 1.0).abs() < 0.01, "{} {}", o.bodies.len(), o.zoom.now);
        }
    }

    /// 刚开始掉就又跑起来：拉回原轨道；掉过头了：旧的照样吸完，另来一颗新的
    #[test]
    fn can_come_back_early() {
        let (mut o, mut p) = hole(280, 190, 1.0, 6, 2);
        let mut run = |o: &mut Hole, n: usize| for _ in 0..n { o.frame(0.05, 1.0, &mut p); };
        run(&mut o, 60);
        o.set_stars(&stars(1));
        run(&mut o, 12);
        o.set_stars(&stars(2));
        run(&mut o, 40);
        assert!(o.bodies.len() == 2 && o.bodies.iter().all(|b| b.fall == 0.0 && !b.lost));
        o.set_stars(&stars(1));
        run(&mut o, 30);
        o.set_stars(&stars(2));
        o.feed(1, 1.0);
        run(&mut o, 2);
        assert!(o.bodies.iter().filter(|b| b.id == 1).count() == 2 && tied(&o) == 1);
        run(&mut o, 240);
        assert!(o.bodies.len() == 2 && o.bodies.iter().all(|b| !b.lost));
    }

    /// 答完在等人：变暗、带子收走、留在轨道上，也停得下来；再说话就亮回来，带子重新连上
    #[test]
    fn waiting_stars_go_dim() {
        let (mut o, mut p) = hole(280, 190, 1.0, 6, 2);
        for _ in 0..60 { o.frame(0.05, 1.0, &mut p); }
        let mut s = stars(2);
        for v in &mut s { v.idle = true; }
        o.set_stars(&s);
        let mut n = 0;
        while !o.still() { o.frame(0.05, 0.0, &mut p); n += 1; assert!(n < 400, "停不下来"); }
        assert!(o.scene.suns.len() == 2 && o.scene.segs.is_empty() && tied(&o) == 0 && o.bodies.iter().all(|b| b.awake == 0.0));
        s[0].idle = false;
        o.set_stars(&s);
        for _ in 0..80 { o.frame(0.05, 1.0, &mut p); }
        assert!(o.bodies[0].tied() == 1.0 && o.bodies[0].awake == 1.0 && o.bodies[1].tied() == 0.0 && !o.scene.segs.is_empty());
        // 暗着的直接关掉：先点亮再撕开
        o.set_stars(&s[..1]);
        for _ in 0..240 { o.frame(0.05, 1.0, &mut p); }
        assert_eq!(o.bodies.len(), 1);
    }

    /// 里圈明显比外圈转得快
    #[test]
    fn inner_orbits_are_faster() {
        let (mut o, mut p) = hole(280, 90, 1.0, 5, 12);
        for _ in 0..60 { o.frame(0.05, 1.0, &mut p); }
        let old: Vec<f64> = o.bodies.iter().map(|b| b.phase).collect();
        for _ in 0..40 { o.frame(0.05, 1.0, &mut p); }
        let mut v: Vec<(f32, f64)> = o.bodies.iter().zip(old).map(|(b, a)| (ORBITS[b.slot].0, (b.phase - a).rem_euclid(std::f64::consts::TAU))).collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert!(v.windows(2).all(|w| w[0].1 > w[1].1 * 1.02) && v[0].1 > v[11].1 * 2.6, "{v:?}");
    }

    /// 各种大小下，恒星带着行星绕满一圈（经过正面、背面）都不越界、不跳变；带子始终连着恒星和盘
    #[test]
    fn full_orbit_at_every_size() {
        for size in [0.12, 0.35, 0.7, 1.15] {
            let (mut o, mut p) = hole(280, 190, 1.0, 6, 1);
            o.set_size(size);
            o.set_planets(&[Planet { id: 9, star: 0, rgb: 0xff7a2e, size: 1.0 }]);
            for _ in 0..70 { o.frame(0.05, 1.0, &mut p); }
            assert!((o.zoom.now - size).abs() < 0.002, "{size} {}", o.zoom.now);
            let mut old = p.clone();
            let (mut d, mut front, mut back) = (Vec::new(), false, false);
            for _ in 0..1500 {
                o.frame(0.05, 1.0, &mut p);
                d.push(p.iter().zip(&old).map(|(a, b)| (a >> 24).abs_diff(b >> 24) as u64).sum::<u64>());
                old.copy_from_slice(&p);
                let s = o.scene.suns[0];
                if s.depth.abs() > 9.0 && s.x.abs() < 2.0 { if s.depth < 0.0 { front = true; } else { back = true; } }
                assert!(o.scene.segs.iter().all(|g| len(g.a.x - g.b.x, g.a.y - g.b.y) < 60.0), "带子断开");
                assert!(o.scene.wires.iter().all(|w| len(w.a.x - w.b.x, w.a.y - w.b.y) < 30.0), "轨迹被拉直");
            }
            assert!(front && back);
            for w in d.windows(9) {
                let near = w.iter().enumerate().filter(|(i, _)| *i != 4).map(|(_, v)| *v).max().unwrap();
                assert!(w[4] <= near * 2 + 600, "大小 {size} 跳变 {w:?}");
            }
        }
    }

    /// 开场约 2 秒从一个点长到目标；收场后停在 0.12，直到再给目标；吃到东西会鼓一下
    #[test]
    fn grows_from_a_dot() {
        let (mut o, mut p) = hole(280, 190, 1.0, 6, 2);
        o.set_size(0.8);
        let mut last = 0.0;
        for f in 0..96 { o.frame(1.0 / 48.0, 1.0, &mut p); assert!(o.zoom.now >= last && (f > 3 || o.zoom.now < 0.03)); last = o.zoom.now; }
        assert!(last > 0.75);
        for _ in 0..48 { o.frame(1.0 / 48.0, 1.0, &mut p); }
        o.feed(0, 1.0);
        let mut top = 0.0f32;
        for _ in 0..200 { o.frame(1.0 / 48.0, 1.0, &mut p); top = top.max(o.zoom.now); }
        assert!(top > 0.8 * 1.02 && top < 0.8 * 1.06, "{top}");
        o.reset();
        for _ in 0..240 { o.frame(1.0 / 48.0, 1.0, &mut p); }
        assert!((o.zoom.now - 0.12).abs() < 0.006, "{}", o.zoom.now);
    }

    #[test]
    fn still_means_still() {
        let (mut o, mut p) = hole(280, 190, 1.0, 9, 5);
        o.set_planets(&planets(9));
        for i in 0..5 { o.set_rate(i, 60.0 * i as f32); }
        o.feed(1, 1.0);
        for _ in 0..30 { o.frame(0.05, 1.0, &mut p); assert!(!o.still()); }
        let mut n = 0;
        while !o.still() { o.frame(0.05, 0.0, &mut p); n += 1; assert!(n < 400, "停不下来"); }
        let old = p.clone();
        for _ in 0..20 { assert_eq!(o.frame(0.05, 0.0, &mut p), [0; 4]); assert!(p == old && o.still()); }
        o.feed(1, 0.5);
        for _ in 0..20 { o.frame(0.05, 0.0, &mut p); }
        assert!(p != old);
    }

    /// 最挤的时候窗口最外一圈也是全透明
    #[test]
    fn border_is_clear() {
        let (mut o, mut p) = hole(960, 300, 1.0, 12, 12);
        for f in 0..240 {
            if f % 4 == 0 { for i in 0..12 { o.feed(i, 1.0); } }
            o.frame(0.1, 1.0, &mut p);
            let edge = (0..960).flat_map(|x| [x, 299 * 960 + x]).chain((0..300).flat_map(|y| [y * 960, y * 960 + 959]));
            for i in edge { assert!(p[i] >> 24 <= 3, "第 {f} 帧 {}", p[i] >> 24); }
        }
    }

    #[test]
    fn pick_finds_things() {
        let (mut o, mut p) = hole(1920, 600, 2.0, 0, 3);
        o.set_rings(&[Ring { share: 0.5, rgb: 0xff0000, joined: false }, Ring { share: 0.5, rgb: 0x00ff00, joined: false }]);
        for _ in 0..40 { o.frame(0.1, 1.0, &mut p); }
        assert_eq!(o.pick(3.0, 3.0), None);
        assert_eq!(o.pick(960.0, 270.0), None); // 影子
        // 从中间往左走：先里圈后外圈
        let seen: Vec<_> = (0..150).filter_map(|i| match o.pick(880.0 - 2.0 * i as f32, 316.0) { Some(Pick::Ring(r)) => Some(r), _ => None }).collect();
        assert!(seen.first() == Some(&0) && seen.last() == Some(&1), "{seen:?}");
        for s in o.scene.suns.iter().filter(|s| s.depth < 0.0) {
            let k = o.unit();
            let at = o.rays.image(len(s.x, s.y), s.depth) / len(s.x, s.y) / k;
            let id = o.pick(960.0 + s.x * at, 300.0 - s.y * at);
            assert!(matches!(id, Some(Pick::Star(_))), "{id:?}");
        }
    }

    /// 恒星绕一圈，相邻两帧画面变化平稳：身前身后切换、经过正后方都没有跳变
    #[test]
    fn orbit_is_smooth() {
        let (mut o, mut p) = hole(280, 190, 1.0, 0, 1);
        for _ in 0..30 { o.frame(0.05, 1.0, &mut p); }
        let mut old = p.clone();
        let mut d = Vec::new();
        for _ in 0..1900 {
            o.frame(0.05, 1.0, &mut p);
            d.push(p.iter().zip(&old).map(|(a, b)| (a >> 24).abs_diff(b >> 24) as u64).sum::<u64>());
            old.copy_from_slice(&p);
        }
        for w in d.windows(9) {
            let near: u64 = w.iter().enumerate().filter(|(i, _)| *i != 4).map(|(_, v)| *v).max().unwrap();
            assert!(w[4] <= near * 2 + 400, "跳变 {w:?}");
        }
    }
}

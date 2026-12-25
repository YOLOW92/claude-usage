//! 界面：排版、动画调度、鼠标、窗口。
//! 不动的部分画进一张底图；主图是单独一块像素，变形时由粒子引擎逐帧合成；每帧只重画真正变动的区域。

use crate::charts::{kind_names, types, Hov, Kind, Plot, KINDS};
use crate::ffi::*;
use crate::fx::{Fx, Style};
use crate::gfx::*;
use crate::lang::{self, en, tr};
use crate::store::Db;
use crate::view::{self, Range, Tool, View};
use crate::{now, price, scan, Saved};
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_uint, CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

/// 0→1 的进度，按帧时钟走，掉帧也不变慢；start 为 0 表示等第一帧
struct Clock {
    start: i64,
    len: f64,
    p: f64,
}
impl Clock {
    fn new(sec: f64) -> Self {
        Clock { start: 0, len: sec * 1e6, p: 1.0 }
    }
    fn go(&mut self) {
        (self.start, self.p) = (0, 0.0);
    }
    fn tick(&mut self, now: i64) {
        if self.p < 1.0 {
            if self.start == 0 {
                self.start = now;
            }
            self.p = ((now - self.start) as f64 / self.len).clamp(0.0, 1.0);
        }
    }
    fn on(&self) -> bool {
        self.p < 1.0
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Range(usize),
    Money(bool),
    Kind(usize),
    Tool(usize),
    Back,
}
const RANGES: [Range; 4] = [Range::Today, Range::Days(7), Range::Days(30), Range::All];
const TOOLS: [Tool; 3] = [Tool::All, Tool::Claude, Tool::Codex];
fn range_names() -> [&'static str; 4] {
    if en() { ["Today", "7 days", "30 days", "All"] } else { ["今天", "7 天", "30 天", "全部"] }
}

/// 画面为什么变，决定主图怎么变形
#[derive(Clone, Copy, PartialEq)]
enum Why {
    First,
    Kind,
    Data,
    /// 点了主图上的某处，从那里展开
    Drill(f64, f64),
    /// 每分钟的自动更新
    Live,
}

struct Seg {
    x: f64,
    y: f64,
    /// 文字、宽度、是否选中、动作
    items: Vec<(&'static str, f64, bool, Act)>,
}
impl Seg {
    fn rect(&self) -> Box4 {
        if self.items.is_empty() {
            return [0.0; 4]; // 这次用不上的一组
        }
        [self.x, self.y, self.items.iter().map(|i| i.1).sum::<f64>() + 6.0, 32.0]
    }
    fn pill(&self) -> [f64; 2] {
        let Some(on) = self.items.iter().position(|i| i.2) else { return [3.0, 3.0] };
        let l = 3.0 + self.items[..on].iter().map(|i| i.1).sum::<f64>();
        [l, l + self.items[on].1]
    }
}

/// 主图那一块：位置、正在显示的像素、图本身
struct Stage {
    rect: Box4,
    show: Layer,
    plot: Plot,
}
/// 变形期间才有的三张图：旧的、空的、新的
#[derive(Default)]
struct Morph {
    on: bool,
    from: Vec<u32>,
    blank: Vec<u32>,
    to: Vec<u32>,
}

/// 一份排好的画面：不动的部分已经画进 base，其余记下位置和目标
struct Scene {
    size: [f64; 3],
    base: Layer,
    segs: [Seg; 4],
    back: Option<Box4>,
    /// 滚动数字的位置和目标文字
    tiles: [Box4; 4],
    says: [String; 4],
    /// 占比条：型号名、颜色、占比、x、y
    share: Vec<(String, u32, f64, f64, f64)>,
    need: f64,
}

/// 提示框预先画成一张小图，滑动时只是贴上去
struct Tip {
    img: Layer,
    at: [f64; 2],
    size: [f64; 2],
}

struct App {
    db: Option<Db>,
    err: Option<String>,
    /// 数据是几点的
    asof: String,
    view: Option<View>,
    range: usize,
    /// 钻进去的路径：起止日、名字，和从哪种图进来的
    path: Vec<(i64, i64, String, usize)>,
    kind: usize,
    /// 只看哪个工具，TOOLS 的下标
    tool: usize,
    money: bool,
    dark: bool,
    /// 系统设置里关了动画就不动
    motion: bool,
    font: CString,
    off: i64,
    hour: i64,
    texts: Option<Texts>,
    scene: Option<Scene>,
    stage: Option<Stage>,
    morph: Morph,
    fx: Option<Fx>,
    why: Why,
    /// 有新用量，但动画正在播：播完再演
    later: bool,
    /// 主图还没换：排版和起飞各占一帧，不挤在点击后的同一帧里
    due: Option<Box4>,
    /// 换下来的底图和主图，尺寸没变就接着用，省掉重新申请
    spare: [Option<Layer>; 2],
    /// 数字、滑块、占比条
    main: Clock,
    /// 主图变形
    fly: Clock,
    slide: Clock,
    from_pills: [[f64; 2]; 4],
    from_says: [String; 4],
    from_share: Vec<(String, f64)>,
    hov: Hov,
    light: Option<Box4>,
    tip: Option<Tip>,
    /// 高亮和提示框从哪里滑过来
    from_over: Option<(Box4, [f64; 2])>,
    /// 屏幕上正显示着的高亮和提示框，下一帧要擦掉
    shown: [Option<Box4>; 2],
}

impl App {
    fn new() -> Self {
        App {
            db: None,
            err: None,
            asof: String::new(),
            view: None,
            range: 2,
            path: Vec::new(),
            kind: 0,
            tool: 0,
            money: false,
            dark: false,
            motion: true,
            font: c"Sans".to_owned(),
            off: view::utc_offset(),
            hour: 0,
            texts: None,
            scene: None,
            stage: None,
            morph: Morph::default(),
            fx: None,
            why: Why::First,
            later: false,
            due: None,
            spare: [None, None],
            main: Clock::new(0.7),
            fly: Clock::new(1.0),
            slide: Clock::new(0.14),
            from_pills: [[0.0; 2]; 4],
            from_says: Default::default(),
            from_share: Vec::new(),
            hov: Hov::None,
            light: None,
            tip: None,
            from_over: None,
            shown: [None; 2],
        }
    }
    fn theme(&self) -> &'static Theme {
        if self.dark { &DARK } else { &LIGHT }
    }
    fn subtitle(&self) -> String {
        if self.err.is_some() {
            return crate::trf!("更新失败，数据停在 {}", "Update failed, data from {}", self.asof);
        }
        let from = if self.db.as_ref().is_some_and(view::both) { tr("Claude Code 和 Codex", "Claude Code and Codex") } else { tr("桌面端 Code 和 CLI", "Desktop and CLI") };
        crate::trf!("{} · {} 更新", "{} · updated {}", from, self.asof)
    }
    fn rebuild(&mut self) {
        let n = now() as i64;
        self.hour = n / 3600;
        let range = self.path.last().map_or(RANGES[self.range], |p| Range::Span { from: p.0, to: p.1 });
        self.view = self.db.as_ref().map(|d| view::build_for(d, TOOLS[self.tool], range, n, self.off));
    }

    /// 数据或选项变了：记下现在的样子当起点，画面等下一次绘制时重排
    fn change(&mut self, why: Why) {
        if let Some(sc) = self.scene.take() {
            self.from_pills = std::array::from_fn(|i| pill_at(self.from_pills[i], sc.segs[i].pill(), self.main.p));
            self.from_says = sc.says;
            self.from_share = sc.share.iter().map(|s| (s.0.clone(), s.2)).collect();
            self.spare[0] = Some(sc.base);
        }
        self.why = why;
        if why != Why::Live {
            self.hov = Hov::None;
        }
        (self.light, self.tip, self.from_over) = (None, None, None);
        if self.motion {
            self.main.go();
        }
    }

    /// 尺寸、数据变过就重排一次；平时直接返回
    fn prepare(&mut self, cr: P, w: f64, h: f64, k: f64) {
        if self.scene.as_ref().is_some_and(|s| s.size == [w, h, k]) {
            return;
        }
        let texts = self.texts.take().unwrap_or_else(|| Texts::new(cr, &self.font));
        if let Some(v) = &self.view {
            let resized = self.scene.is_some();
            let base = Layer::reuse(self.spare[0].take(), w, h, k);
            let mut made = None;
            base.draw(|cr| made = Some(compose(&Canvas::new(cr, &texts), self, v, w, h)));
            let (mut sc, rect) = made.unwrap();
            sc.size = [w, h, k];
            sc.base = base;
            for i in 0..4 {
                if self.from_pills[i][1] == 0.0 {
                    self.from_pills[i] = sc.segs[i].pill();
                }
            }
            self.scene = Some(sc);
            if self.motion && !resized && self.stage.as_ref().is_some_and(|s| s.rect == rect) {
                self.due = Some(rect);
            } else {
                self.due = None;
                self.set_stage(&texts, rect, k, resized);
            }
            // 换来换去多半是同一批字，留着；攒多了再清
            texts.trim(900);
        }
        self.texts = Some(texts);
        self.point();
        self.from_over = None;
        self.shown = self.over();
    }

    fn set_stage(&mut self, texts: &Texts, rect: Box4, k: f64, resized: bool) {
        let Some(v) = &self.view else { return };
        let t = self.theme();
        let mut show = Layer::reuse(self.spare[1].take(), rect[2], rect[3], k);
        let mut plot = None;
        show.draw(|cr| {
            let cv = Canvas::new(cr, texts);
            cv.rect(0.0, 0.0, rect[2], rect[3], t.card);
            plot = Some(Plot::draw(KINDS[self.kind], &cv, t, v, rect[2], rect[3], self.money));
        });
        let plot = plot.unwrap();
        let (w, h) = (show.w, show.h);
        let mut old = self.stage.take();
        self.fly.p = 1.0;
        let m = &mut self.morph;
        if m.on && (resized || !self.motion) {
            self.fx = None; // 半路收场，引擎里的粒子位置作废
        }
        m.on = false;
        // 引擎的坐标上限是 2000 像素，更大的窗口直接换图
        if self.motion && !resized && w.max(h) <= 2000 {
            let fill = |v: &mut Vec<u32>, px: &[u32]| {
                v.clear();
                v.extend_from_slice(px);
            };
            fill(&mut m.to, show.pixels());
            m.blank.clear();
            m.blank.resize(m.to.len(), 0xff00_0000 | t.card);
            match old {
                Some(ref mut o) if (o.show.w, o.show.h) == (w, h) => fill(&mut m.from, o.show.pixels()),
                _ => m.from.clone_from(&m.blank),
            }
            self.spare[1] = old.map(|o| o.show);
            // 画面没变（自动更新只动了一点点数字）就不用演
            if m.from != m.to {
                let fx = self.fx.get_or_insert_with(|| Fx::new(w, h, GRAINS));
                if fx.size() != (w, h) {
                    *fx = Fx::new(w, h, GRAINS);
                }
                let mid = (w as f32 / 2.0, h as f32 / 2.0);
                let (style, origin) = match self.why {
                    Why::First => (Style::Intro, mid),
                    Why::Kind => (Style::Swirl, mid),
                    Why::Data => (Style::Rise, mid),
                    Why::Drill(x, y) => (Style::Implode, (((x - rect[0]) * k) as f32, ((y - rect[1]) * k) as f32)),
                    Why::Live => (Style::Rain, mid),
                };
                let dots = if style == Style::Rain { plot.newest(320, k) } else { plot.dots(GRAINS, k) };
                fx.start(&dots, style, origin);
                self.fly = Clock::new(fx.duration() as f64);
                self.fly.go();
                show.pixels().copy_from_slice(&m.from);
                show.dirty();
                m.on = true;
            }
        }
        self.stage = Some(Stage { rect, show, plot });
    }

    /// 粒子引擎合成一帧，返回主图里变动的区域
    fn fly_frame(&mut self) -> Option<Box4> {
        let (m, Some(st), Some(fx)) = (&mut self.morph, &mut self.stage, &mut self.fx) else { return None };
        let w = st.show.w;
        let k = self.scene.as_ref()?.size[2];
        let sec = (self.fly.p * self.fly.len / 1e6) as f32;
        // 最后一帧也由引擎画，它要据此知道粒子已经落位；画完就和 to 一模一样
        let sec = if self.fly.on() { sec } else { sec.max(fx.duration()) };
        let over = fx.done(sec);
        let hit = fx.frame(sec, &m.from, &m.blank, &m.to, st.show.pixels(), w, self.dark);
        st.show.dirty();
        if over {
            m.on = false;
            self.fly.p = 1.0;
        }
        let r = hit.map(|v| v as f64 / k);
        Some([st.rect[0] + r[0], st.rect[1] + r[1], r[2], r[3]])
    }

    /// 高亮和提示框现在占的位置
    fn over(&self) -> [Option<Box4>; 2] {
        let e = ease(self.slide.p);
        let go = |a: f64, b: f64| if self.slide.on() { mix(a, b, e) } else { b };
        let light = self.light.map(|to| self.from_over.map_or(to, |(f, _)| std::array::from_fn(|i| go(f[i], to[i]))));
        let tip = self.tip.as_ref().map(|t| {
            let f = self.from_over.map_or(t.at, |f| f.1);
            [go(f[0], t.at[0]).round(), go(f[1], t.at[1]).round(), t.size[0], t.size[1]]
        });
        [light, tip]
    }

    /// 按 self.hov 重算高亮和提示框
    fn point(&mut self) {
        (self.light, self.tip) = (None, None);
        let (Some(sc), Some(st), Some(v), Some(texts)) = (&self.scene, &self.stage, &self.view, &self.texts) else { return };
        let t = self.theme();
        let Some((title, rows, near)) = st.plot.tip(t, v, self.hov, self.money) else { return };
        let light = st.plot.light(v, self.hov).map(|r| [r[0] + st.rect[0], r[1] + st.rect[1], r[2], r[3]]);
        let z = 12.0;
        let width = |s: &str, b: bool| texts.get(s, z, b).1;
        let wl = rows.iter().map(|r| width(&r.1, false)).fold(0.0, f64::max);
        let wr = rows.iter().map(|r| width(&r.2, true)).fold(0.0, f64::max);
        let w = ((wl + wr + 64.0).max(width(&title, true) + 24.0) + 2.0).ceil();
        let h = 42.0 + rows.len() as f64 * 20.0;
        let img = Layer::new(w, h, sc.size[2], false);
        img.draw(|cr| {
            let cv = Canvas::new(cr, texts);
            cv.round(0.0, 0.0, w, h, 9.0, t.base, 1.0);
            cv.round(1.0, 1.0, w - 2.0, h - 2.0, 8.0, t.card, 1.0);
            cv.text(13.0, 19.0, &title, z, true, t.ink, Al::L);
            for (i, (c, l, r)) in rows.iter().enumerate() {
                let y = 43.0 + i as f64 * 20.0;
                if let Some(c) = c {
                    cv.round(13.0, y - 4.0, 8.0, 8.0, 2.5, *c, 1.0);
                }
                cv.text(29.0, y, l, z, false, t.ink2, Al::L);
                cv.text(w - 13.0, y, r, z, true, t.ink, Al::R);
            }
        });
        let (right, left, mid) = (near[0] + st.rect[0], near[1] + st.rect[0], near[2] + st.rect[1]);
        let x = if right + w > sc.size[0] - 8.0 { left - w } else { right }.max(8.0);
        let y = (mid - h / 2.0).min(sc.size[1] - h - 8.0).max(8.0);
        self.tip = Some(Tip { img, at: [x.round(), y.round()], size: [w, h] });
        self.light = light;
    }

    fn hover(&mut self, h: Hov) -> bool {
        if h == self.hov {
            return false;
        }
        let old = self.over();
        let same = self.motion && self.stage.as_ref().is_some_and(|s| s.plot.slides());
        self.hov = h;
        self.point();
        self.from_over = old[0].zip(old[1]).filter(|_| same).map(|(l, t)| (l, [t[0], t[1]]));
        self.slide.p = 1.0;
        if self.from_over.is_some() && self.tip.is_some() {
            self.slide.go();
        }
        true
    }

    /// 走一帧，把要重画的区域放进 out
    fn step(&mut self, now: i64, out: &mut Vec<Box4>) {
        let main = self.main.on();
        self.main.tick(now);
        self.slide.tick(now);
        if let Some(rect) = self.due.take() {
            if let (Some(texts), Some(k)) = (self.texts.take(), self.scene.as_ref().map(|s| s.size[2])) {
                self.set_stage(&texts, rect, k, false);
                self.texts = Some(texts);
                self.point();
                out.push(rect);
            }
        } else if self.morph.on {
            self.fly.tick(now);
            out.extend(self.fly_frame());
        }
        self.spoil(main, out);
        if self.later && !self.playing() {
            self.later = false;
            self.rebuild();
            self.change(Why::Live);
            out.extend(self.stage.as_ref().map(|_| [0.0, 0.0, 1e4, 1e4]));
        }
    }
    fn spoil(&mut self, main: bool, out: &mut Vec<Box4>) {
        let new = self.over();
        if new != self.shown || main {
            out.extend(self.shown.iter().chain(&new).flatten());
        }
        self.shown = new;
        if let (true, Some(sc)) = (main, &self.scene) {
            out.extend(sc.segs.iter().map(Seg::rect));
            // 滚动的数字落在小数坐标上，抗锯齿会蹭出裁剪框一行
            out.extend(sc.tiles.iter().map(|r| [r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0]));
            if let (Some(a), Some(b)) = (sc.share.first(), sc.share.last()) {
                out.push([a.3, a.4, SHARE, b.4 - a.4 + 6.0]);
            }
        }
    }
    fn playing(&self) -> bool {
        self.main.on() || self.slide.on() || self.morph.on || self.due.is_some()
    }
    fn moving(&self) -> bool {
        self.playing() || self.later
    }

    fn hit(&self, x: f64, y: f64) -> Option<Act> {
        let sc = self.scene.as_ref()?;
        if sc.back.is_some_and(|b| within(&b, x, y)) {
            return Some(Act::Back);
        }
        for s in &sc.segs {
            if within(&s.rect(), x, y) {
                let mut r = s.x + 3.0;
                for i in &s.items {
                    r += i.1;
                    if x < r {
                        return Some(i.3);
                    }
                }
            }
        }
        None
    }
    fn at(&self, x: f64, y: f64) -> Hov {
        match (&self.stage, &self.view, self.morph.on || self.due.is_some()) {
            (Some(s), Some(v), false) if self.scene.is_some() && within(&s.rect, x, y) => s.plot.at(v, x - s.rect[0], y - s.rect[1]),
            _ => Hov::None,
        }
    }
    /// 指着的这一段能不能点进去
    fn deeper(&self, h: Hov) -> Option<(i64, i64, String)> {
        let v = self.view.as_ref()?;
        match h {
            Hov::Col(i) if v.grain > 0 => v.buckets.get(i).filter(|b| b.sum.tok > 0).map(|b| (b.from, b.to, b.long.clone())),
            Hov::Day(i) => v.days.get(i).filter(|d| d.sum.tok > 0).map(|d| (d.day, d.day, view::date(d.day))),
            _ => None,
        }
        .filter(|n| self.path.last().is_none_or(|p| (p.0, p.1) != (n.0, n.1)))
    }

    /// 返回有没有变化
    fn act(&mut self, a: Act) -> bool {
        let why = match a {
            Act::Range(i) if i != self.range || !self.path.is_empty() => {
                (self.range, self.path) = (i, Vec::new());
                Why::Data
            }
            Act::Money(m) if m != self.money => {
                self.money = m;
                Why::Data
            }
            Act::Kind(k) if k != self.kind => {
                self.kind = k;
                Why::Kind
            }
            Act::Tool(k) if k != self.tool => {
                self.tool = k;
                Why::Data
            }
            Act::Back if !self.path.is_empty() => {
                self.kind = self.path.pop().map_or(self.kind, |p| p.3);
                Why::Kind
            }
            _ => return false,
        };
        if !matches!(a, Act::Money(_) | Act::Kind(_)) {
            self.rebuild();
        }
        self.change(why);
        true
    }
    fn dive(&mut self, x: f64, y: f64) -> bool {
        let Some((from, to, name)) = self.deeper(self.at(x, y)) else { return false };
        self.path.push((from, to, name, self.kind));
        if KINDS[self.kind] == Kind::Calendar {
            self.kind = 0; // 一天在日历上只是一格，换成按小时的柱子
        }
        self.rebuild();
        self.change(Why::Drill(x, y));
        true
    }
}

/// 滑块像橡皮筋：朝前的一边先到，后面的一边跟上
fn pill_at(from: [f64; 2], to: [f64; 2], p: f64) -> [f64; 2] {
    let (fast, slow) = (ease((p * 3.2).min(1.0)), ease((p * 1.7).min(1.0)));
    let (l, r) = if to[0] >= from[0] { (slow, fast) } else { (fast, slow) };
    [mix(from[0], to[0], l), mix(from[1], to[1], r)]
}

// ---------- 绘制 ----------

const GRAINS: usize = 20_000;
const SHARE: f64 = 96.0;
const ROW: f64 = 36.0;

/// 每帧：贴底图和主图，再画会动的部分。只碰 clip 以内的东西。
fn paint(cr: P, app: &App, clip: Box4) {
    let (Some(sc), Some(texts), Some(v)) = (&app.scene, &app.texts, &app.view) else { return };
    let (t, p) = (app.theme(), app.main.p);
    sc.base.paste(cr, 0.0, 0.0);
    let cv = Canvas::new(cr, texts);
    for (s, from) in sc.segs.iter().zip(&app.from_pills) {
        if meets(&s.rect(), &clip) {
            let [l, r] = pill_at(*from, s.pill(), p);
            if r - l > 1.0 {
                cv.round(s.x + l, s.y + 3.0, r - l, 26.0, 6.0, t.card, 1.0);
            }
            let mut x = s.x + 3.0;
            for (name, w, on, _) in &s.items {
                cv.text(x + w / 2.0, s.y + 16.0, name, 12.0, *on, if *on { t.ink } else { t.ink2 }, Al::C);
                x += w;
            }
        }
    }
    for (i, r) in sc.tiles.iter().enumerate() {
        if meets(r, &clip) {
            cv.clip(r);
            cv.roll(r[0], r[1] + 25.0, &app.from_says[i], &sc.says[i], 24.0, t.ink, p);
            cv.unclip();
        }
    }
    let n = sc.share.len() as f64;
    for (i, (name, rgb, f, x, y)) in sc.share.iter().enumerate() {
        if meets(&[*x, *y, SHARE, 6.0], &clip) {
            let old = app.from_share.iter().find(|s| s.0 == *name).map_or(0.0, |s| s.1);
            let q = back((p * 1.5 - 0.5 * i as f64 / n).clamp(0.0, 1.0));
            let f = mix(old, *f, q).clamp(0.0, 1.0);
            if f > 0.0 {
                cv.round(*x, *y, (SHARE * f).max(3.0), 6.0, 3.0, *rgb, 1.0);
            }
        }
    }
    if let Some(st) = &app.stage {
        if meets(&st.rect, &clip) {
            // 只填这一块，不碰外面
            unsafe {
                cairo_set_source_surface(cr, st.show.surf, st.rect[0], st.rect[1]);
                cairo_rectangle(cr, st.rect[0], st.rect[1], st.rect[2], st.rect[3]);
                cairo_fill(cr);
            }
        }
        let [light, tip] = app.over();
        if let Some(r) = light {
            unsafe {
                cairo_save(cr);
                cairo_translate(cr, st.rect[0], st.rect[1]);
            }
            st.plot.draw_light(&cv, t, v, app.hov, [r[0] - st.rect[0], r[1] - st.rect[1], r[2], r[3]]);
            unsafe { cairo_restore(cr) };
        }
        if let (Some(r), Some(tip)) = (tip, &app.tip) {
            tip.img.paste(cr, r[0], r[1]);
        }
    }
}

/// 还没有数据时的画面
fn waiting(cv: &Canvas, t: &Theme, err: Option<&str>, w: f64, h: f64) {
    cv.rect(0.0, 0.0, w, h, t.page);
    let (cx, cy) = (w / 2.0, h / 2.0);
    if let Some(e) = err {
        cv.text(cx, cy, e, 12.0, false, t.ink, Al::C);
        return;
    }
    let (total, done) = (scan::TOTAL.load(Relaxed), scan::DONE.load(Relaxed));
    if total < 1 << 28 {
        return; // 平时更新只要几十毫秒，不闪进度条
    }
    cv.text(cx, cy - 26.0, tr("第一次打开，正在读取全部会话记录", "First run: reading all session logs"), 14.0, true, t.ink, Al::C);
    let f = (done as f64 / total as f64).min(1.0);
    cv.round(cx - 160.0, cy, 320.0, 8.0, 4.0, t.grid, 1.0);
    if f > 0.0 {
        cv.round(cx - 160.0, cy, (320.0 * f).max(8.0), 8.0, 4.0, t.heat[3], 1.0);
    }
    let s = crate::trf!("{:.1} / {:.1} GB，之后只读新增部分", "{:.1} / {:.1} GB. Later runs read only what is new", done as f64 / 1e9, total as f64 / 1e9);
    cv.text(cx, cy + 28.0, &s, 12.0, false, t.ink2, Al::C);
}

/// 排版一次：把不动的部分画进底图，返回其余部分的位置和主图占的矩形
fn compose(cv: &Canvas, app: &App, v: &View, w: f64, h: f64) -> (Scene, Box4) {
    let (t, money) = (app.theme(), app.money);
    cv.rect(0.0, 0.0, w, h, t.page);
    let (m, gap) = (16.0, 12.0);
    let iw = w - 2.0 * m;

    // 切换按钮：底槽是静的，滑块和字每帧画
    let seg = |names: &[&'static str], on: usize, act: &dyn Fn(usize) -> Act| {
        let items = names.iter().enumerate().map(|(i, s)| (*s, cv.width(s, 12.0, true) + 24.0, i == on, act(i))).collect();
        Seg { x: 0.0, y: 14.0, items }
    };
    let range = if app.path.is_empty() { app.range } else { usize::MAX };
    let both = app.db.as_ref().is_some_and(view::both);
    let mut segs = [
        seg(&range_names(), range, &Act::Range),
        seg(&[], 0, &Act::Tool),
        seg(&kind_names(), app.kind, &Act::Kind),
        seg(&[tr("Token", "Tokens"), tr("金额", "Cost")], money as usize, &|i| Act::Money(i == 1)),
    ];
    if both {
        segs[1] = seg(&[tr("全部工具", "All tools"), "Claude", "Codex"], app.tool, &Act::Tool);
    }
    // 一行放得下就均匀排开，放不下就把工具切换挪到第二行
    let wide = |s: &[Seg; 4], skip: usize| s.iter().enumerate().filter(|(i, _)| *i != skip).map(|(_, s)| s.rect()[2]).sum::<f64>();
    let fits = wide(&segs, 9) + 36.0 <= iw;
    let row: Vec<usize> = (0..4).filter(|&i| i != 1 || both && fits).collect();
    let air = (iw - row.iter().map(|&i| segs[i].rect()[2]).sum::<f64>()) / (row.len() - 1) as f64;
    let mut x = m;
    for i in row {
        segs[i].x = x.round();
        x += segs[i].rect()[2] + air;
    }
    if both && !fits {
        (segs[1].x, segs[1].y) = (m, 14.0 + 32.0 + 8.0);
    }
    for s in segs.iter().filter(|s| !s.items.is_empty()) {
        let r = s.rect();
        cv.round(r[0], r[1], r[2], r[3], 8.0, t.grid, 1.0);
    }

    // 数字卡片
    let mut y = 14.0 + 32.0 + gap + if both && !fits { 40.0 } else { 0.0 };
    let tw = ((iw - 3.0 * gap) / 4.0).floor();
    let delta = |money: bool| {
        let Some((p, label)) = v.prev else { return String::new() };
        let (new, old) = (v.total.get(money), p.get(money));
        if old <= 0.0 {
            return String::new();
        }
        let r = new / old;
        if r >= 10.0 {
            return crate::trf!("▲ {:.0} 倍 {}", "▲ {:.0}× {}", r, label);
        }
        let q = (r - 1.0) * 100.0;
        format!("{} {:.0}% {label}", if q >= 0.0 { "▲" } else { "▼" }, q.abs())
    };
    let input: u64 = v.t[0] + v.t[2] + v.t[3] + v.t[4];
    let rate = if input > 0 { v.t[4] as f64 / input as f64 * 100.0 } else { 0.0 };
    let says = [view::tok(v.total.tok as f64), view::usd(v.total.usd), view::tok(v.t[1] as f64), format!("{rate:.1}%")];
    let labels = [
        (tr("总 token", "Total tokens"), delta(false)),
        (tr("估算金额", "Estimated cost"), delta(true)),
        (tr("输出 token", "Output tokens"), tr("模型写出来的部分", "Written by the model").to_string()),
        (tr("缓存命中率", "Cache hit rate"), tr("输入走缓存的比例", "Input served from cache").to_string()),
    ];
    let mut tiles = [[0.0; 4]; 4];
    for (i, (label, sub)) in labels.iter().enumerate() {
        let x = (m + i as f64 * (tw + gap)).round();
        cv.card(t, x, y, tw, 84.0);
        cv.text(x + 14.0, y + 17.0, label, 12.0, false, t.ink2, Al::L);
        cv.text(x + 14.0, y + 68.0, sub, 12.0, false, t.ink2, Al::L);
        tiles[i] = [x + 14.0, y + 26.0, tw - 20.0, 32.0];
    }
    y += 84.0 + gap;

    // 主图吃掉剩下的高度；需要的高度按主图最矮时算，否则画布会把自己越撑越高
    const CHART: (f64, f64) = (270.0, 560.0);
    let th = 46.0 + v.series.len().max(1) as f64 * ROW + 6.0;
    let rest = y + gap + th + 32.0;
    let ch = (h - rest).clamp(CHART.0, CHART.1).floor();
    cv.card(t, m, y, iw, ch);
    let mut x = m + 16.0;
    let mut back = None;
    if let Some(p) = app.path.last() {
        let bw = cv.width(tr("‹ 返回", "‹ Back"), 12.0, true) + 20.0;
        cv.round(x - 4.0, y + 9.0, bw, 25.0, 6.0, t.grid, 1.0);
        cv.text(x - 4.0 + bw / 2.0, y + 21.5, tr("‹ 返回", "‹ Back"), 12.0, true, t.ink, Al::C);
        back = Some([x - 4.0, y + 9.0, bw, 25.0]);
        x += bw + 6.0;
        x += cv.text(x, y + 21.0, &p.2, 14.0, true, t.ink, Al::L) + 10.0;
    }
    let what = if money { tr("金额", " cost") } else { tr(" token", " tokens") };
    let title = match KINDS[app.kind] {
        Kind::Bars | Kind::River => format!("{}{what}", v.unit),
        Kind::Calendar => format!("{}{what}", tr("每天", "Daily")),
        Kind::Clock => crate::trf!("什么时候用得多 · {}", "When it is used · {}", what.trim()),
        Kind::Flow => if en() { format!("Where the {} go{}: model → type", what.trim(), if money { "es" } else { "" }) } else { format!("{}流向：型号 → 种类", what.trim()) },
    };
    x += cv.text(x, y + 21.0, &title, 14.0, true, t.ink, Al::L);
    if matches!(KINDS[app.kind], Kind::Bars | Kind::River) {
        // 放不下时从金额小的型号开始省，下面的表里都有
        let mut lx = w - m - 16.0;
        let mut room = lx - x - 20.0;
        let fit = v.series.iter().take_while(|s| {
            room -= cv.width(&s.name, 12.0, false) + 32.0;
            room >= -16.0
        });
        let fit = fit.count();
        for s in v.series[..fit].iter().rev() {
            let tw = cv.width(&s.name, 12.0, false);
            cv.text(lx, y + 21.0, &s.name, 12.0, false, t.ink2, Al::R);
            cv.round(lx - tw - 16.0, y + 16.0, 10.0, 10.0, 3.0, t.tint(s.tint), 1.0);
            lx -= tw + 32.0;
        }
    }
    let stage = [m + 2.0, y + 40.0, iw - 4.0, ch - 42.0];
    y += ch + gap;

    // 型号明细，数字下面是每百万 token 的单价
    cv.card(t, m, y, iw, th);
    cv.text(m + 16.0, y + 20.0, tr("模型", "Model"), 12.0, false, t.ink2, Al::L);
    let [c1, c2, c3, c4] = types();
    let cols = [c1, c2, c3, c4, tr("合计", "Total"), tr("金额", "Cost")];
    let (c0, share_w) = (m + 16.0 + 100.0, SHARE + 48.0);
    // 缓存写入有两个单价，列宽一些
    let part = [0.9, 1.0, 1.3, 1.0, 1.0, 1.0];
    let cw = (m + iw - 16.0 - share_w - 18.0 - c0) / part.iter().sum::<f64>();
    let right: [f64; 6] = std::array::from_fn(|i| c0 + part[..=i].iter().sum::<f64>() * cw);
    for (i, s) in cols.iter().enumerate() {
        cv.text(right[i], y + 20.0, s, 12.0, false, t.ink2, Al::R);
    }
    let sx = (m + iw - 16.0 - share_w).round();
    cv.text(sx, y + 20.0, if money { tr("金额占比", "Share of cost") } else { tr("token 占比", "Share of tokens") }, 12.0, false, t.ink2, Al::L);
    cv.hline(m + 16.0, m + iw - 16.0, y + 37.0, t.grid);
    let mut share = Vec::new();
    for (i, s) in v.series.iter().enumerate() {
        let ry = y + 58.0 + i as f64 * ROW;
        let rgb = t.tint(s.tint);
        cv.round(m + 16.0, ry - 5.0, 10.0, 10.0, 3.0, rgb, 1.0);
        let tier = price::tier(&s.name);
        let two = tier.is_some();
        cv.text(m + 32.0, if two { ry - 7.0 } else { ry }, &cv.fit(&s.name, 12.0, true, 84.0), 12.0, true, t.ink, Al::L);
        if two {
            cv.text(m + 32.0, ry + 8.0, &crate::trf!("≤{} token 价", "Up to {} tokens", view::axis(tier.unwrap_or(0) as f64, false)), 11.0, false, t.ink2, Al::L);
        }
        let vals = [
            view::tok(s.t[0] as f64),
            view::tok(s.t[1] as f64),
            view::tok((s.t[2] + s.t[3]) as f64),
            view::tok(s.t[4] as f64),
            view::tok(s.val.tok as f64),
            format!("{}{}", if s.exact { "" } else { "≈" }, view::usd(s.val.usd)),
        ];
        for (j, x) in vals.iter().enumerate() {
            let y = if j < 4 && s.price.is_some() { ry - 7.0 } else { ry };
            cv.text(right[j], y, x, 12.0, j >= 4, t.ink, Al::R);
        }
        if let Some(p) = s.price {
            let u = p.map(price::unit);
            let unit = [u[0].clone(), u[1].clone(), if p[2] > 0.0 { format!("{} / {}", u[2], u[3]) } else { "—".into() }, u[4].clone()];
            for (j, x) in unit.iter().enumerate() {
                cv.text(right[j], ry + 8.0, x, 11.0, false, t.ink2, Al::R);
            }
        }
        let all = v.total.get(money);
        let f = if all > 0.0 { s.val.get(money) / all } else { 0.0 };
        cv.round(sx, ry - 3.0, SHARE, 6.0, 3.0, t.grid, 1.0);
        share.push((s.name.clone(), rgb, f, sx, ry - 3.0));
        let p = if f > 0.0 && f < 0.001 { "<0.1%".into() } else { format!("{:.1}%", f * 100.0) };
        cv.text(sx + share_w, ry, &p, 12.0, false, t.ink, Al::R);
    }
    y += th;

    // 页脚：窄窗口放得下几句写几句
    let mut say = vec![
        tr("小字是每百万 token 的 API 标价（缓存写入分短、长两档）。", "Small print: API list price per million tokens (cache writes: short / long).").to_string(),
        tr("订阅账户不按这个数扣钱。", " Subscriptions are not billed this way.").into(),
        tr("点柱子或日历格子看细节。", " Click a bar or a day for details.").into(),
        crate::trf!("历史从 {} 起。", " History since {}.", view::date(v.first_day)),
        crate::trf!("价格表 {}。", " Prices as of {}.", price::AS_OF),
    ];
    if v.series.iter().any(|s| !s.exact) {
        say.insert(0, tr("≈：没有这个型号的标价，按同系列估。", "≈: no list price for this model, estimated from its family. ").into());
    }
    if let Some(e) = &app.err {
        say = vec![crate::trf!("更新失败：{}", "Update failed: {}", e)];
    }
    let mut foot = String::new();
    for s in say {
        let next = format!("{foot}{s}");
        if !foot.is_empty() && cv.width(&next, 12.0, false) > iw {
            break;
        }
        foot = next;
    }
    cv.text(m, y + 17.0, &foot, 12.0, false, t.ink2, Al::L);

    let sc = Scene { size: [0.0; 3], base: Layer::new(1.0, 1.0, 1.0, false), segs, back, tiles, says, share, need: rest + CHART.0 };
    (sc, stage)
}

// ---------- 窗口 ----------

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static W: RefCell<[P; 3]> = const { RefCell::new([null_mut(); 3]) }; // 画布、标题栏、窗口
    static EARLY: Cell<Option<std::thread::JoinHandle<Result<Saved, String>>>> = const { Cell::new(None) };
}
/// 上次查新增的时刻
static LAST: AtomicU64 = AtomicU64::new(0);
static RESULT: Mutex<Option<Result<Db, String>>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(a.borrow_mut().get_or_insert_with(App::new)))
}
/// 窗口还在。关窗后工作线程的通知和定时器仍可能晚到一步，用到控件前都要先问
fn open() -> bool {
    W.with(|w| !w.borrow()[2].is_null())
}
unsafe extern "C" fn on_destroy(_: P, _: P) {
    W.with(|w| *w.borrow_mut() = [null_mut(); 3]);
    crate::bar::forget();
}
fn redraw() {
    let a = W.with(|w| w.borrow()[0]);
    if !a.is_null() {
        unsafe { gtk_widget_queue_draw(a) }
    }
}

fn spoil(area: P, rects: &[Box4]) {
    for [x, y, w, h] in rects {
        let (x0, y0) = (x.floor(), y.floor());
        unsafe { gtk_widget_queue_draw_area(area, x0 as c_int, y0 as c_int, ((x + w).ceil() - x0) as c_int, ((y + h).ceil() - y0) as c_int) };
    }
}

/// 只重画高亮和提示框动过的地方
fn hover(h: Hov) {
    let mut rects = Vec::new();
    if with(|a| a.hover(h).then(|| a.spoil(false, &mut rects)).is_some()) {
        spoil(W.with(|w| w.borrow()[0]), &rects);
        play();
    }
}

/// 按屏幕刷新逐帧画，动完就停；没有动画时一帧都不画
fn play() {
    static ON: AtomicBool = AtomicBool::new(false);
    unsafe extern "C" fn frame(area: P, clock: P, _: P) -> c_int {
        let now = gdk_frame_clock_get_frame_time(clock);
        let (more, rects) = with(|a| {
            let mut r = Vec::with_capacity(16);
            a.step(now, &mut r);
            (a.moving(), r)
        });
        spoil(area, &rects);
        ON.store(more, Relaxed);
        more as c_int
    }
    if with(|a| a.moving()) && !ON.swap(true, Relaxed) {
        let area = W.with(|w| w.borrow()[0]);
        // SAFETY: 界面线程；area 与窗口同寿命，回调随它一起移除。
        unsafe { gtk_widget_add_tick_callback(area, frame, null_mut(), None) };
    }
}

fn start_refresh(saved: Option<Saved>) {
    if BUSY.swap(true, Relaxed) {
        return;
    }
    LAST.store(now(), Relaxed);
    std::thread::spawn(|| {
        let r = crate::refresh(saved);
        *RESULT.lock().unwrap() = Some(r);
        // SAFETY: g_idle_add_full 可以在任何线程调用；done 在界面线程里跑。优先级 0，不等空闲。
        unsafe { g_idle_add_full(0, done, null_mut(), None) };
        scan::trim();
    });
}

/// 第一次扫描可能要几十秒：还没有数据可画时更新进度
unsafe extern "C" fn progress(_: P) -> c_int {
    let wait = open() && with(|a| a.view.is_none() && a.err.is_none());
    if wait {
        redraw();
    }
    wait as c_int
}

unsafe extern "C" fn done(_: P) -> c_int {
    let Some(r) = RESULT.lock().unwrap().take() else { return 0 };
    BUSY.store(false, Relaxed); // 取走结果的一方才放行下一次，两次更新不会互相覆盖
    if !open() {
        return 0;
    }
    let sub = with(|a| {
        let first = a.view.is_none();
        let mut fresh = first;
        let s = (now() as i64 + a.off).rem_euclid(86_400);
        let clock = format!("{:02}:{:02}", s / 3600, s / 60 % 60);
        let old = a.err.take();
        match r {
            Ok(db) => {
                fresh |= a.db.as_ref().is_none_or(|o| o.rows != db.rows);
                a.db = Some(db);
                a.asof = clock;
            }
            Err(e) => a.err = Some(e),
        }
        let sub = a.subtitle();
        // 每分钟的自动更新：没有新用量、也没跨小时就不重算、不动；页脚的出错说明变了也要重排
        if fresh || a.err != old || a.hour != now() as i64 / 3600 {
            if !first && a.err == old && a.moving() {
                a.later = true;
            } else {
                a.rebuild();
                a.change(if first { Why::First } else { Why::Live });
            }
        }
        sub
    });
    gtk_header_bar_set_subtitle(W.with(|w| w.borrow()[1]), c(&sub).as_ptr());
    redraw();
    play();
    0
}

/// 在前台时每分钟看一次新增；离开前台定时器就停，回来再开
unsafe extern "C" fn tick(_: P) -> c_int {
    let on = open() && gtk_window_is_active(W.with(|w| w.borrow()[2])) != 0;
    if on {
        start_refresh(None);
    }
    TICKING.store(on, Relaxed);
    on as c_int
}
static TICKING: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn on_focus(_: P, _: P, _: P) -> c_int {
    if now().saturating_sub(LAST.load(Relaxed)) > 20 {
        start_refresh(None);
    }
    if !TICKING.swap(true, Relaxed) {
        g_timeout_add(60_000, tick, null_mut());
    }
    0
}

/// 离开前台：变形用的大块缓冲先还给系统，回来第一次切换时再申请
unsafe extern "C" fn on_blur(_: P, _: P, _: P) -> c_int {
    with(|a| {
        if !a.moving() {
            a.morph = Morph::default();
            a.spare = [None, None];
        }
    });
    scan::trim();
    0
}

unsafe extern "C" fn on_draw(area: P, cr: P, _: P) -> c_int {
    let (w, h) = (gtk_widget_get_allocated_width(area) as f64, gtk_widget_get_allocated_height(area) as f64);
    let mut e = [0.0; 4];
    cairo_clip_extents(cr, &mut e[0], &mut e[1], &mut e[2], &mut e[3]);
    let clip = [e[0], e[1], e[2] - e[0], e[3] - e[1]];
    let need = with(|a| {
        a.prepare(cr, w, h, gtk_widget_get_scale_factor(area) as f64);
        match (&a.scene, &a.texts) {
            (Some(sc), _) => {
                paint(cr, a, clip);
                sc.need
            }
            (None, Some(x)) => {
                waiting(&Canvas::new(cr, x), a.theme(), a.err.as_deref(), w, h);
                560.0
            }
            _ => 560.0,
        }
    });
    // 高度变了才改，避免反复布局
    thread_local!(static NEED: RefCell<i32> = const { RefCell::new(0) });
    let need = need as i32;
    if NEED.with(|n| n.replace(need)) != need {
        gtk_widget_set_size_request(area, MIN_W, need);
    }
    play(); // 换主题、出错重排也会留下没播的动画
    0
}

/// 启动时读一次，之后只在系统设置变化时再读
unsafe extern "C" fn on_settings(set: P, _: P, _: P) {
    let (mut theme, mut font, mut dark, mut motion): (*mut c_char, *mut c_char, c_int, c_int) = (null_mut(), null_mut(), 0, 1);
    g_object_get(set, c"gtk-theme-name".as_ptr(), &mut theme, c"gtk-font-name".as_ptr(), &mut font,
        c"gtk-application-prefer-dark-theme".as_ptr(), &mut dark, c"gtk-enable-animations".as_ptr(), &mut motion, null::<c_char>());
    with(|a| {
        a.motion = motion != 0;
        a.texts = None;
        a.scene = None;
        if !theme.is_null() {
            a.dark = dark != 0 || CStr::from_ptr(theme).to_string_lossy().to_lowercase().contains("dark");
        }
        if !font.is_null() {
            a.font = CStr::from_ptr(font).to_owned();
        }
    });
    g_free(theme.cast());
    g_free(font.cast());
    redraw();
}

unsafe extern "C" fn on_motion(area: P, ev: P, _: P) -> c_int {
    thread_local!(static HAND: Cell<bool> = const { Cell::new(false) });
    let (mut x, mut y) = (0.0, 0.0);
    gdk_event_get_coords(ev, &mut x, &mut y);
    let (hand, h) = with(|a| {
        let h = a.at(x, y);
        (a.hit(x, y).is_some() || a.deeper(h).is_some(), h)
    });
    if HAND.replace(hand) != hand {
        let cur = gdk_cursor_new_from_name(gdk_display_get_default(), if hand { c"pointer" } else { c"default" }.as_ptr());
        gdk_window_set_cursor(gtk_widget_get_window(area), cur);
        if !cur.is_null() {
            g_object_unref(cur);
        }
    }
    hover(h); // 还在同一根柱子上就什么都不画
    0
}
unsafe extern "C" fn on_leave(_: P, _: P, _: P) -> c_int {
    hover(Hov::None);
    0
}
unsafe extern "C" fn on_press(_: P, ev: P, _: P) -> c_int {
    let (mut b, mut x, mut y): (c_uint, f64, f64) = (0, 0.0, 0.0);
    gdk_event_get_button(ev, &mut b);
    gdk_event_get_coords(ev, &mut x, &mut y);
    // 左键点按钮或钻进去；右键、侧键返回
    let go = with(|a| match b {
        1 => match a.hit(x, y) {
            Some(h) => a.act(h),
            None => a.dive(x, y),
        },
        3 | 8 => a.act(Act::Back),
        _ => false,
    });
    if go {
        redraw();
        play();
    }
    0
}
const MIN_W: c_int = 780;
fn size_file() -> std::path::PathBuf {
    crate::db_path().with_file_name("window")
}
unsafe extern "C" fn on_close(win: P, _: P, _: P) -> c_int {
    let (mut w, mut h) = (0, 0);
    gtk_window_get_size(win, &mut w, &mut h);
    let _ = std::fs::write(size_file(), format!("{w} {h}\n"));
    0
}

/// 1–5 换图，Esc 或退格返回
unsafe extern "C" fn on_key(_: P, ev: P, _: P) -> c_int {
    let mut k: c_uint = 0;
    gdk_event_get_keyval(ev, &mut k);
    let act = match k {
        0x31..=0x35 => Act::Kind((k - 0x31) as usize),
        0xff1b | 0xff08 => Act::Back,
        _ => return 0,
    };
    if with(|a| a.act(act)) {
        redraw();
        play();
    }
    1
}

fn name() -> &'static str {
    tr("Claude 用量", "Claude Usage")
}
thread_local!(static BUTTONS: Cell<[P; 3]> = const { Cell::new([null_mut(); 3]) });
/// 标题栏上的字，换语言时重写一遍
unsafe fn say(win: P, bar: P) {
    let [btn, word, hole] = BUTTONS.get();
    if !hole.is_null() {
        gtk_button_set_label(hole, c(tr("黑洞", "Black hole")).as_ptr());
        gtk_widget_set_tooltip_text(hole, c(tr("打开或收起桌面上的黑洞", "Show or hide the black hole on your desktop")).as_ptr());
    }
    gtk_window_set_title(win, c(name()).as_ptr());
    gtk_header_bar_set_title(bar, c(name()).as_ptr());
    gtk_widget_set_tooltip_text(btn, c(tr("立即更新", "Update now")).as_ptr());
    gtk_button_set_label(word, c(tr("EN", "中")).as_ptr());
    gtk_widget_set_tooltip_text(word, c(tr("Switch to English", "切换到中文")).as_ptr());
}
unsafe extern "C" fn on_lang(_: P, _: P) {
    lang::toggle();
    let [_, bar, win] = W.with(|w| *w.borrow());
    say(win, bar);
    let sub = with(|a| {
        a.rebuild();
        a.change(Why::Kind);
        a.subtitle()
    });
    gtk_header_bar_set_subtitle(bar, c(&sub).as_ptr());
    redraw();
    play();
}

unsafe extern "C" fn on_hole(_: P, _: P) {
    if let Err(e) = crate::float::toggle() {
        eprintln!("{e}");
    }
}
unsafe extern "C" fn on_reload(_: P, _: P) {
    start_refresh(None);
}

pub unsafe fn connect(o: P, sig: &CStr, f: *const ()) {
    connect_with(o, sig, f, null_mut());
}
pub unsafe fn connect_with(o: P, sig: &CStr, f: *const (), data: P) {
    // SAFETY: 回调签名与各信号一致；GObject 按 C 调用约定转发参数。
    let f: unsafe extern "C" fn() = std::mem::transmute(f);
    g_signal_connect_data(o, sig.as_ptr(), Some(f), data, None, 0);
}

unsafe extern "C" fn on_activate(app: P, _: P) {
    let old = gtk_application_get_active_window(app);
    if !old.is_null() {
        gtk_window_present(old); // 已经开着就切过去，不开第二个
        return;
    }
    let win = gtk_application_window_new(app);
    // 不设窗口图标：桌面按 prgname 对应 .desktop 里的图标，设了只会多解一遍 SVG
    // 上次关窗时的大小
    let old = std::fs::read_to_string(size_file()).unwrap_or_default();
    let mut it = old.split_whitespace().filter_map(|v| v.parse::<c_int>().ok());
    let (ww, wh) = (it.next().unwrap_or(1000), it.next().unwrap_or(800));
    gtk_window_set_default_size(win, ww.clamp(MIN_W, 4000), wh.clamp(400, 3000));
    connect(win, c"delete-event", on_close as *const ());
    connect(win, c"destroy", on_destroy as *const ());
    connect(win, c"key-press-event", on_key as *const ());
    let bar = gtk_header_bar_new();
    gtk_header_bar_set_subtitle(bar, c(tr("正在读取…", "Reading…")).as_ptr());
    crate::bar::controls(bar);
    let btn = crate::bar::button(crate::bar::REFRESH, c"image-button");
    let word = gtk_button_new_with_label(c"".as_ptr());
    connect(word, c"clicked", on_lang as *const ());
    // 没有 X11 兼容层就开不了悬浮窗，不放这个按钮
    let hole = if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
        let b = gtk_button_new_with_label(c"".as_ptr());
        connect(b, c"clicked", on_hole as *const ());
        b
    } else {
        null_mut()
    };
    BUTTONS.set([btn, word, hole]);
    connect(btn, c"clicked", on_reload as *const ());
    gtk_header_bar_pack_end(bar, btn);
    gtk_header_bar_pack_end(bar, word);
    if !hole.is_null() {
        gtk_header_bar_pack_end(bar, hole);
    }
    say(win, bar);
    gtk_window_set_titlebar(win, bar);

    let area = gtk_drawing_area_new();
    // 指针移动 | 按下 | 离开
    gtk_widget_add_events(area, 1 << 2 | 1 << 8 | 1 << 13);
    gtk_widget_set_size_request(area, MIN_W, 560);
    connect(area, c"draw", on_draw as *const ());
    connect(area, c"motion-notify-event", on_motion as *const ());
    connect(area, c"leave-notify-event", on_leave as *const ());
    connect(area, c"button-press-event", on_press as *const ());
    let sw = gtk_scrolled_window_new(null_mut(), null_mut());
    gtk_scrolled_window_set_policy(sw, 2, 1); // 横向不滚，纵向需要时滚
    gtk_container_add(sw, area);
    gtk_container_add(win, sw);
    connect(win, c"focus-in-event", on_focus as *const ());
    connect(win, c"focus-out-event", on_blur as *const ());
    W.with(|w| *w.borrow_mut() = [area, bar, win]);
    let set = gtk_settings_get_default();
    for sig in [c"notify::gtk-theme-name", c"notify::gtk-font-name", c"notify::gtk-application-prefer-dark-theme", c"notify::gtk-enable-animations"] {
        connect(set, sig, on_settings as *const ());
    }
    on_settings(set, null_mut(), null_mut());
    // 存档这时早已读好：第一帧就画上次的数字，新增扫完再更新
    let saved = EARLY.take().and_then(|h| h.join().ok()?.ok());
    match &saved {
        Some(s) if !s.db.rows.is_empty() => with(|a| {
            let mut db = Db::default();
            (db.models, db.rows) = (s.db.models.clone(), s.db.rows.clone());
            a.db = Some(db);
            a.asof = tr("上次", "last time").into();
            a.rebuild();
            a.change(Why::First);
        }),
        _ => _ = g_timeout_add(100, progress, null_mut()),
    }
    start_refresh(saved);
    gtk_widget_show_all(win);
    play();
}

/// GIO 会把系统里的扩展模块（代理、TLS、网络文件系统）连同几十个依赖库一起载入；
/// 这里只用得到 dconf（系统主题和字体存在里面），单独载入它，其余跳过。
pub fn only_dconf() {
    let dirs = ["/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib"];
    let Some(so) = dirs.iter().map(|d| format!("{d}/gio/modules/libdconfsettings.so")).find(|p| std::path::Path::new(p).exists()) else {
        return; // 位置不认识就照常全部载入
    };
    std::env::set_var("GIO_MODULE_DIR", "/nonexistent");
    // SAFETY: 主线程，还没有别的线程；模块对象按 GTypeModule 的要求一直不释放。
    unsafe {
        g_io_extension_point_register(c"gsettings-backend".as_ptr());
        g_type_module_use(g_io_module_new(c(&so).as_ptr()));
    }
}

pub fn run() {
    // 图是用 cairo 画的，用不到 OpenGL；不关的话 GTK 在 X11 下会加载整套显卡驱动（多占约 65 MB）。
    // 画布对读屏软件也没有内容，辅助功能的桥一并不加载。此时还没有别的线程。
    std::env::set_var("GDK_GL", "disable");
    std::env::set_var("NO_AT_BRIDGE", "1");
    only_dconf();
    // 读存档和 GTK 初始化同时进行
    EARLY.set(std::thread::Builder::new().spawn(crate::load).ok());
    // SAFETY: 全部在主线程；字符串字面量都以 0 结尾。
    unsafe {
        g_set_prgname(c"claude-usage".as_ptr());
        g_set_application_name(c(name()).as_ptr());
        let app = gtk_application_new(c"local.ClaudeUsage".as_ptr(), 0);
        connect(app, c"activate", on_activate as *const ());
        g_application_run(app, 0, null_mut());
        g_object_unref(app);
    }
}

fn offscreen(range: usize, kind: usize, dark: bool, money: bool) -> Result<App, String> {
    let mut app = App::new();
    app.db = Some(crate::refresh(None)?);
    (app.range, app.kind, app.dark, app.money) = (range.min(3), kind.min(4), dark, money);
    app.font = c"Ubuntu Sans 11".to_owned();
    app.rebuild();
    Ok(app)
}

/// 不开窗口，直接画一张图：
/// --png 文件 宽 高 范围(0-3) 图(0-4) dark|light token|usd [鼠标x 鼠标y | from=图 秒]
pub fn png(a: &[String]) -> Result<(), String> {
    let n = |i: usize, d: f64| a.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let is = |i: usize, v: &str| a.get(i).is_some_and(|s| s == v);
    let (w, h, kind) = (n(1, 1000.0), n(2, 753.0), n(4, 0.0) as usize);
    let from: Option<usize> = a.get(7).and_then(|s| s.strip_prefix("from=")).and_then(|s| s.parse().ok());
    let mut app = offscreen(n(3, 2.0) as usize, from.unwrap_or(kind), is(5, "dark"), is(6, "usd"))?;
    // 末尾可加 tool=1（Claude）或 tool=2（Codex）
    let mut a = a.to_vec();
    if let Some(k) = a.last().and_then(|s| s.strip_prefix("tool=")?.parse::<usize>().ok()) {
        a.pop();
        app.tool = k.min(2);
        app.rebuild();
    }
    let img = Layer::new(w, h, 1.0, true);
    let mut r = Vec::new();
    img.draw(|cr| {
        app.prepare(cr, w, h, 1.0);
        let settle = |app: &mut App, r: &mut Vec<Box4>| {
            app.step(1, r);
            app.step(60_000_000, r);
        };
        settle(&mut app, &mut r);
        if from.is_some() {
            if from == Some(kind) {
                app.act(Act::Money(!app.money));
            }
            app.act(Act::Kind(kind));
            app.prepare(cr, w, h, 1.0);
            let end = (n(8, 0.5) * 1e6) as i64;
            app.step(1, &mut r);
            let mut at = 1;
            while at < end {
                at += 6944;
                app.step(at, &mut r);
            }
        } else if a.len() > 8 {
            app.hover(app.at(n(7, 0.0), n(8, 0.0)));
        }
        paint(cr, &app, [0.0, 0.0, w, h]);
    });
    println!("内容高度 {}", app.scene.as_ref().map_or(0.0, |s| s.need));
    // SAFETY: 图和路径都有效。
    let r = unsafe { cairo_surface_write_to_png(img.surf, c(&a[0]).as_ptr()) };
    if r == 0 { Ok(()) } else { Err(format!("写图片失败：{r}")) }
}

/// 量每帧的时间：--bench 宽 高 倍率。和真窗口一样按 144 Hz 走、只画变动的区域。
pub fn bench(a: &[String]) -> Result<(), String> {
    let n = |i: usize, d: f64| a.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let (w, h, k) = (n(0, 1000.0), n(1, 753.0), n(2, 1.0));
    let mut app = offscreen(3, 0, true, false)?;
    let img = Layer::new(w, h, k, true);
    let mut ms = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut now = 1i64;
    let mut one = |app: &mut App, kind: usize| {
        now += 6944;
        let t = std::time::Instant::now();
        img.draw(|cr| {
            let mut r = Vec::with_capacity(16);
            if kind == 0 {
                app.prepare(cr, w, h, k);
                r.push([0.0, 0.0, w, h]);
            } else {
                app.step(now, &mut r);
            }
            if r.is_empty() {
                return;
            }
            let b = r.iter().fold([f64::MAX, f64::MAX, 0.0, 0.0], |b: Box4, r| {
                [b[0].min(r[0]), b[1].min(r[1]), b[2].max(r[0] + r[2]), b[3].max(r[1] + r[3])]
            });
            for r in &r {
                unsafe { cairo_rectangle(cr, r[0].floor(), r[1].floor(), r[2].ceil(), r[3].ceil()) };
            }
            unsafe { cairo_clip(cr) };
            paint(cr, app, [b[0], b[1], b[2] - b[0], b[3] - b[1]]);
        });
        ms[kind].push(t.elapsed().as_secs_f64() * 1e3);
    };
    one(&mut app, 0);
    for i in 0..40 {
        while app.moving() {
            let kind = if app.due.is_some() { 3 } else { 1 };
            one(&mut app, kind);
        }
        for j in 0..4 {
            app.hover(Hov::Col((i * 5 + j) % 30));
            while app.moving() {
                one(&mut app, 2);
            }
        }
        app.act(if i % 5 == 4 { Act::Money(!app.money) } else { Act::Kind((app.kind + 1) % 5) });
        one(&mut app, 0);
    }
    for (name, v) in ["第一帧（排版）", "变形动画", "悬停滑动", "第二帧（起飞）"].iter().zip(&mut ms) {
        if v.is_empty() {
            continue;
        }
        v.sort_by(f64::total_cmp);
        println!("{w}x{h}@{k} {name}：中位 {:.3} ms，95% {:.3} ms，最慢 {:.3} ms（{} 帧）", v[v.len() / 2], v[v.len() * 95 / 100], v[v.len() - 1], v.len());
    }
    Ok(())
}

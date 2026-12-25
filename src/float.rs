//! 悬浮窗的外壳：透明窗口、拖动、菜单、悬停提示、底下一行数字，以及什么时候画、什么时候彻底停。
//! 画面由 hole.rs 画，数据由 live.rs 给。窗口走 X11 兼容层：Wayland 原生窗口不能自己定位和置顶。
//!
//! 画帧的规矩：没有常驻的帧回调和定时器。要动时定一次闹钟，画完这一帧、确实还要动才定下一次；
//! 闹钟在合成器真的让我们画过之后才定，所以被挡住、息屏时自然停下。都停稳了就一个定时器也不留。

use crate::day::{Session, NONE};
use crate::ffi::*;
use crate::gfx::*;
use crate::hole::{Hole, Pick, Planet};
use crate::lang::tr;
use crate::live::{Batch, Live};
use crate::look::{self, Look};
use crate::ui::{connect, connect_with};
use crate::view;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};

type FdFn = unsafe extern "C" fn(c_int, c_int, P) -> c_int;
extern "C" {
    fn gtk_init_check(a: P, b: P) -> c_int;
    fn gtk_main();
    fn gtk_main_quit();
    fn g_unix_fd_add(fd: c_int, cond: c_int, f: FdFn, d: P) -> c_uint;
    fn g_unix_signal_add(sig: c_int, f: unsafe extern "C" fn(P) -> c_int, d: P) -> c_uint;
    fn g_source_remove(id: c_uint) -> c_int;
    fn g_bus_get_sync(kind: c_int, cancel: P, err: P) -> P;
    fn g_dbus_connection_signal_subscribe(c: P, sender: *const c_char, iface: *const c_char, member: *const c_char, path: *const c_char, arg0: *const c_char, flags: c_int, f: unsafe extern "C" fn(P, P, P, P, P, P, P), d: P, free: Cb) -> c_uint;
    fn g_variant_get(v: P, fmt: *const c_char, ...);
    fn gtk_window_new(t: c_int) -> P;
    fn gtk_window_set_keep_above(w: P, v: c_int);
    fn gtk_window_stick(w: P);
    fn gtk_window_set_decorated(w: P, v: c_int);
    fn gtk_window_set_resizable(w: P, v: c_int);
    fn gtk_window_set_skip_taskbar_hint(w: P, v: c_int);
    fn gtk_window_set_skip_pager_hint(w: P, v: c_int);
    fn gtk_window_set_accept_focus(w: P, v: c_int);
    fn gtk_window_set_focus_on_map(w: P, v: c_int);
    fn gtk_window_set_type_hint(w: P, v: c_int);
    fn gtk_window_move(w: P, x: c_int, y: c_int);
    fn gtk_window_get_position(w: P, x: *mut c_int, y: *mut c_int);
    fn gtk_window_resize(w: P, x: c_int, y: c_int);
    fn gtk_widget_hide(w: P);
    fn gtk_window_begin_move_drag(w: P, b: c_int, x: c_int, y: c_int, t: c_uint);
    fn gtk_widget_set_app_paintable(w: P, v: c_int);
    fn gtk_widget_get_screen(w: P) -> P;
    fn gdk_screen_get_rgba_visual(s: P) -> P;
    fn gtk_widget_set_visual(w: P, v: P);
    fn gtk_widget_input_shape_combine_region(w: P, r: P);
    fn cairo_region_create_rectangles(r: *const [c_int; 4], n: c_int) -> P;
    fn cairo_region_destroy(r: P);
    fn cairo_set_operator(c: P, o: c_int);
    fn gdk_event_get_root_coords(e: P, x: *mut f64, y: *mut f64) -> c_int;
    fn gdk_event_get_time(e: P) -> c_uint;
    fn gdk_event_get_event_type(e: P) -> c_int;
    fn gdk_display_get_n_monitors(d: P) -> c_int;
    fn gdk_display_get_monitor(d: P, i: c_int) -> P;
    fn gdk_display_get_primary_monitor(d: P) -> P;
    fn gdk_display_get_monitor_at_window(d: P, w: P) -> P;
    fn gdk_monitor_get_workarea(m: P, r: *mut [c_int; 4]);
    fn gdk_monitor_get_refresh_rate(m: P) -> c_int;
    fn gtk_menu_new() -> P;
    fn gtk_menu_item_new_with_label(s: *const c_char) -> P;
    fn gtk_separator_menu_item_new() -> P;
    fn gtk_menu_shell_append(m: P, i: P);
    fn gtk_menu_popup_at_pointer(m: P, e: P);
    fn timerfd_create(clock: c_int, f: c_int) -> c_int;
    fn timerfd_settime(fd: c_int, f: c_int, new: *const [i64; 4], old: P) -> c_int;
    fn read(fd: c_int, b: *mut c_void, n: usize) -> isize;
    fn signal(n: c_int, h: usize) -> usize;
    fn kill(pid: c_int, n: c_int) -> c_int;
}

/// 中号时画面和底下一栏的大小
const W: f64 = 960.0;
const H: f64 = 300.0;
const FOOT: f64 = 54.0;
const SIZES: [f64; 3] = [0.7, 1.0, 1.35];
/// 数字滚一次多少秒
const ROLL: f64 = 0.7;
/// 有会话在跑时，底下的速率隔这么久重算一次
const RETITLE: Duration = Duration::from_secs(3);
/// 在回答、但还没量到过速率时，带子按这么快动
const GUESS: f32 = 100.0;
/// 不透明度超过这个才算有内容
const SOLID: u32 = 40;
/// 输入区域的格子边长；动着的时候隔这么久才重算一次
const CELL: f64 = 8.0;
const SHAPE_EVERY: Duration = Duration::from_secs(2);
/// 处理完一批日志后歇这么久再看，一直有写入但没有新用量就越歇越长
const GAP: (u32, u32) = (250, 1000);

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Hover {
    #[default]
    No,
    Item(usize),
    /// 子代理的编号
    Planet(u64),
    Past(usize),
}

#[derive(Default)]
struct Stats {
    on: bool,
    t0: Option<Instant>,
    /// 为什么醒：次数
    why: BTreeMap<&'static str, u64>,
    /// 这一阵：帧数、引擎和绘制的总耗时与最长一次（毫秒）、开始时间
    frames: u64,
    engine: (f64, f64),
    paint: (f64, f64, u64),
    since: Option<Instant>,
    all: u64,
    ctxt: u64,
}
impl Stats {
    fn woke(&mut self, why: &'static str) {
        if self.on {
            *self.why.entry(why).or_default() += 1;
        }
    }
    fn say(&mut self, head: &str) {
        if !self.on {
            return;
        }
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let ctxt = s.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:")?.trim().parse().ok()).unwrap_or(0);
        let secs = self.since.map_or(0.0, |t| t.elapsed().as_secs_f64());
        let (n, p) = (self.frames.max(1) as f64, self.paint.2.max(1) as f64);
        eprintln!(
            "[{:8.2}s] {head}：{} 帧 / {secs:.2}s（{:.1} fps），引擎 {:.2}/{:.2} ms，绘制 {} 次 {:.2}/{:.2} ms（平均/最长），主线程切换 {}，唤醒 {:?}",
            self.t0.map_or(0.0, |t| t.elapsed().as_secs_f64()),
            self.frames,
            if secs > 0.0 { self.frames as f64 / secs } else { 0.0 },
            self.engine.0 / n,
            self.engine.1,
            self.paint.2,
            self.paint.0 / p,
            self.paint.1,
            ctxt - self.ctxt,
            self.why
        );
        self.ctxt = ctxt;
        self.all += self.frames;
        (self.frames, self.engine, self.paint, self.since) = (0, (0.0, 0.0), (0.0, 0.0, 0), None);
        self.why.clear();
    }
}

/// 滚动的一行字
#[derive(Default)]
struct Roll {
    old: String,
    new: String,
    /// 0→1，1 是停着
    p: f64,
    /// 滚的时候又变了：滚完再滚到这个
    next: String,
}
impl Roll {
    fn to(&mut self, s: String) -> bool {
        if s == self.next {
            return false;
        }
        self.next = s;
        if self.p >= 1.0 || self.new.is_empty() {
            self.turn();
        }
        true
    }
    fn turn(&mut self) {
        self.old = std::mem::replace(&mut self.new, self.next.clone());
        self.p = if self.old.is_empty() { 1.0 } else { 0.0 };
    }
    fn step(&mut self, dt: f64) -> bool {
        if self.p >= 1.0 {
            return false;
        }
        self.p = (self.p + dt / ROLL).min(1.0);
        if self.p >= 1.0 && self.new != self.next {
            self.turn();
        }
        true
    }
}

#[derive(Default)]
struct F {
    win: usize,
    live: Option<Live>,
    hole: Option<Hole>,
    look: Look,
    /// 引擎的像素、底下一栏、悬停提示
    scene: Option<Layer>,
    foot: Option<Layer>,
    tip: Option<Layer>,
    tip_win: usize,
    /// 正在跑的子代理；谁在流、多快（给引擎的数、写出来的数）；黑洞大小
    planets: Vec<Planet>,
    flow: HashMap<u64, (f32, Option<f32>)>,
    bulk: f32,
    texts: Option<Texts>,
    font: CString,
    /// 大小档、屏幕缩放倍数、锁定
    size: usize,
    scale: f64,
    fixed: bool,
    /// 第几次建引擎；改了大小以后，旧的晚到了不要
    gen: u32,
    speed: f32,
    heat: f32,
    line: Roll,
    meter: Meter,
    titled: Option<Instant>,
    foot_w: f64,
    hover: Hover,
    mouse: (f64, f64),
    press: Option<(f64, f64)>,
    pos: (c_int, c_int),
    /// 帧闹钟
    timer: c_int,
    /// 还要动；闹钟定着；上一帧的时间；两帧至少隔多久
    want: bool,
    armed: bool,
    last: Option<Instant>,
    period: Duration,
    locked: bool,
    hidden: bool,
    spans: Vec<[c_int; 3]>,
    shaped: Option<Instant>,
    /// 日志通知的来源编号、歇多久
    source: c_uint,
    gap: u32,
    expire: Option<(c_uint, i64)>,
    saving: bool,
    loading: bool,
    stats: Stats,
}
thread_local!(static ME: RefCell<F> = RefCell::default());
static LIVE: Mutex<Option<Result<Live, String>>> = Mutex::new(None);
static HOLE: Mutex<Option<(u32, Hole)>> = Mutex::new(None);

fn me<R>(f: impl FnOnce(&mut F) -> R) -> R {
    ME.with(|m| f(&mut m.borrow_mut()))
}

impl F {
    fn k(&self) -> f64 {
        SIZES[self.size]
    }
    /// 画面、整个窗口的大小
    fn dims(&self) -> (f64, f64, f64) {
        let k = self.k();
        ((W * k).round(), (H * k).round(), (H * k).round() + FOOT)
    }
    fn past(&self) -> &[view::Val] {
        self.live.as_ref().map_or(&[], |l| &l.past)
    }
    /// 小星的位置：昨天在最右
    fn star_x(&self, i: usize) -> f64 {
        self.dims().0 / 2.0 + (i as f64 - (self.past().len() as f64 - 1.0) / 2.0) * 22.0
    }

    /// 引擎从头来过：下次 `sync` 全部重新交代一遍
    fn fresh(&mut self) {
        self.look = Look::default();
        self.planets.clear();
        self.flow.clear();
        self.bulk = 0.0;
    }

    /// 重写底下一行。速率随时间落回去，所以有人在跑时隔几秒也要叫一次
    fn title(&mut self) -> bool {
        let Some(live) = &self.live else { return false };
        let total = live.day.total();
        let now = self.stats.t0.map_or(0.0, |t| t.elapsed().as_secs_f64());
        self.titled = Some(Instant::now());
        self.meter.add(now, total.tok);
        let speed = self.meter.rate(now).filter(|_| self.busy());
        self.line.to(headline(total, speed))
    }

    /// 数据变了：重排圈、恒星和行星，换数字。没有变化就什么都不碰，免得引擎白动。
    fn sync(&mut self) -> bool {
        let Some(live) = &self.live else { return false };
        let new = look::look(&live.day);
        let rings = self.look.rings.len() != new.rings.len() || self.look.rings.iter().zip(&new.rings).any(|(a, b)| (a.share, a.rgb, a.joined) != (b.share, b.rgb, b.joined));
        let stars = self.look.stars.len() != new.stars.len() || self.look.stars.iter().zip(&new.stars).any(|(a, b)| (a.id, a.rgb, a.size, a.ring, a.idle) != (b.id, b.rgb, b.size, b.ring, b.idle));
        let around = look::planets(&live.day, live.agents.iter());
        let planets = self.planets.len() != around.len() || self.planets.iter().zip(&around).any(|(a, b)| (a.id, a.star, a.rgb, a.size) != (b.id, b.star, b.rgb, b.size));
        // 谁在流、多快。在流但还没量到过的，带子照常动，只是不写数字
        let mut flow: HashMap<u64, (f32, Option<f32>)> = HashMap::new();
        for id in new.stars.iter().map(|s| s.id).chain(around.iter().map(|p| p.id)) {
            let (on, v) = if new.stars.iter().any(|s| s.id == id && s.idle) { (false, None) } else { live.rate(id) };
            flow.insert(id, (if on { v.unwrap_or(GUESS) } else { 0.0 }, v));
        }
        let total = live.day.total();
        let bulk = look::bulk(total.usd, live.usual());
        let sized = bulk != self.bulk;
        let flows = flow != self.flow;
        let was = std::mem::replace(&mut self.flow, flow);
        (self.look, self.planets, self.bulk) = (new, around, bulk);
        if let Some(h) = &mut self.hole {
            if rings {
                h.set_rings(&self.look.rings);
            }
            if stars || rings {
                h.set_stars(&self.look.stars);
            }
            if planets {
                h.set_planets(&self.planets);
            }
            if sized {
                h.set_size(bulk);
            }
            for (id, v) in self.flow.iter().filter(|(id, v)| was.get(id).map_or(0.0, |w| w.0) != v.0) {
                h.set_rate(*id, v.0);
            }
        }
        let rolled = self.title();
        if self.hover != Hover::No && (rings || rolled || planets || flows) {
            self.point(true);
        }
        rings || stars || planets || sized || flows || rolled
    }

    /// 鼠标指着谁；换了就换高亮和提示
    fn point(&mut self, again: bool) -> bool {
        let (x, y) = self.mouse;
        let h = self.dims().1;
        let new = if x < 0.0 {
            Hover::No
        } else if y >= h {
            (0..self.past().len()).find(|&i| (self.star_x(i) - x).abs() < 11.0 && y > h + 28.0).map_or(Hover::No, Hover::Past)
        } else {
            let hit = self.hole.as_ref().and_then(|o| o.pick((x * self.scale) as f32, (y * self.scale) as f32));
            let item = match hit {
                Some(Pick::Ring(i)) => self.look.item.get(i).copied(),
                Some(Pick::Planet(id)) if self.planets.iter().any(|p| p.id == id) => return self.aim(Hover::Planet(id), again),
                Some(Pick::Star(id)) => self.look.stars.iter().find(|s| s.id == id).and_then(|s| self.look.item.get(s.ring).copied()),
                _ => None,
            };
            item.map_or(Hover::No, Hover::Item)
        };
        self.aim(new, again)
    }

    fn aim(&mut self, new: Hover, again: bool) -> bool {
        if new == self.hover && !again {
            return false;
        }
        self.hover = new;
        let at = match new {
            Hover::Item(i) => self.look.items.get(i).map(|i| i.at),
            // 指着行星：点亮它所属会话的那一圈
            Hover::Planet(id) => self.planets.iter().find(|p| p.id == id).and_then(|p| self.look.stars.iter().find(|s| s.id == p.star)).map(|s| s.ring),
            _ => None,
        };
        if let Some(o) = &mut self.hole {
            o.highlight(at);
        }
        self.tip = None;
        if let (Some(lines), Some(texts)) = (self.words(), self.texts.take()) {
            let img = tip(&texts, &lines, self.scale);
            self.texts = Some(texts);
            // SAFETY: 主线程。
            unsafe { self.show_tip(img) };
        } else if self.tip_win != 0 {
            unsafe { gtk_widget_hide(self.tip_win as P) };
        }
        true
    }

    /// 提示是另一个小窗口，放在黑洞和数字外侧、离指针最近的空处；它不接鼠标
    unsafe fn show_tip(&mut self, img: Layer) {
        if self.tip_win == 0 {
            let w = gtk_window_new(1); // 弹出式：窗口管理器不管它
            gtk_window_set_type_hint(w, 10); // TOOLTIP
            gtk_window_set_accept_focus(w, 0);
            gtk_widget_set_app_paintable(w, 1);
            let vis = gdk_screen_get_rgba_visual(gtk_widget_get_screen(w));
            if !vis.is_null() {
                gtk_widget_set_visual(w, vis);
            }
            let none = cairo_region_create_rectangles([].as_ptr(), 0);
            gtk_widget_input_shape_combine_region(w, none);
            cairo_region_destroy(none);
            connect(w, c"draw", on_tip as *const ());
            self.tip_win = w as usize;
        }
        let w = self.tip_win as P;
        let size = (img.w as f64 / self.scale, img.h as f64 / self.scale);
        let (dw, dh, _) = self.dims();
        let x0 = self.spans.iter().map(|s| s[1]).min().unwrap_or(0) as f64 * CELL;
        let x1 = self.spans.iter().map(|s| s[2]).max().unwrap_or((dw / CELL) as c_int) as f64 * CELL;
        let (y0, y1) = (self.spans.first().map_or(0, |s| s[0]) as f64 * CELL, self.spans.last().map_or((dh / CELL) as c_int, |s| s[0] + 1) as f64 * CELL);
        let blocks = [[x0, y0, x1 - x0, y1 - y0], [(dw - self.foot_w) / 2.0, dh, self.foot_w, FOOT]];
        let at = (self.pos.0 as f64, self.pos.1 as f64);
        let all: Vec<Box4> = screens().into_iter().map(|s| [s[0] as f64 - at.0, s[1] as f64 - at.1, s[2] as f64, s[3] as f64]).collect();
        let room = all.iter().find(|s| within(s, self.mouse.0, self.mouse.1)).or(all.first()).copied().unwrap_or([-at.0, -at.1, 1920.0, 1080.0]);
        let (x, y) = aside(size, self.mouse, &blocks, room);
        self.tip = Some(img);
        gtk_widget_set_size_request(w, size.0.ceil() as c_int, size.1.ceil() as c_int);
        gtk_window_resize(w, size.0.ceil() as c_int, size.1.ceil() as c_int);
        gtk_window_move(w, (at.0 + x).round() as c_int, (at.1 + y).round() as c_int);
        gtk_widget_show_all(w);
        gtk_widget_queue_draw(w);
    }

    fn speed_row(&self, id: u64) -> Option<(Option<u32>, String, String)> {
        let v = self.flow.get(&id)?.1?;
        Some((None, tr("输出速率", "Output speed").into(), format!("{v:.0} t/s")))
    }

    /// 提示里的字：(颜色点, 左, 右)
    fn words(&self) -> Option<Vec<(Option<u32>, String, String)>> {
        let day = &self.live.as_ref()?.day;
        let part = |a: f64, b: f64| if b > 0.0 { a / b * 100.0 } else { 0.0 };
        match self.hover {
            Hover::No => None,
            Hover::Past(i) => {
                let v = self.past().get(i)?;
                let d = day.day - (self.past().len() - i) as i64;
                Some(vec![
                    (None, format!("{} {}", view::date(d), view::week_name(view::weekday(d))), String::new()),
                    (None, view::usd(v.usd), crate::trf!("{} token", "{} tokens", view::tok(v.tok as f64))),
                ])
            }
            Hover::Planet(id) => {
                let a = self.live.as_ref()?.agents.get(&id)?;
                let kind = if a.kind.is_empty() { tr("子代理", "Subagent").to_string() } else { a.kind.clone() };
                let mut all = vec![(None, if a.title.trim().is_empty() { kind.clone() } else { a.title.clone() }, String::new())];
                let model = day.models.get(a.model as usize).map_or(tr("还没有回复", "No reply yet").into(), |m| crate::price::display(m));
                all.push((self.planets.iter().find(|p| p.id == id).map(|p| p.rgb), model, view::usd(a.usd)));
                all.push((None, tr("子代理", "Subagent").into(), kind));
                all.extend(self.speed_row(id));
                Some(all)
            }
            Hover::Item(i) => {
                let it = self.look.items.get(i)?;
                let mine = |s: u16| it.of.contains(&s);
                let (v, total) = (day.sum(mine), day.total());
                let name = match day.sessions.get(it.of[0] as usize).filter(|_| !it.other) {
                    Some(s) => Session::name(s, day.off),
                    None => match it.of.iter().filter(|s| **s != NONE).count() {
                        0 => tr("归不到会话的用量", "Usage without a session").into(),
                        n => crate::trf!("其他 {} 个会话", "{} other sessions", n),
                    },
                };
                let share = format!("{:.1}%", part(v.usd, total.usd));
                let mut all = vec![(None, name, String::new()), (None, amount(v), crate::trf!("占今天 {}", "{} of today", share))];
                all.extend(day.mix(mine).iter().take(5).map(|(m, x)| {
                    let p = if v.usd > 0.0 { part(x.usd, v.usd) } else { part(x.tok as f64, v.tok as f64) };
                    (Some(DARK.tint(day.tint(*m))), crate::price::display(&day.models[*m as usize]), format!("{}  {p:.0}%", view::usd(x.usd)))
                }));
                if let Some(s) = day.sessions.get(it.of[0] as usize).filter(|_| !it.other) {
                    all.extend(self.speed_row(s.id));
                    if s.idle {
                        all.push((None, tr("答完了，在等你", "Done, waiting for you").into(), String::new()));
                    }
                }
                Some(all)
            }
        }
    }

    /// 把回复喂给画面上已有的恒星和行星，喂过的划掉
    fn feed(&mut self, fed: &mut BTreeMap<u64, f64>) -> bool {
        let Some(h) = &mut self.hole else { return false };
        let (all, stars, planets) = (fed.len(), &self.look.stars, &self.planets);
        fed.retain(|id, usd| {
            let on = stars.iter().any(|s| s.id == *id) || planets.iter().any(|p| p.id == *id);
            if on {
                let p = look::power(*usd);
                h.feed(*id, p);
                self.heat = (self.heat + p * 0.4).min(1.0);
            }
            !on
        });
        fed.len() < all
    }

    fn queue(&self, r: Box4) {
        let (x, y) = (r[0].floor(), r[1].floor());
        // SAFETY: 主线程，窗口还在。
        unsafe { gtk_widget_queue_draw_area(self.win as P, x as c_int, y as c_int, ((r[0] + r[2]).ceil() - x) as c_int, ((r[1] + r[3]).ceil() - y) as c_int) };
    }

    /// 重画底下一栏
    fn draw_foot(&mut self) {
        let Some(texts) = self.texts.take() else { return };
        let (w, h, _) = self.dims();
        let img = self.foot.take().unwrap_or_else(|| Layer::new(w, FOOT, self.scale, false));
        let most = self.past().iter().map(|v| v.usd).fold(0.0, f64::max);
        let hot = if let Hover::Past(i) = self.hover { i } else { usize::MAX };
        img.draw(|cr| {
            // SAFETY: cr 有效。
            unsafe {
                cairo_set_operator(cr, 0);
                cairo_paint(cr);
                cairo_set_operator(cr, 2);
            }
            let cv = Canvas::new(cr, &texts);
            let (l, y) = (&self.line, 21.0);
            let of = |s: &str| s.chars().map(|c| cv.width(c.encode_utf8(&mut [0; 4]), 17.0, true)).sum::<f64>();
            let text = if l.new.is_empty() { "…" } else { &l.new };
            let tw = of(text);
            self.foot_w = tw.max(6.0 * 22.0) + 16.0;
            let x = ((w - tw) / 2.0).round();
            cv.clip(&[0.0, 0.0, w, 29.0]);
            // 桌面什么颜色都可能：四周描一圈黑，再写白字
            for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0), (1.0, 1.5)] {
                cv.roll(x + dx, y + dy, &l.old, text, 17.0, 0x101114, l.p);
            }
            cv.roll(x, y, &l.old, text, 17.0, 0xf4f4f4, l.p);
            cv.unclip();
            for (i, v) in self.past().iter().enumerate() {
                let (cx, cy) = (self.star_x(i), 41.0);
                let r = if v.usd > 0.0 { 1.6 + 5.0 * (v.usd / most).sqrt() } else { 1.2 };
                let (c, a) = if v.usd <= 0.0 { (0x7d8799, 0.4) } else if i == hot { (0xe6eeff, 0.95) } else { (0x9db4da, 0.5) };
                cv.round(cx - r - 1.0, cy - r - 1.0, 2.0 * r + 2.0, 2.0 * r + 2.0, 99.0, 0x101114, 0.28);
                cv.round(cx - r, cy - r, 2.0 * r, 2.0 * r, 99.0, c, a);
            }
        });
        texts.trim(300);
        self.texts = Some(texts);
        self.foot = Some(img);
        self.queue([0.0, h, w, FOOT]);
    }

    /// 走一帧。返回还要不要下一帧。
    fn step(&mut self) -> bool {
        let now = Instant::now();
        let dt = self.last.map_or(1.0 / 60.0, |t| (now - t).as_secs_f64()).clamp(0.001, 0.05);
        self.last = Some(now);
        self.stats.since.get_or_insert(now);
        self.stats.frames += 1;
        let goal = if !self.busy() { 0.0 } else { 1.0 + self.heat.min(1.0) };
        self.heat *= (-dt as f32 / 3.0).exp();
        self.speed += (goal - self.speed) * (1.0 - (-dt as f32 * 2.5).exp());
        if goal == 0.0 && self.speed < 0.02 {
            self.speed = 0.0;
        }
        let mut more = false;
        if let (Some(h), Some(img)) = (&mut self.hole, &mut self.scene) {
            if self.speed > 0.0 || !h.still() {
                let (w, all) = (img.w, img.h);
                let r = h.frame(dt as f32, self.speed, img.pixels());
                img.dirty();
                let r = [r[0].min(w), r[1].min(all), r[2].min(w - r[0].min(w)), r[3].min(all - r[1].min(all))];
                if r[2] > 0 && r[3] > 0 {
                    let s = self.scale;
                    self.queue(r.map(|v| v as f64 / s));
                }
            }
            more = self.speed > 0.0 || !self.hole.as_ref().unwrap().still();
        }
        if self.titled.is_none_or(|t| t.elapsed() >= RETITLE) {
            self.title();
        }
        if self.line.step(dt) {
            self.draw_foot();
        }
        more |= self.line.p < 1.0;
        let ms = now.elapsed().as_secs_f64() * 1e3;
        self.stats.engine = (self.stats.engine.0 + ms, self.stats.engine.1.max(ms));
        if !more || self.shaped.is_none_or(|t| t.elapsed() >= SHAPE_EVERY) {
            self.shape();
        }
        more
    }

    /// 只有画着东西的地方接鼠标：每行格子取最左到最右有内容的一段
    fn shape(&mut self) {
        self.shaped = Some(Instant::now());
        let (w, h, _) = self.dims();
        let mut new: Vec<[c_int; 3]> = Vec::new();
        if let Some(img) = &mut self.scene {
            let (pw, ph) = (img.w, img.h);
            let cell = (CELL * self.scale) as usize;
            new = spans(img.pixels(), pw, ph, cell);
        }
        if new.is_empty() {
            // 还没画出来：中间一块，至少拖得动
            new = (0..(h / CELL) as c_int).filter(|y| ((*y as f64 + 0.5) * CELL - h / 2.0).abs() < h / 5.0).map(|y| [y, ((w / 2.0 - h / 5.0) / CELL) as c_int, ((w / 2.0 + h / 5.0) / CELL) as c_int]).collect();
        }
        // 只差一格的不重设，免得为几颗飞散的粒子来回改
        let near = new.len() == self.spans.len() && new.iter().zip(&self.spans).all(|(a, b)| a[0] == b[0] && (a[1] - b[1]).abs() < 2 && (a[2] - b[2]).abs() < 2);
        if near {
            return;
        }
        let c = CELL as c_int;
        let mut all: Vec<[c_int; 4]> = new.iter().map(|s| [s[1] * c, s[0] * c, (s[2] - s[1]) * c, c]).collect();
        all.push([((w - self.foot_w) / 2.0) as c_int, h as c_int, self.foot_w as c_int, FOOT as c_int]);
        self.spans = new;
        // SAFETY: 主线程；区域用完就释放。
        unsafe {
            let r = cairo_region_create_rectangles(all.as_ptr(), all.len() as c_int);
            gtk_widget_input_shape_combine_region(self.win as P, r);
            cairo_region_destroy(r);
        }
    }

    /// 有会话在跑。都在等人的话画面停住
    fn busy(&self) -> bool {
        self.look.stars.iter().any(|s| !s.idle)
    }
    fn paused(&self) -> bool {
        self.locked || self.hidden
    }
    /// 定下一帧的闹钟
    fn arm(&mut self) {
        if self.armed || self.paused() {
            return;
        }
        self.armed = true;
        let wait = self.last.map_or(Duration::ZERO, |t| self.period.saturating_sub(t.elapsed()));
        let ns = (wait.as_nanos() as i64).max(1);
        // SAFETY: 描述符有效；结构与 itimerspec 一致。
        unsafe { timerfd_settime(self.timer, 0, &[0, 0, 0, ns], null_mut()) };
    }
    /// 有东西要动
    fn go(&mut self) {
        if !self.want {
            self.want = true;
            self.period = self.pace();
        }
        self.arm();
    }
    /// 屏幕刷新的整数分之一，不超过 30 帧：转得慢，再高看不出差别，白费电
    fn pace(&self) -> Duration {
        // SAFETY: 主线程，窗口已经显示。
        let mhz = unsafe {
            let g = gtk_widget_get_window(self.win as P);
            let m = if g.is_null() { null_mut() } else { gdk_display_get_monitor_at_window(gdk_display_get_default(), g) };
            if m.is_null() { 0 } else { gdk_monitor_get_refresh_rate(m) }
        };
        Duration::from_secs_f64(period(mhz as f64 / 1000.0))
    }

    fn keep(&self) {
        let _ = std::fs::write(file("usage.float"), format!("{} {} {} {} {W}\n", self.pos.0, self.pos.1, self.size, self.fixed as u8));
    }
}

fn amount(v: view::Val) -> String {
    crate::trf!("{} · {} token", "{} · {} tokens", view::usd(v.usd), view::tok(v.tok as f64))
}

/// 今天的合计涨得多快：最近一分钟涨了多少，除以时间。和合计是同一个口径，输入、输出、缓存都算
#[derive(Default)]
struct Meter(VecDeque<(f64, u64)>);
impl Meter {
    const SPAN: f64 = 60.0;
    /// 看了不到这么久就先不报
    const LEAST: f64 = 10.0;
    fn add(&mut self, now: f64, tok: u64) {
        if self.0.back().is_some_and(|b| tok < b.1) {
            self.0.clear(); // 过了零点，合计从头数
        }
        self.0.push_back((now, tok));
        // 留一个刚好早于一分钟前的当起点
        while self.0.get(1).is_some_and(|b| b.0 <= now - Self::SPAN) {
            self.0.pop_front();
        }
    }
    fn rate(&self, now: f64) -> Option<f64> {
        let (a, b) = (self.0.front()?, self.0.back()?);
        (now - a.0 >= Self::LEAST && b.1 > a.1).then(|| (b.1 - a.1) as f64 / (now - a.0))
    }
}

/// 底下一行：今天的合计，有会话在跑时加上总速率
fn headline(v: view::Val, speed: Option<f64>) -> String {
    let all = amount(v);
    match speed {
        Some(n) if n >= 1.0 => format!("{all} · {} t/s", view::tok(n)),
        _ => all,
    }
}

fn period(hz: f64) -> f64 {
    let hz = if hz < 20.0 { 60.0 } else { hz };
    (hz / 31.0).ceil() / hz * 0.98
}

/// 每行格子里有内容的一段：[行, 从, 到)，单位是格子。零星几个亮点不算。
fn spans(px: &[u32], w: usize, h: usize, cell: usize) -> Vec<[c_int; 3]> {
    let mut out = Vec::new();
    if px.len() < w * h || cell < 2 {
        return out;
    }
    let step = (cell / 4).max(1);
    let need = ((cell / step) * (cell / step)).div_ceil(4);
    for y in 0..h / cell {
        let full = |x: &usize| {
            let row = |dy: usize| &px[(y * cell + dy) * w + x * cell..][..cell];
            (0..cell).step_by(step).map(|dy| row(dy).iter().step_by(step).filter(|p| **p >> 24 > SOLID).count()).sum::<usize>() >= need
        };
        let n = w / cell;
        if let (Some(a), Some(b)) = ((0..n).find(full), (0..n).rev().find(full)) {
            out.push([y as c_int, a as c_int, b as c_int + 1]);
        }
    }
    out
}

/// 窗口可以有三分之一伸到屏幕外（四周本来就是透明的），中间一定留在某个屏幕里
fn fit((x, y): (c_int, c_int), (w, h): (c_int, c_int), screens: &[[c_int; 4]]) -> (c_int, c_int) {
    let c = (x + w / 2, y + h / 2);
    let far = |s: &[c_int; 4]| {
        let out = |v: c_int, a: c_int, n: c_int| (a - v).max(v - (a + n)).max(0) as i64;
        out(c.0, s[0], s[2]).pow(2) + out(c.1, s[1], s[3]).pow(2)
    };
    let Some(s) = screens.iter().min_by_key(|s| far(s)) else { return (x, y) };
    let one = |v: c_int, n: c_int, a: c_int, len: c_int| {
        let spare = n / 3;
        let (lo, hi) = (a - spare, a + len - n + spare);
        if lo > hi { a + (len - n) / 2 } else { v.clamp(lo, hi) }
    };
    (one(x, w, s[0], s[2]), one(y, h, s[1], s[3]))
}

/// 提示放哪里：不压着 `blocks`，不出 `room`，离指针最近。都是窗口里的坐标。
fn aside((w, h): (f64, f64), at: (f64, f64), blocks: &[Box4], room: Box4) -> (f64, f64) {
    const GAP: f64 = 10.0;
    let hold = |v: f64, n: f64, a: f64, len: f64| v.min(a + len - n).max(a);
    let (mx, my) = (hold(at.0 - w / 2.0, w, room[0], room[2]), hold(at.1 - h / 2.0, h, room[1], room[3]));
    let mut best: Option<(f64, (f64, f64))> = None;
    for b in blocks {
        for (x, y) in [(b[0] + b[2] + GAP, my), (b[0] - GAP - w, my), (mx, b[1] - GAP - h), (mx, b[1] + b[3] + GAP)] {
            let inside = x >= room[0] && y >= room[1] && x + w <= room[0] + room[2] && y + h <= room[1] + room[3];
            let far = (x - at.0).max(at.0 - x - w).max(0.0).hypot((y - at.1).max(at.1 - y - h).max(0.0));
            if inside && !blocks.iter().any(|b| meets(b, &[x, y, w, h])) && best.is_none_or(|b| far < b.0) {
                best = Some((far, (x, y)));
            }
        }
    }
    // 屏幕太小、四周都放不下：贴着指针右下
    best.map_or((hold(at.0 + 16.0, w, room[0], room[2]), hold(at.1 + 18.0, h, room[1], room[3])), |b| b.1)
}

fn tip(texts: &Texts, lines: &[(Option<u32>, String, String)], scale: f64) -> Layer {
    const PAD: f64 = 11.0;
    let most = 330.0;
    let probe = Layer::new(1.0, 1.0, scale, false);
    let mut out = None;
    probe.draw(|cr| {
        let cv = Canvas::new(cr, texts);
        let size = |i: usize| if i == 0 { 13.0 } else { 12.0 };
        let rows: Vec<_> = lines.iter().enumerate().map(|(i, l)| {
            let right = if l.2.is_empty() { 0.0 } else { cv.width(&l.2, size(i), false) + 18.0 };
            let left = cv.fit(&l.1, size(i), i == 0, most - right - 2.0 * PAD).into_owned();
            let w = cv.width(&left, size(i), i == 0) + right + if l.0.is_some() { 14.0 } else { 0.0 };
            (left, w)
        }).collect();
        let w = rows.iter().map(|r| r.1).fold(0.0, f64::max).ceil() + 2.0 * PAD;
        let h = lines.len() as f64 * 19.0 + 2.0 * PAD - 3.0;
        let img = Layer::new(w, h, scale, false);
        img.draw(|cr| {
            let cv = Canvas::new(cr, texts);
            cv.round(0.0, 0.0, w, h, 9.0, 0x15161b, 0.94);
            cv.path(0.5, 0.5, w - 1.0, h - 1.0, [8.5; 4]);
            cv.stroke(0xffffff, 0.14, 1.0);
            for (i, (l, r)) in lines.iter().zip(&rows).enumerate() {
                let y = PAD + 8.0 + i as f64 * 19.0;
                let mut x = PAD;
                if let Some(c) = l.0 {
                    cv.round(x, y - 4.0, 8.0, 8.0, 4.0, c, 1.0);
                    x += 14.0;
                }
                cv.text(x, y, &r.0, size(i), i == 0, if i == 0 { DARK.ink } else { 0xc8c8c8 }, Al::L);
                cv.text(w - PAD, y, &l.2, size(i), false, 0xc8c8c8, Al::R);
            }
        });
        out = Some(img);
    });
    out.unwrap()
}

fn file(name: &str) -> std::path::PathBuf {
    crate::db_path().with_file_name(name)
}

// ---------- 帧 ----------

unsafe extern "C" fn on_frame(fd: c_int, _: c_int, _: P) -> c_int {
    let mut n = 0u64;
    read(fd, (&raw mut n).cast(), 8);
    me(|m| {
        m.armed = false;
        m.stats.woke("帧");
        if m.paused() {
            return;
        }
        m.want = m.step();
        if !m.want {
            m.last = None;
            m.stats.say("停下");
        } else if m.stats.frames >= 300 {
            m.stats.say("在动");
        }
    });
    1
}

unsafe extern "C" fn on_draw(_: P, cr: P, _: P) -> c_int {
    me(|m| {
        let t = Instant::now();
        if m.texts.is_none() {
            m.texts = Some(Texts::new(cr, &m.font));
        }
        if m.foot.is_none() {
            m.draw_foot();
        }
        let h = m.dims().1;
        // 先整个换成引擎的画面（它外面的地方就是全透明），再盖上下面一栏
        cairo_set_operator(cr, 1);
        match &m.scene {
            Some(s) => s.paste(cr, 0.0, 0.0),
            None => {
                cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, 0.0);
                cairo_paint(cr);
            }
        }
        cairo_set_operator(cr, 2);
        if let Some(f) = &m.foot {
            f.paste(cr, 0.0, h);
        }
        let ms = t.elapsed().as_secs_f64() * 1e3;
        m.stats.paint = (m.stats.paint.0 + ms, m.stats.paint.1.max(ms), m.stats.paint.2 + 1);
        // 画过了才定下一帧：窗口不可见时合成器不让画，也就不会再醒
        if m.want {
            m.arm();
        }
    });
    1
}

unsafe extern "C" fn on_tip(_: P, cr: P, _: P) -> c_int {
    me(|m| {
        cairo_set_operator(cr, 1);
        if let Some(t) = &m.tip {
            t.paste(cr, 0.0, 0.0);
        }
        cairo_set_operator(cr, 2);
    });
    1
}

// ---------- 数据 ----------

fn load() {
    if me(|m| std::mem::replace(&mut m.loading, true)) {
        return;
    }
    std::thread::spawn(|| {
        let r = Live::load();
        crate::scan::trim();
        *LIVE.lock().unwrap() = Some(r);
        // SAFETY: 线程安全的接口；回调在主线程跑。
        unsafe { g_idle_add_full(0, on_loaded, null_mut(), None) };
    });
}

unsafe extern "C" fn on_loaded(_: P) -> c_int {
    let Some(r) = LIVE.lock().unwrap().take() else { return 0 };
    let ok = me(|m| {
        m.loading = false;
        match r {
            Ok(mut l) => {
                if m.source != 0 {
                    g_source_remove(std::mem::take(&mut m.source));
                }
                if m.stats.on {
                    eprintln!("载入{}", l.report);
                }
                if let Some(old) = m.live.take() {
                    // 重新建表：原来在跑的还算接着跑，次序不变；换了日子就从头画
                    for s in &mut l.day.sessions {
                        s.run = old.day.find(s.id).map_or(0, |i| old.day.sessions[i as usize].run);
                    }
                    if let Some(h) = m.hole.as_mut().filter(|_| old.day.day != l.day.day) {
                        h.reset();
                        m.fresh();
                    }
                }
                m.live = Some(l);
                m.gap = GAP.0;
                true
            }
            Err(e) => {
                eprintln!("{e}");
                m.line.to(tr("没有会话记录", "No session logs").into());
                m.draw_foot();
                false
            }
        }
    });
    if ok {
        listen();
        digest(Batch { status: true, ..Batch::default() }, "载入");
        me(|m| m.draw_foot());
    }
    0
}

unsafe fn listen() {
    me(|m| {
        if let Some(l) = &m.live {
            m.source = g_unix_fd_add(l.fd(), 1, on_news, null_mut());
        }
    });
}
/// 内核说有动静：马上处理，然后歇一会儿再听，连续写入时不会每写一次醒一次
unsafe extern "C" fn on_news(_: c_int, _: c_int, _: P) -> c_int {
    me(|m| m.source = 0);
    news();
    0
}
unsafe extern "C" fn on_rest(_: P) -> c_int {
    me(|m| m.source = 0);
    news();
    0
}
unsafe fn news() {
    let Some(b) = me(|m| m.live.as_mut().map(Live::poll)) else { return };
    if b.events == 0 {
        me(|m| m.gap = GAP.0);
        listen(); // 歇着的时候没有新动静：回到只等通知
        return;
    }
    me(|m| {
        m.gap = if b.replies.is_empty() && !b.status { (m.gap * 2).min(GAP.1) } else { GAP.0 };
        m.source = g_timeout_add(m.gap, on_rest, null_mut());
    });
    digest(b, "日志");
}

/// 把一批变化用到画面上
fn digest(b: Batch, why: &'static str) {
    if b.reload {
        load();
    }
    me(|m| {
        m.stats.woke(why);
        if b.rolled {
            if let Some(h) = &mut m.hole {
                h.reset();
            }
            m.fresh();
            m.stats.say("过了零点");
        }
        if b.replies.is_empty() && !b.status && !b.names && !b.rolled {
            return;
        }
        let Some(live) = &mut m.live else { return };
        let next = live.running();
        plan(&mut m.expire, next);
        let mut fed: BTreeMap<u64, f64> = BTreeMap::new();
        for r in &b.replies {
            // 子代理的回复喂给它自己的行星，不再喂给恒星
            *fed.entry(r.agent.unwrap_or(live.day.sessions[r.sess as usize].id)).or_default() += r.usd;
        }
        // 正好随这条回复收工的，趁还在画面上先喂；刚出现的等摆上去再喂
        let mut go = m.feed(&mut fed);
        go |= m.sync();
        go |= m.feed(&mut fed);
        if b.names && m.hover != Hover::No {
            m.point(true);
        }
        if b.rolled {
            m.draw_foot();
        }
        if go || m.busy() && !m.want {
            m.go();
        }
    });
}

/// 会话过一阵没动静就不算在跑：到时看一次。已有更早的闹钟就用它，每来一条回复不用重定。
fn plan(have: &mut Option<(c_uint, i64)>, next: Option<i64>) {
    let Some(at) = next else {
        if let Some((id, _)) = have.take() {
            // SAFETY: 编号来自还没触发的定时器；触发时会先清掉。
            unsafe { g_source_remove(id) };
        }
        return;
    };
    if have.is_some_and(|h| h.1 <= at) {
        return;
    }
    if let Some((id, _)) = have.take() {
        unsafe { g_source_remove(id) };
    }
    let wait = (at - crate::now() as i64).clamp(0, 3600) as u32 * 1000 + 200;
    *have = Some((unsafe { g_timeout_add(wait, on_expire, null_mut()) }, at));
}
unsafe extern "C" fn on_expire(_: P) -> c_int {
    me(|m| m.expire = None);
    digest(Batch { status: true, ..Batch::default() }, "到期");
    0
}

fn build() {
    let (gen, w, h, s) = me(|m| {
        m.gen += 1;
        (m.hole, m.scene, m.foot, m.tip) = (None, None, None, None);
        m.spans.clear();
        m.hover = Hover::No;
        if m.tip_win != 0 {
            // SAFETY: 主线程。
            unsafe { gtk_widget_hide(m.tip_win as P) };
        }
        let (w, h, _) = m.dims();
        let px = |v: f64| (v * m.scale).ceil() as usize;
        (m.gen, px(w), px(h), m.k() * m.scale)
    });
    std::thread::spawn(move || {
        let hole = Hole::new(w, h, s as f32);
        *HOLE.lock().unwrap() = Some((gen, hole));
        // SAFETY: 同上。
        unsafe { g_idle_add_full(0, on_hole, null_mut(), None) };
    });
}
unsafe extern "C" fn on_hole(_: P) -> c_int {
    let Some((gen, mut hole)) = HOLE.lock().unwrap().take() else { return 0 };
    me(|m| {
        if gen != m.gen {
            return;
        }
        let (w, h, _) = m.dims();
        if let Some(l) = &m.live {
            hole.set_rings(&m.look.rings);
            hole.set_stars(&m.look.stars);
            hole.set_planets(&m.planets);
            m.bulk = look::bulk(l.day.total().usd, l.usual());
            hole.set_size(m.bulk); // 从一个小点长到现在的大小
            m.flow.iter().for_each(|(id, v)| hole.set_rate(*id, v.0));
        }
        m.hole = Some(hole);
        // SAFETY: 主线程，窗口还在。
        let win = unsafe { gtk_widget_get_window(m.win as P) };
        m.scene = Some(if win.is_null() { Layer::new(w, h, m.scale, false) } else { Layer::shared(win, w, h, m.scale) });
        m.stats.woke("引擎就绪");
        m.go();
    });
    0
}

// ---------- 鼠标和菜单 ----------

fn inside(e: P) -> (f64, f64) {
    let (mut x, mut y) = (0.0, 0.0);
    // SAFETY: e 是当前事件。
    unsafe { gdk_event_get_coords(e, &mut x, &mut y) };
    (x, y)
}
fn moved(to: (f64, f64)) {
    me(|m| {
        m.mouse = to;
        let was = m.hover;
        if m.point(false) {
            if matches!(was, Hover::Past(_)) || matches!(m.hover, Hover::Past(_)) {
                m.draw_foot();
            }
            m.stats.woke("鼠标");
            m.go();
        }
    });
}
unsafe extern "C" fn on_leave(_: P, _: P, _: P) -> c_int {
    moved((-1.0, -1.0));
    0
}
unsafe extern "C" fn on_motion(w: P, e: P, _: P) -> c_int {
    let (mut x, mut y) = (0.0, 0.0);
    gdk_event_get_root_coords(e, &mut x, &mut y);
    let drag = me(|m| m.press.take_if(|q| (x - q.0).hypot(y - q.1) > 4.0));
    if let Some(p) = drag {
        moved((-1.0, -1.0));
        gtk_window_begin_move_drag(w, 1, p.0 as c_int, p.1 as c_int, gdk_event_get_time(e));
    } else {
        moved(inside(e));
    }
    0
}
unsafe extern "C" fn on_up(_: P, _: P, _: P) -> c_int {
    me(|m| m.press = None);
    0
}
unsafe extern "C" fn on_down(_: P, e: P, _: P) -> c_int {
    let (mut b, mut x, mut y) = (0, 0.0, 0.0);
    gdk_event_get_button(e, &mut b);
    gdk_event_get_root_coords(e, &mut x, &mut y);
    if b == 3 {
        menu(e);
    } else if b == 1 && gdk_event_get_event_type(e) == 5 {
        me(|m| m.press = None);
        open();
    } else if b == 1 {
        me(|m| m.press = (!m.fixed).then_some((x, y)));
    }
    1
}

const LOCKED: &str = "usage.float.lock";
/// 主窗口上的按钮：没开就打开，开着就收起来
pub fn toggle() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    if crate::scan::lock(&file(LOCKED))?.is_none() {
        let pid = std::fs::read_to_string(file(LOCKED)).ok().and_then(|s| s.trim().parse::<c_int>().ok()).filter(|p| *p > 1);
        // 编号可能是旧的：确认真的是悬浮窗才动它
        let ours = |p: &c_int| std::fs::read(format!("/proc/{p}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"--float"));
        if let Some(p) = pid.filter(ours) {
            // SAFETY: 只是发一个信号；悬浮窗收到后存好位置再退出。
            unsafe { kill(p, 15) };
        }
        return Ok(());
    }
    let mut c = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    let mut child = c.arg("--float").process_group(0).stdin(std::process::Stdio::null()).spawn().map_err(|e| e.to_string())?;
    std::thread::spawn(move || child.wait()); // 不留僵尸进程
    Ok(())
}

/// 打开主窗口；已经开着的话它自己会切过去
fn open() {
    use std::os::unix::process::CommandExt;
    let done = main_window().and_then(|mut c| c.process_group(0).stdin(std::process::Stdio::null()).spawn().map_err(|e| e.to_string()));
    if let Err(e) = done {
        eprintln!("{e}");
    }
}
/// 不带参数的自己，环境里去掉悬浮窗专用的设置
fn main_window() -> Result<std::process::Command, String> {
    let mut c = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    match std::env::var_os("CLAUDE_USAGE_BACKEND") {
        Some(v) if !v.is_empty() => c.env("GDK_BACKEND", v),
        _ => c.env_remove("GDK_BACKEND"),
    };
    c.env_remove("CLAUDE_USAGE_BACKEND");
    Ok(c)
}

const OPEN: usize = 10;
const LOCK: usize = 11;
const QUIT: usize = 12;
unsafe fn menu(e: P) {
    let (size, fixed) = me(|m| (m.size, m.fixed));
    let menu = gtk_menu_new();
    let add = |item: P, code: usize| {
        connect_with(item, c"activate", on_pick as *const (), code as P);
        gtk_menu_shell_append(menu, item);
    };
    // 勾自己写成字：用带勾的菜单项，GTK 会为主题里的 SVG 起两个常驻的沙箱进程来解码
    let check = |s: &str, on: bool| gtk_menu_item_new_with_label(c(&format!("{s}{}", if on { "  ✓" } else { "" })).as_ptr());
    let line = || gtk_menu_shell_append(menu, gtk_separator_menu_item_new());
    add(gtk_menu_item_new_with_label(c(tr("打开主窗口", "Open main window")).as_ptr()), OPEN);
    line();
    for (i, s) in [tr("小", "Small"), tr("中", "Medium"), tr("大", "Large")].into_iter().enumerate() {
        add(check(s, i == size), i);
    }
    line();
    add(check(tr("锁定位置", "Lock position"), fixed), LOCK);
    line();
    add(gtk_menu_item_new_with_label(c(tr("退出", "Quit")).as_ptr()), QUIT);
    connect(menu, c"selection-done", on_menu_done as *const ());
    gtk_widget_show_all(menu);
    gtk_menu_popup_at_pointer(menu, e);
}
unsafe extern "C" fn on_menu_done(m: P, _: P) {
    gtk_widget_destroy(m);
}
unsafe extern "C" fn on_pick(_: P, code: P) {
    match code as usize {
        OPEN => open(),
        QUIT => gtk_main_quit(),
        LOCK => me(|m| {
            m.fixed = !m.fixed;
            m.keep();
        }),
        n => resize(n),
    }
}
/// 换大小：画面中心留在原地
unsafe fn resize(n: usize) {
    let Some((w, d, old, pos)) = me(|m| {
        let old = m.dims();
        (n != m.size && n < SIZES.len()).then(|| {
            m.size = n;
            (m.win as P, m.dims(), old, m.pos)
        })
    }) else { return };
    gtk_widget_set_size_request(w, d.0 as c_int, d.2 as c_int);
    place(w, (pos.0 + ((old.0 - d.0) / 2.0) as c_int, pos.1 + ((old.1 - d.1) / 2.0) as c_int));
    me(|m| m.keep());
    build();
    gtk_widget_queue_draw(w);
}

unsafe fn screens() -> Vec<[c_int; 4]> {
    let d = gdk_display_get_default();
    let main = gdk_display_get_primary_monitor(d);
    let mut all: Vec<P> = (0..gdk_display_get_n_monitors(d)).map(|i| gdk_display_get_monitor(d, i)).collect();
    all.sort_by_key(|m| *m != main); // 主屏在前
    let area = |m: P| {
        let mut g = [0; 4];
        gdk_monitor_get_workarea(m, &mut g);
        g
    };
    all.into_iter().filter(|m| !m.is_null()).map(area).filter(|g| g[2] > 0 && g[3] > 0).collect()
}
unsafe fn place(w: P, at: (c_int, c_int)) {
    let all = screens();
    let (x, y) = me(|m| {
        let d = m.dims();
        m.pos = fit(at, (d.0 as c_int, d.2 as c_int), &all);
        m.pos
    });
    gtk_window_move(w, x, y);
}
/// 显示器插拔、换分辨率
unsafe extern "C" fn on_screens(_: P, _: P) {
    let (w, at) = me(|m| (m.win as P, m.pos));
    place(w, at);
}
unsafe extern "C" fn on_scale(w: P, _: P, _: P) {
    me(|m| m.scale = gtk_widget_get_scale_factor(w) as f64);
    build();
}
unsafe extern "C" fn on_moved(w: P, _: P, _: P) -> c_int {
    let (mut x, mut y) = (0, 0);
    gtk_window_get_position(w, &mut x, &mut y);
    me(|m| {
        // 拖着的时候一直在变：停下半秒再写
        if m.pos != (x, y) {
            m.pos = (x, y);
            if !std::mem::replace(&mut m.saving, true) {
                g_timeout_add(500, on_save, null_mut());
            }
        }
    });
    0
}
unsafe extern "C" fn on_save(_: P) -> c_int {
    me(|m| {
        m.saving = false;
        m.keep();
    });
    0
}

// ---------- 看不见就不画 ----------

fn show(set: impl FnOnce(&mut F)) {
    me(|m| {
        let was = m.paused();
        set(m);
        if was && !m.paused() {
            // SAFETY: 主线程。
            unsafe { gtk_widget_queue_draw(m.win as P) };
            m.last = None;
            m.stats.woke("重新可见");
            m.go();
        }
    });
}
unsafe extern "C" fn on_visible(_: P, e: P, _: P) -> c_int {
    // GdkEventVisibility：类型、窗口、一个字节的标志，然后是状态；2 是全被挡住
    let state = *e.cast::<u8>().add(20).cast::<c_int>();
    show(|m| m.hidden = state == 2);
    0
}
unsafe extern "C" fn on_unmap(_: P, _: P) {
    show(|m| m.hidden = true);
}
unsafe extern "C" fn on_map(_: P, _: P) {
    show(|m| m.hidden = false);
}
unsafe extern "C" fn on_lock(_: P, _: P, _: P, _: P, _: P, v: P, _: P) {
    let mut on: c_int = 0;
    g_variant_get(v, c"(b)".as_ptr(), &mut on);
    show(|m| m.locked = on != 0);
}

unsafe extern "C" fn on_stop(_: P) -> c_int {
    gtk_main_quit();
    1
}
unsafe extern "C" fn on_destroy(_: P, _: P) {
    gtk_main_quit();
}

pub fn run(stats: bool) -> Result<(), String> {
    let Some(_only) = crate::scan::lock(&file(LOCKED))? else {
        open(); // 已经开着：再点一次图标就是想看主窗口
        return Ok(());
    };
    let _ = std::fs::write(file(LOCKED), std::process::id().to_string()); // 主窗口上的按钮靠它找到这里
    if let Some(v) = std::env::var_os("GDK_BACKEND") {
        std::env::set_var("CLAUDE_USAGE_BACKEND", v); // 打开主窗口时还给它
    }
    for (k, v) in [("GDK_BACKEND", "x11"), ("GDK_GL", "disable"), ("NO_AT_BRIDGE", "1")] {
        std::env::set_var(k, v);
    }
    crate::ui::only_dconf();
    // SAFETY: 全部在主线程；字符串字面量都以 0 结尾；回调签名与各信号一致。
    unsafe {
        signal(17, 1); // SIGCHLD 忽略：主窗口关掉后不留僵尸进程
        g_set_prgname(c"claude-usage-float".as_ptr());
        if gtk_init_check(null_mut(), null_mut()) == 0 {
            // 没有 X11 兼容层，悬浮窗定不了位也置不了顶：换成主窗口
            let err = std::os::unix::process::CommandExt::exec(&mut main_window()?);
            return Err(err.to_string());
        }
        let w = gtk_window_new(0);
        let old = std::fs::read_to_string(file("usage.float")).unwrap_or_default();
        let old: Vec<c_int> = old.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        let mut font: *mut c_char = null_mut();
        g_object_get(gtk_settings_get_default(), c"gtk-font-name".as_ptr(), &mut font, null::<c_char>());
        let timer = timerfd_create(1, 0o2004000);
        me(|m| {
            m.win = w as usize;
            m.timer = timer;
            m.font = if font.is_null() { c"Sans".into() } else { CStr::from_ptr(font).into() };
            m.size = old.get(2).map_or(1, |v| (*v).clamp(0, 2) as usize);
            m.fixed = old.get(3) == Some(&1);
            m.scale = gtk_widget_get_scale_factor(w) as f64;
            m.mouse = (-1.0, -1.0);
            m.line.p = 1.0;
            m.gap = GAP.0;
            m.stats = Stats { on: stats, t0: Some(Instant::now()), ..Stats::default() };
        });
        g_free(font.cast());
        g_unix_fd_add(timer, 1, on_frame, null_mut());
        gtk_window_set_title(w, c(tr("用量悬浮窗", "Usage widget")).as_ptr());
        gtk_window_set_decorated(w, 0);
        gtk_window_set_resizable(w, 0);
        gtk_widget_set_app_paintable(w, 1);
        gtk_window_set_keep_above(w, 1);
        gtk_window_stick(w);
        gtk_window_set_skip_taskbar_hint(w, 1);
        gtk_window_set_skip_pager_hint(w, 1);
        gtk_window_set_accept_focus(w, 0);
        gtk_window_set_focus_on_map(w, 0);
        gtk_window_set_type_hint(w, 5); // UTILITY
        let screen = gtk_widget_get_screen(w);
        let vis = gdk_screen_get_rgba_visual(screen);
        if !vis.is_null() {
            gtk_widget_set_visual(w, vis);
        }
        let d = me(|m| m.dims());
        gtk_widget_set_size_request(w, d.0 as c_int, d.2 as c_int);
        // 指针移动 | 按下 | 松开 | 离开 | 被挡住
        gtk_widget_add_events(w, 1 << 2 | 1 << 8 | 1 << 9 | 1 << 13 | 1 << 17);
        for (s, f) in [
            (c"draw", on_draw as *const ()),
            (c"leave-notify-event", on_leave as *const ()),
            (c"button-press-event", on_down as *const ()),
            (c"button-release-event", on_up as *const ()),
            (c"motion-notify-event", on_motion as *const ()),
            (c"configure-event", on_moved as *const ()),
            (c"visibility-notify-event", on_visible as *const ()),
            (c"map", on_map as *const ()),
            (c"unmap", on_unmap as *const ()),
            (c"notify::scale-factor", on_scale as *const ()),
            (c"destroy", on_destroy as *const ()),
        ] {
            connect(w, s, f);
        }
        connect(screen, c"monitors-changed", on_screens as *const ());
        connect(screen, c"size-changed", on_screens as *const ());
        [1, 2, 15].iter().for_each(|&s| _ = g_unix_signal_add(s, on_stop, null_mut()));
        // 锁屏时桌面会在会话总线上说一声；没有总线就算了
        let bus = g_bus_get_sync(2, null_mut(), null_mut());
        if !bus.is_null() {
            let n = c"org.gnome.ScreenSaver".as_ptr();
            g_dbus_connection_signal_subscribe(bus, n, n, c"ActiveChanged".as_ptr(), null(), null(), 0, on_lock, null_mut(), None);
        }
        let first = screens().first().copied().unwrap_or([0, 0, 1920, 1080]);
        let at = if old.len() >= 2 {
            moved_from(&old, me(|m| m.k()))
        } else { (first[0] + first[2] - d.0 as c_int - 40, first[1] + 40) };
        place(w, at);
        gtk_widget_show_all(w);
        me(|m| m.shape());
        build();
        load();
        gtk_main();
        me(|m| {
            m.keep();
            if let Some(l) = &m.live {
                l.save();
            }
            m.stats.say("退出");
            if m.stats.on {
                eprintln!("总共 {} 帧", m.stats.all);
            }
        });
    }
    Ok(())
}

/// 存着的位置。旧版的窗口不是这个大小，挪一下让黑洞留在原地；大小看第五个数，0.3.0 及以前没有写
fn moved_from(old: &[c_int], k: f64) -> (c_int, c_int) {
    let (w, h) = match old.get(4) {
        None => (560.0, 380.0),
        Some(760) => (760.0, 330.0),
        _ => (W, H),
    };
    let (dx, dy) = ((w - W) / 2.0 * k, (h - H) / 2.0 * k);
    (old[0] + dx.round() as c_int, old[1] + dy.round() as c_int)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_places_keep_the_hole_where_it_was() {
        assert_eq!(moved_from(&[1000, 40, 1, 0], 1.0), (800, 80));
        assert_eq!(moved_from(&[1000, 40, 2, 0, 760], 1.35), (865, 60));
        assert_eq!(moved_from(&[1000, 40, 1, 0, W as c_int], 1.0), (1000, 40));
    }

    #[test]
    fn total_speed_sits_next_to_the_price() {
        let v = view::Val { tok: 0, usd: 2.5 };
        assert_eq!(headline(v, None), amount(v));
        assert_eq!(headline(v, Some(640.0)), format!("{} · {} t/s", amount(v), view::tok(640.0)));
    }

    #[test]
    fn total_speed_is_what_the_total_gained_in_a_minute() {
        let mut m = Meter::default();
        for i in 0..200 {
            m.add(i as f64, 5_000_000 + i * 1000); // 每秒一千
            let r = m.rate(i as f64);
            assert!(if i < 10 { r.is_none() } else { (r.unwrap() - 1000.0).abs() < 1e-6 }, "{i} {r:?}");
        }
        assert!(m.0.len() < 65);
        // 不再涨：一分钟里慢慢落到没有
        m.add(230.0, 5_199_000);
        assert!((m.rate(230.0).unwrap() - 500.0).abs() < 20.0);
        m.add(262.0, 5_199_000);
        m.add(295.0, 5_199_000);
        assert_eq!(m.rate(295.0), None);
        // 过了零点重新数
        m.add(296.0, 700);
        assert_eq!((m.0.len(), m.rate(296.0)), (1, None));
    }

    #[test]
    fn frames_follow_the_screen_but_never_exceed_thirty() {
        for (hz, fps) in [(60.0, 30.0), (59.94, 30.0), (120.0, 30.0), (144.0, 28.8), (165.0, 27.5), (240.0, 30.0), (75.0, 25.0), (0.0, 30.0), (30.0, 30.0)] {
            let f = 1.0 / period(hz);
            assert!((f / fps - 1.0).abs() < 0.03, "{hz} Hz → {f}");
        }
    }

    #[test]
    fn stays_on_some_screen() {
        let (a, b) = ([0, 0, 1920, 1080], [1920, 0, 2560, 1440]);
        let s = (560, 430);
        assert_eq!(fit((100, 100), s, &[a, b]), (100, 100));
        assert_eq!(fit((-150, 40), s, &[a]), (-150, 40)); // 透明的边可以出去
        assert_eq!(fit((-900, -900), s, &[a]), (-186, -143));
        assert_eq!(fit((3000, 900), s, &[a, b]), (3000, 900));
        assert_eq!(fit((3000, 900), s, &[a]), (1920 - 560 + 186, 1080 - 430 + 143)); // 副屏拔了
        assert_eq!(fit((5, 5), s, &[]), (5, 5));
        assert_eq!(fit((5, 5), (900, 900), &[[0, 0, 200, 200]]), (-350, -350));
    }

    #[test]
    fn hints_stay_off_the_picture() {
        let blocks = [[100.0, 100.0, 360.0, 180.0], [180.0, 380.0, 200.0, 54.0]];
        let wide = [-1000.0, -300.0, 1920.0, 1080.0];
        let ok = |at: (f64, f64), room: Box4| {
            let p = aside((230.0, 95.0), at, &blocks, room);
            assert!(blocks.iter().all(|b| !meets(b, &[p.0, p.1, 230.0, 95.0])), "{at:?} {p:?}");
            p
        };
        assert_eq!(ok((440.0, 200.0), wide), (470.0, 152.5)); // 靠右就放右边
        assert_eq!(ok((280.0, 110.0), wide), (165.0, -5.0)); // 靠上放上面
        assert_eq!(ok((280.0, 420.0), wide).1, 444.0); // 最近几天的小星：放在下面
        // 窗口贴着屏幕右上角：右边和上面都放不下，换到别处
        let tight = [-1300.0, -40.0, 1900.0, 1080.0];
        let p = ok((440.0, 190.0), tight);
        assert!(p.0 >= -1300.0 && p.0 + 230.0 <= 600.0 && p.1 >= -40.0);
        assert_eq!(aside((230.0, 95.0), (50.0, 50.0), &[[0.0, 0.0, 300.0, 200.0]], [0.0, 0.0, 300.0, 200.0]), (66.0, 68.0));
    }

    #[test]
    fn only_solid_parts_take_the_mouse() {
        let (w, h) = (80, 40);
        let mut px = vec![0u32; w * h];
        for y in 8..24 {
            for x in 16..56 {
                px[y * w + x] = if (24..48).contains(&x) && y > 12 { 0 } else { 0xff00_0000 }; // 中间有洞
            }
        }
        px[30 * w + 70] = 0xffff_ffff; // 一颗飞散的粒子
        px[33 * w..34 * w].fill(0x1000_0000); // 淡淡的光晕
        assert_eq!(spans(&px, w, h, 8), [[1, 2, 7], [2, 2, 7]]);
        assert!(spans(&px[1..], w, h, 8).is_empty());
    }

    #[test]
    fn numbers_roll_once_at_a_time() {
        let mut r = Roll { p: 1.0, ..Roll::default() };
        assert!(r.to("$1".into()) && r.p == 1.0); // 第一次直接显示
        assert!(!r.to("$1".into()) && !r.step(0.1));
        assert!(r.to("$2".into()) && r.p == 0.0 && r.step(0.1));
        assert!(r.to("$3".into()) && r.to("$4".into()) && (r.new.as_str(), r.p > 0.0) == ("$2", true));
        while r.p > 0.0 && r.new == "$2" {
            r.step(0.1);
        }
        assert_eq!((r.old.as_str(), r.new.as_str(), r.p), ("$2", "$4", 0.0));
        while r.step(0.1) {}
        assert_eq!((r.new.as_str(), r.p), ("$4", 1.0));
    }
}

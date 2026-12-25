//! 画图的底层：配色、文字缓存、画布、离屏图。

use crate::ffi::*;
use crate::store::fnv;
use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::ffi::{c_int, CStr};

pub struct Theme {
    pub page: u32,
    pub card: u32,
    pub ink: u32,
    pub ink2: u32,
    pub grid: u32,
    pub base: u32,
    pub border: (u32, f64),
    other: u32,
    /// [系列][从新到旧]：一个系列一个色相，相邻版本分得开；型号再多颜色也不会用完
    tint: [[u32; 4]; 11],
    pub heat: [u32; 7],
}
pub static LIGHT: Theme = Theme {
    page: 0xf9f9f9,
    card: 0xffffff,
    ink: 0x191919,
    ink2: 0x666666,
    grid: 0xe7e7e7,
    base: 0xc2c2c2,
    border: (0x0b0b0b, 0.10),
    other: 0x9a9a9a,
    tint: [
        [0x257de0, 0x00b894, 0x15509a, 0x7b95b8],
        [0xf47230, 0xa63c08, 0xf2a600, 0xd39a7c],
        [0xee7fac, 0xa8346a, 0xf3a6c8, 0xb98a9e],
        [0x008a17, 0x6cb52f, 0x0a5c24, 0x8cae88],
        [0x6a4ce2, 0xa479ee, 0x45309c, 0x9c92c4],
        [0x4a7f86, 0x8a6d3b, 0x5d6b7a, 0xa0a7ad],
        // GPT：Astra 红、Sol 金、Terra 土、Luna 月白、其余青
        [0xec4647, 0xf08a8a, 0x9c2526, 0xc99a9a],
        [0xd99400, 0xf0c040, 0x8f6200, 0xc9b27c],
        [0x8a6d3b, 0xb79a68, 0x5c4722, 0xb5a893],
        [0x8d9bc4, 0xb9c3df, 0x5f6c94, 0xa9adb9],
        [0x129fbb, 0x6cc7da, 0x0b6577, 0x8fb4bd],
    ],
    heat: [0xcce3fd, 0x9dc8f7, 0x6aabf1, 0x338ced, 0x2370cd, 0x1757ac, 0x0e3d7e],
};
pub static DARK: Theme = Theme {
    page: 0x0b0b0b,
    card: 0x191919,
    ink: 0xefefef,
    ink2: 0x9c9c9c,
    grid: 0x303030,
    base: 0x474747,
    border: (0xffffff, 0.10),
    other: 0x7a7a7a,
    tint: [
        [0x338ced, 0x00a888, 0x2f62c4, 0x6f86a8],
        [0xec7434, 0xb0410e, 0xd28e05, 0xb3866e],
        [0xe24d8b, 0x9c3a6b, 0xd98fb0, 0x967083],
        [0x0aac23, 0x7bb83e, 0x1f7a3a, 0x7e9a7b],
        [0x9887ef, 0x6a4ce2, 0xb99bf0, 0x8a82ab],
        [0x5f9aa2, 0xa88a55, 0x74879a, 0x8b9298],
        [0xeb6263, 0xa83c3d, 0xf0a0a0, 0x9a7272],
        [0xe0a020, 0xf2cf6a, 0x94690f, 0xa8956a],
        [0xb08d57, 0x7d6137, 0xd2b88c, 0x8f8470],
        [0xb4c0e4, 0x7f8db8, 0xd9e0f5, 0x858a9c],
        [0x2fb9cf, 0x1c7d8e, 0x86d9e8, 0x6d979f],
    ],
    heat: [0x0e3d7e, 0x1757ac, 0x2370cd, 0x338ced, 0x6aabf1, 0x9dc8f7, 0xcce3fd],
};
impl Theme {
    pub fn tint(&self, t: (u8, u8)) -> u32 {
        let Some(f) = self.tint.get(t.0 as usize) else { return self.other };
        let c = f[t.1 as usize % 4];
        if t.1 % 8 < 4 {
            return c;
        }
        // 第 5–8 种：同样的颜色往底色靠一半
        let half = |s: u32| ((c >> s & 255) + (self.card >> s & 255)) / 2 << s;
        half(16) | half(8) | half(0)
    }
}

pub fn mix(a: f64, b: f64, e: f64) -> f64 {
    a + (b - a) * e
}
pub fn ease(p: f64) -> f64 {
    1.0 - (1.0 - p).powi(3)
}
/// 冲过头一点再弹回来
pub fn back(p: f64) -> f64 {
    let q = p - 1.0;
    1.0 + 2.2 * q * q * q + 1.2 * q * q
}

pub type Box4 = [f64; 4];
pub fn within(r: &Box4, x: f64, y: f64) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}
pub fn meets(a: &Box4, b: &Box4) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// 一张离屏图，按屏幕缩放倍数存像素
pub struct Layer {
    pub surf: P,
    pub w: usize,
    pub h: usize,
}
impl Layer {
    pub fn new(w: f64, h: f64, scale: f64, opaque: bool) -> Self {
        let (pw, ph) = ((w * scale).ceil().max(1.0) as usize, (h * scale).ceil().max(1.0) as usize);
        // SAFETY: 尺寸为正；所有权归 Layer。
        unsafe {
            let surf = cairo_image_surface_create(opaque as c_int, pw as c_int, ph as c_int);
            cairo_surface_set_device_scale(surf, scale, scale);
            Layer { surf, w: pw, h: ph }
        }
    }
    /// 每帧都要整张贴到窗口 `win`（GdkWindow）上的图：像素放在和 X 服务器共用的内存里，贴的时候不用再拷一遍。
    /// 要不到共用内存就是普通的图
    pub fn shared(win: P, w: f64, h: f64, scale: f64) -> Self {
        let (pw, ph) = ((w * scale).ceil().max(1.0) as usize, (h * scale).ceil().max(1.0) as usize);
        // SAFETY: win 是已经显示的窗口；返回的图归 Layer。不合用（出错、行距对不上）就释放掉另建。
        unsafe {
            let surf = gdk_window_create_similar_image_surface(win, 0, pw as c_int, ph as c_int, 1);
            if !cairo_image_surface_get_data(surf).is_null() && cairo_image_surface_get_stride(surf) as usize == pw * 4 {
                cairo_surface_set_device_scale(surf, scale, scale);
                return Layer { surf, w: pw, h: ph };
            }
            cairo_surface_destroy(surf);
        }
        Layer::new(w, h, scale, false)
    }
    /// 旧图尺寸正好就接着用（内容由调用方整个盖掉）
    pub fn reuse(old: Option<Layer>, w: f64, h: f64, scale: f64) -> Self {
        let size = |v: f64| (v * scale).ceil().max(1.0) as usize;
        old.filter(|o| (o.w, o.h) == (size(w), size(h))).unwrap_or_else(|| Layer::new(w, h, scale, true))
    }
    pub fn draw(&self, f: impl FnOnce(P)) {
        unsafe {
            let cr = cairo_create(self.surf);
            f(cr);
            cairo_destroy(cr);
        }
    }
    pub fn paste(&self, cr: P, x: f64, y: f64) {
        unsafe {
            cairo_set_source_surface(cr, self.surf, x, y);
            cairo_paint(cr);
        }
    }
    /// 直接改像素（0x??RRGGBB，一行正好 w 个）
    pub fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: 32 位格式的 cairo 图，行距总是 w×4（下面核对）；图建失败时 data 为空，返回空切片。
        // 借用期间持有 &mut self，没有别的 cairo 操作；先 flush，改完由 dirty 通知。
        unsafe {
            cairo_surface_flush(self.surf);
            let p = cairo_image_surface_get_data(self.surf);
            if p.is_null() || cairo_image_surface_get_stride(self.surf) as usize != self.w * 4 {
                return &mut [];
            }
            std::slice::from_raw_parts_mut(p.cast(), self.w * self.h)
        }
    }
    pub fn dirty(&self) {
        unsafe { cairo_surface_mark_dirty(self.surf) }
    }
}
impl Drop for Layer {
    fn drop(&mut self) {
        unsafe { cairo_surface_destroy(self.surf) }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Al {
    L,
    C,
    R,
}

/// 排版结果、宽、高、基线
pub type Laid = (P, f64, f64, f64);

/// 排好版的文字。排版是画一帧里最贵的一步，同样的字只排一次。
pub struct Texts {
    ctx: P,
    attrs: P,
    font: P,
    pub done: RefCell<HashMap<u64, Laid>>,
}
impl Texts {
    pub fn new(cr: P, family: &CStr) -> Self {
        // SAFETY: cr 有效；创建的对象都在 Drop 里释放。
        unsafe {
            let attrs = pango_attr_list_new();
            pango_attr_list_insert(attrs, pango_attr_font_features_new(c"tnum=1".as_ptr()));
            Texts {
                ctx: pango_cairo_create_context(cr),
                attrs,
                font: pango_font_description_from_string(family.as_ptr()),
                done: RefCell::default(),
            }
        }
    }
    pub fn clear(&self) {
        for (_, (l, ..)) in self.done.borrow_mut().drain() {
            unsafe { g_object_unref(l) }
        }
    }
    pub fn trim(&self, most: usize) {
        if self.done.borrow().len() > most {
            self.clear();
        }
    }
    pub fn get(&self, s: &str, size: f64, bold: bool) -> Laid {
        let key = fnv(&[s.as_bytes(), &[(size * 4.0) as u8, bold as u8]]);
        if let Some(t) = self.done.borrow().get(&key) {
            return *t;
        }
        let (mut w, mut h) = (0, 0);
        // SAFETY: ctx、attrs、font 与 self 同寿命；layout 存进表里，由 clear 释放。
        let (l, base) = unsafe {
            let l = pango_layout_new(self.ctx);
            pango_font_description_set_absolute_size(self.font, size * 1024.0);
            pango_font_description_set_weight(self.font, if bold { 600 } else { 400 });
            pango_layout_set_attributes(l, self.attrs);
            pango_layout_set_font_description(l, self.font);
            pango_layout_set_text(l, s.as_ptr().cast(), s.len() as c_int);
            pango_layout_get_pixel_size(l, &mut w, &mut h);
            (l, pango_layout_get_baseline(l) as f64 / 1024.0)
        };
        let t = (l, w as f64, h as f64, base);
        self.done.borrow_mut().insert(key, t);
        t
    }
}
impl Drop for Texts {
    fn drop(&mut self) {
        self.clear();
        unsafe {
            g_object_unref(self.ctx);
            pango_attr_list_unref(self.attrs);
            pango_font_description_free(self.font);
        }
    }
}

pub struct Canvas<'a> {
    pub cr: P,
    pub texts: &'a Texts,
}
impl<'a> Canvas<'a> {
    pub fn new(cr: P, texts: &'a Texts) -> Self {
        unsafe { pango_cairo_update_context(cr, texts.ctx) };
        Canvas { cr, texts }
    }
    pub fn src(&self, c: u32, a: f64) {
        let f = |s: u32| ((c >> s) & 255) as f64 / 255.0;
        unsafe { cairo_set_source_rgba(self.cr, f(16), f(8), f(0), a) }
    }
    pub fn rect(&self, x: f64, y: f64, w: f64, h: f64, c: u32) {
        self.src(c, 1.0);
        unsafe {
            cairo_rectangle(self.cr, x, y, w, h);
            cairo_fill(self.cr);
        }
    }
    /// 四角半径：左上、右上、右下、左下
    pub fn path(&self, x: f64, y: f64, w: f64, h: f64, r: [f64; 4]) {
        let m = w.min(h) / 2.0;
        let r = r.map(|v| v.min(if r[2] == 0.0 { w.min(2.0 * h) / 2.0 } else { m }).max(0.0));
        unsafe {
            cairo_new_path(self.cr);
            cairo_arc(self.cr, x + r[0], y + r[0], r[0], PI, 1.5 * PI);
            cairo_arc(self.cr, x + w - r[1], y + r[1], r[1], -PI / 2.0, 0.0);
            cairo_arc(self.cr, x + w - r[2], y + h - r[2], r[2], 0.0, PI / 2.0);
            cairo_arc(self.cr, x + r[3], y + h - r[3], r[3], PI / 2.0, PI);
            cairo_close_path(self.cr);
        }
    }
    pub fn round(&self, x: f64, y: f64, w: f64, h: f64, r: f64, c: u32, a: f64) {
        self.path(x, y, w, h, [r; 4]);
        self.src(c, a);
        unsafe { cairo_fill(self.cr) }
    }
    pub fn card(&self, t: &Theme, x: f64, y: f64, w: f64, h: f64) {
        self.round(x, y, w, h, 10.0, t.card, 1.0);
        self.path(x + 0.5, y + 0.5, w - 1.0, h - 1.0, [9.5; 4]);
        self.src(t.border.0, t.border.1);
        unsafe {
            cairo_set_line_width(self.cr, 1.0);
            cairo_stroke(self.cr);
        }
    }
    pub fn hline(&self, x0: f64, x1: f64, y: f64, c: u32) {
        self.src(c, 1.0);
        let y = y.round() + 0.5;
        unsafe {
            cairo_set_line_width(self.cr, 1.0);
            cairo_move_to(self.cr, x0, y);
            cairo_line_to(self.cr, x1, y);
            cairo_stroke(self.cr);
        }
    }
    /// 超宽就从尾部截断，加省略号
    pub fn fit<'s>(&self, s: &'s str, size: f64, bold: bool, most: f64) -> std::borrow::Cow<'s, str> {
        if self.width(s, size, bold) <= most {
            return s.into();
        }
        let mut cut: String = s.into();
        while cut.pop().is_some() {
            let t = format!("{}…", cut.trim_end());
            if self.width(&t, size, bold) <= most {
                return t.into();
            }
        }
        s.into()
    }
    pub fn width(&self, s: &str, size: f64, bold: bool) -> f64 {
        self.texts.get(s, size, bold).1
    }
    /// 滚动的数字：old→new 每一位各自转过去，低位转得多。只由十个数字组成，每个字只排一次。y 是基线，p 是 0→1
    pub fn roll(&self, mut x: f64, y: f64, old: &str, new: &str, size: f64, c: u32, p: f64) {
        self.src(c, 1.0);
        let old: Vec<u8> = old.bytes().filter(u8::is_ascii_digit).collect();
        let n = new.bytes().filter(u8::is_ascii_digit).count();
        let (line, mut k) = (size * 1.25, 0);
        for (i, ch) in new.char_indices() {
            let show = |s: &str, dy: f64| {
                let (l, _, _, base) = self.texts.get(s, size, true);
                unsafe {
                    cairo_move_to(self.cr, x, if dy == 0.0 { (y - base).round() } else { y - base + dy });
                    pango_cairo_show_layout(self.cr, l);
                }
            };
            let s = &new[i..i + ch.len_utf8()];
            let w = self.texts.get(s, size, true).1;
            if let (Some(d), true) = (ch.to_digit(10), p < 1.0) {
                // 右对齐找旧的那一位；从左到右依次停下
                let from = (old.len() + k).checked_sub(n).and_then(|j| old.get(j)).map_or(0, |b| (b - b'0') as u32);
                let q = back((p * 1.5 - 0.5 * k as f64 / n.max(1) as f64).clamp(0.0, 1.0));
                let turn = (d + 10 - from) % 10 + if d != from { 10 * (k as u32).min(2) } else { 0 };
                let at = from as f64 + turn as f64 * q;
                let (lo, f) = (at.floor(), at - at.floor());
                let digit = |v: f64| &"0123456789"[v.rem_euclid(10.0) as usize..][..1];
                show(digit(lo), -f * line);
                if f > 0.0 {
                    show(digit(lo + 1.0), (1.0 - f) * line);
                }
            } else {
                show(s, 0.0);
            }
            k += ch.is_ascii_digit() as usize;
            x += w;
        }
    }
    /// y 是文字的垂直中心；返回宽度
    pub fn text(&self, x: f64, y: f64, s: &str, size: f64, bold: bool, c: u32, al: Al) -> f64 {
        let (layout, w, h, _) = self.texts.get(s, size, bold);
        let x = match al {
            Al::L => x,
            Al::C => x - w / 2.0,
            Al::R => x - w,
        };
        self.src(c, 1.0);
        unsafe {
            cairo_move_to(self.cr, x.round(), (y - h / 2.0).round());
            pango_cairo_show_layout(self.cr, layout);
        }
        w
    }

    // ---- 图表用的几种形状 ----
    pub fn fill(&self, c: u32, a: f64) {
        self.src(c, a);
        unsafe { cairo_fill(self.cr) }
    }
    pub fn stroke(&self, c: u32, a: f64, w: f64) {
        self.src(c, a);
        unsafe {
            cairo_set_line_width(self.cr, w);
            cairo_stroke(self.cr);
        }
    }
    pub fn begin(&self, x: f64, y: f64) {
        unsafe {
            cairo_new_path(self.cr);
            cairo_move_to(self.cr, x, y);
        }
    }
    pub fn line(&self, x: f64, y: f64) {
        unsafe { cairo_line_to(self.cr, x, y) }
    }
    /// 水平进、水平出的平滑曲线
    pub fn flow(&self, x0: f64, y0: f64, x1: f64, y1: f64) {
        let m = (x0 + x1) / 2.0;
        unsafe { cairo_curve_to(self.cr, m, y0, m, y1, x1, y1) }
    }
    pub fn close(&self) {
        unsafe { cairo_close_path(self.cr) }
    }
    /// 圆环的一块；角度从正上方顺时针
    pub fn sector(&self, c: (f64, f64), r: (f64, f64), a: (f64, f64)) {
        let q = PI / 2.0;
        unsafe {
            cairo_new_path(self.cr);
            cairo_arc(self.cr, c.0, c.1, r.1, a.0 - q, a.1 - q);
            cairo_arc_negative(self.cr, c.0, c.1, r.0, a.1 - q, a.0 - q);
            cairo_close_path(self.cr);
        }
    }
    pub fn clip(&self, r: &Box4) {
        unsafe {
            cairo_save(self.cr);
            cairo_rectangle(self.cr, r[0], r[1], r[2], r[3]);
            cairo_clip(self.cr);
        }
    }
    pub fn unclip(&self) {
        unsafe { cairo_restore(self.cr) }
    }
}

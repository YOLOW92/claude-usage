//! 标题栏上的按钮。外观（底色、悬停、间距、颜色）全由系统主题的 CSS 决定，只有图形自己画：
//! 用主题图标的话，GTK 会为这几个 SVG 起一个沙箱进程来解码，启动多花约 50 毫秒，常驻也多约 6 MB。

use crate::ffi::*;
use crate::ui::{connect, connect_with};
use std::cell::Cell;
use std::ffi::{c_char, c_int, CStr};
use std::ptr::{null, null_mut};

/// 图形编号，随 draw 信号的 user_data 传回来
pub type Icon = usize;
const MINIMIZE: Icon = 0;
const MAXIMIZE: Icon = 1;
const CLOSE: Icon = 2;
pub const REFRESH: Icon = 3;

/// 在 16×16 的格子里画，形状和 Ubuntu 自带的 Yaru 图标一致
unsafe extern "C" fn draw(area: P, cr: P, icon: P) -> c_int {
    let mut c = [0.0; 4];
    gtk_style_context_get_color(gtk_widget_get_style_context(area), gtk_widget_get_state_flags(area), &mut c);
    cairo_translate(cr, ((gtk_widget_get_allocated_width(area) - 16) / 2) as f64, ((gtk_widget_get_allocated_height(area) - 16) / 2) as f64);
    cairo_set_source_rgba(cr, c[0], c[1], c[2], c[3]);
    // 边长 s、线宽 1 的方框
    let frame = |x: f64, y: f64, s: f64| cairo_rectangle(cr, x + 0.5, y + 0.5, s - 1.0, s - 1.0);
    cairo_set_line_width(cr, 1.0);
    match icon as Icon {
        MINIMIZE => {
            cairo_rectangle(cr, 4.0, 10.0, 8.0, 1.0);
            cairo_fill(cr);
        }
        MAXIMIZE if gtk_window_is_maximized(gtk_widget_get_toplevel(area)) != 0 => {
            frame(4.0, 6.0, 6.0);
            cairo_stroke(cr);
            cairo_set_source_rgba(cr, c[0], c[1], c[2], c[3] * 0.5);
            cairo_move_to(cr, 6.0, 4.5);
            cairo_line_to(cr, 11.5, 4.5);
            cairo_line_to(cr, 11.5, 10.0);
            cairo_stroke(cr);
        }
        MAXIMIZE => {
            frame(4.0, 4.0, 8.0);
            cairo_stroke(cr);
        }
        CLOSE => {
            cairo_set_line_width(cr, 1.25);
            for (a, b) in [(4.35, 11.65), (11.65, 4.35)] {
                cairo_move_to(cr, a, 4.35);
                cairo_line_to(cr, b, 11.65);
            }
            cairo_stroke(cr);
        }
        _ => {
            // 缺口朝右的圆弧，加右上角的箭头
            cairo_arc(cr, 8.0, 8.0, 6.5, 0.61, -0.61);
            cairo_stroke(cr);
            for (i, (x, y)) in [(13.9, 1.3), (10.6, 4.6), (15.3, 6.0)].into_iter().enumerate() {
                if i == 0 { cairo_move_to(cr, x, y) } else { cairo_line_to(cr, x, y) }
            }
            cairo_close_path(cr);
            cairo_fill(cr);
        }
    }
    0
}

pub unsafe fn button(icon: Icon, class: &CStr) -> P {
    let (b, area) = (gtk_button_new(), gtk_drawing_area_new());
    gtk_widget_set_size_request(area, 16, 16);
    // SAFETY: 回调签名与 draw 信号一致；user_data 只是个编号，不当指针用。
    connect_with(area, c"draw", draw as *const (), icon as P);
    gtk_container_add(b, area);
    gtk_style_context_add_class(gtk_widget_get_style_context(b), class.as_ptr());
    b
}

unsafe extern "C" fn on_control(b: P, icon: P) {
    let win = gtk_widget_get_toplevel(b);
    match icon as Icon {
        MINIMIZE => gtk_window_iconify(win),
        MAXIMIZE if gtk_window_is_maximized(win) != 0 => gtk_window_unmaximize(win),
        MAXIMIZE => gtk_window_maximize(win),
        _ => gtk_window_close(win),
    }
}

thread_local!(static SIDES: Cell<[P; 2]> = const { Cell::new([null_mut(); 2]) });

/// 按系统设置的顺序和左右位置摆最小化、最大化、关闭；设置变了就重摆
unsafe extern "C" fn arrange(set: P, _: P, _: P) {
    let mut s: *mut c_char = null_mut();
    g_object_get(set, c"gtk-decoration-layout".as_ptr(), &mut s, null::<c_char>());
    let all = if s.is_null() { ":close".into() } else { CStr::from_ptr(s).to_string_lossy().into_owned() };
    g_free(s.cast());
    unsafe extern "C" fn drop_child(w: P, _: P) {
        gtk_widget_destroy(w);
    }
    for (i, names) in all.split(':').take(2).enumerate() {
        let side = SIDES.get()[i];
        if side.is_null() {
            return; // 窗口已关
        }
        gtk_container_foreach(side, drop_child, null_mut());
        if i == 1 {
            // GTK 自带的标题栏在按钮组和左边的控件之间也放一根分隔线，显不显由主题定
            let line = gtk_separator_new(1);
            gtk_style_context_add_class(gtk_widget_get_style_context(line), c"titlebutton".as_ptr());
            gtk_container_add(side, line);
        }
        for name in names.split(',') {
            let (icon, class) = match name.trim() {
                "minimize" => (MINIMIZE, c"minimize"),
                "maximize" => (MAXIMIZE, c"maximize"),
                "close" => (CLOSE, c"close"),
                _ => continue,
            };
            let b = button(icon, c"titlebutton");
            gtk_style_context_add_class(gtk_widget_get_style_context(b), class.as_ptr());
            gtk_widget_set_can_focus(b, 0);
            gtk_widget_set_valign(b, 3);
            connect_with(b, c"clicked", on_control as *const (), icon as P);
            gtk_container_add(side, b);
        }
        gtk_widget_show_all(side);
    }
}

/// 窗口关了：之后再来的设置通知不能碰这些控件
pub fn forget() {
    SIDES.set([null_mut(); 2]);
}

pub unsafe fn controls(bar: P) {
    let sides = [gtk_box_new(0, 6), gtk_box_new(0, 6)];
    SIDES.set(sides);
    gtk_header_bar_pack_start(bar, sides[0]);
    gtk_header_bar_pack_end(bar, sides[1]);
    let set = gtk_settings_get_default();
    connect(set, c"notify::gtk-decoration-layout", arrange as *const ());
    arrange(set, null_mut(), null_mut());
}

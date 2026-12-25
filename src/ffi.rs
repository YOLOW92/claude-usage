//! 用到的 GTK3 / cairo / pango 接口，手写声明（本机没有开发包）。

use std::ffi::{c_char, c_double, c_int, c_uint, c_ulong, c_void, CString};

pub type P = *mut c_void;
pub type Cb = Option<unsafe extern "C" fn()>;

extern "C" {
    // glib / gobject / gio
    pub fn g_set_prgname(s: *const c_char);
    pub fn g_set_application_name(s: *const c_char);
    pub fn g_signal_connect_data(o: P, sig: *const c_char, f: Cb, data: P, d: Cb, flags: c_int) -> c_ulong;
    pub fn g_timeout_add(ms: c_uint, f: unsafe extern "C" fn(P) -> c_int, data: P) -> c_uint;
    pub fn g_object_get(o: P, name: *const c_char, ...);
    pub fn g_object_unref(o: P);
    pub fn g_free(p: P);
    pub fn g_application_run(app: P, argc: c_int, argv: *mut *mut c_char) -> c_int;
    // gtk / gdk
    pub fn g_idle_add_full(prio: c_int, f: unsafe extern "C" fn(P) -> c_int, data: P, d: Cb) -> c_uint;
    pub fn g_io_extension_point_register(name: *const c_char) -> P;
    pub fn g_io_module_new(file: *const c_char) -> P;
    pub fn g_type_module_use(m: P) -> c_int;
    pub fn gtk_window_iconify(w: P);
    pub fn gtk_window_maximize(w: P);
    pub fn gtk_window_unmaximize(w: P);
    pub fn gtk_window_is_maximized(w: P) -> c_int;
    pub fn gtk_window_close(w: P);
    pub fn gtk_header_bar_pack_start(b: P, w: P);
    pub fn gtk_box_new(vertical: c_int, gap: c_int) -> P;
    pub fn gtk_container_foreach(b: P, f: unsafe extern "C" fn(P, P), data: P);
    pub fn gtk_widget_destroy(w: P);
    pub fn gtk_button_new() -> P;
    pub fn gtk_button_new_with_label(s: *const c_char) -> P;
    pub fn gtk_button_set_label(b: P, s: *const c_char);
    pub fn gtk_separator_new(vertical: c_int) -> P;
    pub fn gtk_widget_set_can_focus(w: P, v: c_int);
    pub fn gtk_widget_set_valign(w: P, v: c_int);
    pub fn gtk_widget_get_toplevel(w: P) -> P;
    pub fn gtk_widget_get_style_context(w: P) -> P;
    pub fn gtk_widget_get_state_flags(w: P) -> c_uint;
    pub fn gtk_style_context_add_class(c: P, s: *const c_char);
    pub fn gtk_style_context_get_color(c: P, state: c_uint, rgba: *mut [c_double; 4]);
    pub fn gtk_application_new(id: *const c_char, flags: c_int) -> P;
    pub fn gtk_application_window_new(app: P) -> P;
    pub fn gtk_application_get_active_window(app: P) -> P;
    pub fn gtk_window_set_title(w: P, s: *const c_char);
    pub fn gtk_window_set_default_size(w: P, x: c_int, y: c_int);
    pub fn gtk_window_set_titlebar(w: P, t: P);
    pub fn gtk_window_present(w: P);
    pub fn gtk_window_is_active(w: P) -> c_int;
    pub fn gtk_header_bar_new() -> P;
    pub fn gtk_header_bar_set_title(b: P, s: *const c_char);
    pub fn gtk_header_bar_set_subtitle(b: P, s: *const c_char);
    pub fn gtk_header_bar_pack_end(b: P, w: P);
    pub fn gtk_widget_set_tooltip_text(w: P, s: *const c_char);
    pub fn gtk_scrolled_window_new(h: P, v: P) -> P;
    pub fn gtk_scrolled_window_set_policy(w: P, h: c_int, v: c_int);
    pub fn gtk_container_add(c: P, w: P);
    pub fn gtk_drawing_area_new() -> P;
    pub fn gtk_widget_add_events(w: P, m: c_int);
    pub fn gtk_widget_set_size_request(w: P, x: c_int, y: c_int);
    pub fn gtk_widget_get_allocated_width(w: P) -> c_int;
    pub fn gtk_widget_get_allocated_height(w: P) -> c_int;
    pub fn gtk_widget_queue_draw(w: P);
    pub fn gtk_widget_queue_draw_area(w: P, x: c_int, y: c_int, ww: c_int, h: c_int);
    pub fn gtk_widget_get_scale_factor(w: P) -> c_int;
    pub fn gtk_window_get_size(w: P, x: *mut c_int, y: *mut c_int);
    pub fn gtk_widget_add_tick_callback(w: P, f: unsafe extern "C" fn(P, P, P) -> c_int, data: P, d: Cb) -> c_uint;
    pub fn gdk_frame_clock_get_frame_time(c: P) -> i64;
    pub fn gtk_widget_show_all(w: P);
    pub fn gtk_widget_get_window(w: P) -> P;
    pub fn gtk_settings_get_default() -> P;
    pub fn gdk_event_get_coords(e: P, x: *mut c_double, y: *mut c_double) -> c_int;
    pub fn gdk_event_get_button(e: P, b: *mut c_uint) -> c_int;
    pub fn gdk_event_get_keyval(e: P, k: *mut c_uint) -> c_int;
    pub fn gdk_cursor_new_from_name(d: P, s: *const c_char) -> P;
    pub fn gdk_display_get_default() -> P;
    pub fn gdk_window_set_cursor(w: P, c: P);
    // cairo
    pub fn cairo_image_surface_create(f: c_int, w: c_int, h: c_int) -> P;
    pub fn gdk_window_create_similar_image_surface(win: P, f: c_int, w: c_int, h: c_int, scale: c_int) -> P;
    pub fn cairo_surface_write_to_png(s: P, f: *const c_char) -> c_int;
    pub fn cairo_create(s: P) -> P;
    pub fn cairo_destroy(c: P);
    pub fn cairo_surface_destroy(s: P);
    pub fn cairo_set_source_rgba(c: P, r: c_double, g: c_double, b: c_double, a: c_double);
    pub fn cairo_new_path(c: P);
    pub fn cairo_close_path(c: P);
    pub fn cairo_move_to(c: P, x: c_double, y: c_double);
    pub fn cairo_line_to(c: P, x: c_double, y: c_double);
    pub fn cairo_arc(c: P, x: c_double, y: c_double, r: c_double, a: c_double, b: c_double);
    pub fn cairo_rectangle(c: P, x: c_double, y: c_double, w: c_double, h: c_double);
    pub fn cairo_fill(c: P);
    pub fn cairo_stroke(c: P);
    pub fn cairo_clip(c: P);
    pub fn cairo_save(c: P);
    pub fn cairo_restore(c: P);
    pub fn cairo_translate(c: P, x: c_double, y: c_double);
    pub fn cairo_curve_to(c: P, x1: c_double, y1: c_double, x2: c_double, y2: c_double, x3: c_double, y3: c_double);
    pub fn cairo_arc_negative(c: P, x: c_double, y: c_double, r: c_double, a: c_double, b: c_double);
    pub fn cairo_image_surface_get_data(s: P) -> *mut u8;
    pub fn cairo_image_surface_get_stride(s: P) -> c_int;
    pub fn cairo_surface_flush(s: P);
    pub fn cairo_surface_mark_dirty(s: P);
    pub fn cairo_clip_extents(c: P, x0: *mut c_double, y0: *mut c_double, x1: *mut c_double, y1: *mut c_double);
    pub fn cairo_paint(c: P);
    pub fn cairo_set_source_surface(c: P, s: P, x: c_double, y: c_double);
    pub fn cairo_surface_set_device_scale(s: P, x: c_double, y: c_double);
    pub fn cairo_set_line_width(c: P, w: c_double);
    // pango
    pub fn pango_cairo_create_context(c: P) -> P;
    pub fn pango_cairo_update_context(c: P, x: P);
    pub fn pango_layout_new(x: P) -> P;
    pub fn pango_cairo_show_layout(c: P, l: P);
    pub fn pango_layout_set_text(l: P, s: *const c_char, n: c_int);
    pub fn pango_layout_set_font_description(l: P, d: P);
    pub fn pango_layout_set_attributes(l: P, a: P);
    pub fn pango_layout_get_pixel_size(l: P, w: *mut c_int, h: *mut c_int);
    pub fn pango_layout_get_baseline(l: P) -> c_int;
    pub fn pango_font_description_from_string(s: *const c_char) -> P;
    pub fn pango_font_description_free(d: P);
    pub fn pango_font_description_set_absolute_size(d: P, s: c_double);
    pub fn pango_font_description_set_weight(d: P, w: c_int);
    pub fn pango_attr_list_new() -> P;
    pub fn pango_attr_list_unref(a: P);
    pub fn pango_attr_list_insert(a: P, x: P);
    pub fn pango_attr_font_features_new(s: *const c_char) -> P;
}

pub fn c(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

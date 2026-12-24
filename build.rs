//! 本机没有装 GTK 开发包，只有运行库；在 OUT_DIR 里建一组链接名指向它们，不需要 sudo。
use std::{env, fs, os::unix::fs::symlink, path::Path};

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let dirs = ["/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib"];
    for (name, so) in [
        ("gtk-3", "libgtk-3.so.0"),
        ("gdk-3", "libgdk-3.so.0"),
        ("cairo", "libcairo.so.2"),
        ("pango-1.0", "libpango-1.0.so.0"),
        ("pangocairo-1.0", "libpangocairo-1.0.so.0"),
        ("gobject-2.0", "libgobject-2.0.so.0"),
        ("glib-2.0", "libglib-2.0.so.0"),
        ("gio-2.0", "libgio-2.0.so.0"),
    ] {
        let real = dirs.iter().map(|d| Path::new(d).join(so)).find(|p| p.exists());
        let real = real.unwrap_or_else(|| panic!("找不到 {so}"));
        let link = Path::new(&out).join(format!("lib{name}.so"));
        let _ = fs::remove_file(&link);
        symlink(real, link).unwrap();
        println!("cargo:rustc-link-lib=dylib={name}");
    }
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rerun-if-changed=build.rs");
}

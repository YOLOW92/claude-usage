mod charts;
mod codex;
mod day;
mod float;
mod hole;
mod live;
mod look;
mod pace;
mod fx;
mod gfx;
mod json;
mod lang;
mod price;
mod scan;
mod seen;
mod store;
mod tags;
mod bar;
mod ffi;
mod ui;
mod view;
mod walk;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use store::Db;

pub fn now() -> u64 {
    (SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64 + clock_shift()) as u64
}

/// 测试用：CLAUDE_USAGE_NOW 给出启动那一刻的假时间（1970 年起的秒数）。
/// 只在另外指定了存档目录时才认，免得假时间写进真的存档。
pub fn clock_shift() -> i64 {
    static SHIFT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *SHIFT.get_or_init(|| {
        let fake = std::env::var("CLAUDE_USAGE_NOW").ok().filter(|_| std::env::var_os("CLAUDE_USAGE_DATA").is_some());
        let real = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
        fake.and_then(|v| v.parse::<i64>().ok()).map_or(0, |v| v - real)
    })
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn root() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude")).join("projects")
}

pub fn db_path() -> PathBuf {
    let d = std::env::var_os("CLAUDE_USAGE_DATA").map(PathBuf::from).unwrap_or_else(|| {
        assert!(!cfg!(test), "测试不许碰真实存档");
        home().join(".local/share/claude-usage")
    });
    let _ = std::fs::create_dir_all(&d);
    d.join("usage.db")
}

/// 目录缓存各用各的：usage.dirs、usage-codex.dirs、usage-codex-old.dirs
pub fn sources(db: &Path) -> [scan::Source; 3] {
    let [now, old] = codex::roots(&home());
    [(root(), "usage.dirs", false), (now, "usage-codex.dirs", true), (old, "usage-codex-old.dirs", true)]
        .map(|(root, cache, codex)| scan::Source { root, cache: db.with_file_name(cache), codex })
}

/// 提前读好的存档，和读之前文件的修改时间
pub struct Saved {
    pub db: Db,
    stamp: Option<SystemTime>,
}

fn stamp(p: &Path) -> Option<SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

pub fn load() -> Result<Saved, String> {
    let path = db_path();
    let stamp = stamp(&path);
    Ok(Saved { db: Db::load(&path)?, stamp })
}

/// 读存档、扫新增、写回。读取位置和去重编号用完就丢，不留在内存里。
/// 给了提前读好的存档、文件又没被别的进程改过，就不再读一遍。
pub fn refresh(saved: Option<Saved>) -> Result<Db, String> {
    let mut db = refresh_keep(saved)?;
    db.files = Default::default();
    db.seen = Default::default();
    Ok(db)
}

/// 同上，但读取位置和去重编号留着
pub fn refresh_keep(saved: Option<Saved>) -> Result<Db, String> {
    let path = db_path();
    let lock = scan::lock(&path.with_extension("lock"))?;
    let mut db = match saved {
        Some(s) if s.stamp == stamp(&path) => s.db,
        _ => Db::load(&path)?,
    };
    let now = now();
    if lock.is_some() && scan::update_all(&sources(&path), &mut db, now)? {
        db.save(&path, now, view::utc_offset())?;
    }
    Ok(db)
}

fn print_text() -> Result<(), String> {
    let db = refresh(None)?;
    let off = view::utc_offset();
    let mut m = std::collections::BTreeMap::<(i64, String), ([u64; 5], f64)>::new();
    for (k, t) in &db.rows {
        let name = &db.models[k.model as usize];
        // 整天行记的是本地 0 点向下取整的小时，按正午算才不会因为半小时时区或换了时区落到前一天
        let noon = if k.flags & store::DAY != 0 { 43_200 } else { 0 };
        let e = m.entry(((k.hour as i64 * 3600 + noon + off).div_euclid(86_400), price::display(name))).or_default();
        e.0.iter_mut().zip(t).for_each(|(a, b)| *a += b);
        e.1 += price::cost(name, k.flags, t);
    }
    println!("date\tmodel\tinput\toutput\tcache_5m\tcache_1h\tcache_read\tusd");
    for ((d, name), (t, c)) in m {
        let (y, mo, da) = scan::civil(d);
        println!("{y}-{mo:02}-{da:02}\t{name}\t{}\t{}\t{}\t{}\t{}\t{c:.2}", t[0], t[1], t[2], t[3], t[4]);
    }
    Ok(())
}

fn main() {
    lang::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        None => {
            ui::run();
            Ok(())
        }
        Some("--text") => print_text(),
        Some("--float") => float::run(args.iter().any(|a| a == "--stats")),
        Some("--float-check") => live::check(),
        Some("--bench") => ui::bench(&args[1..]),
        Some("--png") if args.len() >= 2 => ui::png(&args[1..]),
        _ => Err(lang::tr("用法：claude-usage [--text | --float [--stats]]", "Usage: claude-usage [--text | --float [--stats]]").into()),
    };
    if let Err(e) = r {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

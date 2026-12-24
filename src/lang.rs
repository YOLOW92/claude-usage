//! 界面语言：中文或英文。跟随系统，窗口右上角可以切换，选择记在存档目录的 `lang` 里。

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static EN: AtomicBool = AtomicBool::new(false);

pub fn en() -> bool {
    EN.load(Relaxed)
}
pub fn set(en: bool) {
    EN.store(en, Relaxed);
}

/// 同一句话的中英文，按当前语言取一个
pub fn tr(zh: &'static str, english: &'static str) -> &'static str {
    if en() { english } else { zh }
}

/// `trf!("中文 {}", "English {}", 参数…)`
#[macro_export]
macro_rules! trf {
    ($zh:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::lang::en() { format!($en $(, $a)*) } else { format!($zh $(, $a)*) }
    };
}

fn file() -> std::path::PathBuf {
    crate::db_path().with_file_name("lang")
}

/// 启动时定语言：环境变量 CLAUDE_USAGE_LANG，其次上次的选择，最后看系统
pub fn init() {
    let var = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    let pick = var("CLAUDE_USAGE_LANG").or_else(|| std::fs::read_to_string(file()).ok()).or_else(|| ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(var));
    set(!pick.is_some_and(|l| l.trim().to_lowercase().starts_with("zh")));
}

pub fn toggle() {
    set(!en());
    let _ = std::fs::write(file(), tr("zh\n", "en\n"));
}

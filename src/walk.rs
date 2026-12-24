//! 找出哪些 *.jsonl 变了。
//!
//! 往已有文件里追加不会改动目录的时间，所以每个文件每次都要 stat；但目录里有哪些文件，
//! 只在增删改名时才变，那一定会更新目录的 ctime（不像 mtime，用户程序改不了它）。
//! 把每个目录的 ctime 和文件名记在 `usage.dirs` 里，没变的目录就不用打开和列举。
//! 这个文件只是缓存：坏了、丢了、过了一天，都重新列一遍。

use crate::store::{checked, checksum, fnv, Files, Rd};
use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_uint, OsStr};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

const MAGIC: &[u8; 8] = b"CUDIRS01";
/// 缓存最多信这么久
const MAX_AGE: u64 = 86_400;
const WORKERS: usize = 4;

/// 内核的 struct statx，只列用到的字段
#[repr(C)]
#[derive(Default)]
struct Statx {
    _a: [u32; 7],
    mode: u16,
    _b: u16,
    ino: u64,
    size: u64,
    _c: [u64; 6],
    ctime: u64,
    ctime_ns: u32,
    _p: u32,
    mtime: i64,
    _d: [u32; 4],
    dev: [u32; 2],
    _e: [u64; 14],
}
const _: () = assert!(size_of::<Statx>() == 256);

extern "C" {
    fn statx(dir: c_int, path: *const c_char, flags: c_int, mask: c_uint, out: *mut Statx) -> c_int;
}

/// 相对 `root` 查一个路径，不跟随符号链接；比每次都从 / 走全路径省四分之一。`path` 以 NUL 结尾。
fn stat(root: &File, path: &[u8]) -> Option<Statx> {
    assert_eq!(path.last(), Some(&0));
    let mut s = Statx::default();
    // SAFETY: path 以 NUL 结尾，s 与内核的 256 字节布局一致；0x100 是 AT_SYMLINK_NOFOLLOW，0x7ff 是基本字段。
    (unsafe { statx(root.as_raw_fd(), path.as_ptr().cast(), 0x100, 0x7ff, &mut s) } == 0).then_some(s)
}

/// 一个目录和它里面的 *.jsonl
#[derive(Clone, Default)]
struct Dir<'a> {
    /// 列举之前的 (设备, inode, ctime)；0 表示不能信
    sig: u64,
    /// 相对根目录，根目录是空
    path: Cow<'a, [u8]>,
    /// 依次是：全路径哈希（8 字节）、名字长度（1 字节）、名字
    files: Cow<'a, [u8]>,
}

fn entries(mut b: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let (head, rest) = b.split_at_checked(9)?;
        let (name, rest) = rest.split_at_checked(head[8] as usize)?;
        b = rest;
        Some((u64::from_le_bytes(head[..8].try_into().unwrap()), name))
    })
}

pub struct Todo {
    pub path: PathBuf,
    pub key: u64,
    /// 上次读到的位置
    pub old: u64,
    pub size: u64,
}

pub struct Walk<'a> {
    dirs: Vec<Dir<'a>>,
    /// 上次完整列举的时间
    listed: u64,
    /// 目录有变动，缓存该重写
    changed: bool,
    /// 找到的文件数，和其中存档里已有的
    pub found: usize,
    pub known: usize,
    /// 大小和已读位置不同的文件
    pub todo: Vec<Todo>,
    /// `since` 之后改过的文件
    pub recent: Vec<Recent>,
}

pub struct Recent {
    pub path: PathBuf,
    pub key: u64,
    pub size: u64,
    pub mtime: i64,
}

struct Walker<'a> {
    root: &'a Path,
    fd: File,
    now: u64,
    since: i64,
    files: &'a Files,
    old: Vec<Dir<'a>>,
    /// `old` 里的路径，有目录变动时才建
    paths: OnceLock<HashSet<Cow<'a, [u8]>>>,
}

/// `cache` 是上次 `Walk::cache` 的内容，没有就给空的。根目录打不开返回 None。
pub fn walk<'a>(root: &'a Path, cache: &'a [u8], files: &'a Files, now: u64) -> Option<Walk<'a>> {
    walk_since(root, cache, files, now, i64::MAX)
}

/// 顺便列出 `since` 秒以来改过的文件
pub fn walk_since<'a>(root: &'a Path, cache: &'a [u8], files: &'a Files, now: u64, since: i64) -> Option<Walk<'a>> {
    let fd = File::open(root).ok()?;
    let (listed, old) = parse(root, cache, now)
        .unwrap_or_else(|| (now, vec![Dir::default()]));
    let w = Walker { root, fd, now, since, files, paths: OnceLock::new(), old };
    let empty = || Walk { dirs: Vec::new(), listed, changed: false, found: 0, known: 0, todo: Vec::new(), recent: Vec::new() };
    let all = Mutex::new(empty());
    let at = AtomicUsize::new(0);
    let work = || {
        let mut part = empty();
        let mut path = Vec::with_capacity(256);
        loop {
            let i = at.fetch_add(16, Relaxed);
            let Some(some) = w.old.get(i..(i + 16).min(w.old.len())).filter(|s| !s.is_empty()) else { break };
            some.iter().for_each(|d| w.visit(d.clone(), &mut path, &mut part));
        }
        let mut all = all.lock().unwrap();
        all.dirs.append(&mut part.dirs);
        all.todo.append(&mut part.todo);
        all.recent.append(&mut part.recent);
        all.changed |= part.changed;
        all.found += part.found;
        all.known += part.known;
    };
    std::thread::scope(|s| {
        (1..WORKERS.min(w.old.len().div_ceil(64))).for_each(|_| _ = s.spawn(work));
        work();
    });
    Some(all.into_inner().unwrap())
}

impl<'a> Walker<'a> {
    /// `path` 只是反复用的缓冲区
    fn visit(&self, mut d: Dir<'a>, path: &mut Vec<u8>, out: &mut Walk<'a>) {
        path.clear();
        path.extend_from_slice(if d.path.is_empty() { b"." } else { &d.path });
        path.push(0);
        let Some(st) = stat(&self.fd, path).filter(|s| s.mode & 0o170000 == 0o040000) else {
            out.changed = true; // 目录没了
            return;
        };
        // 刚变过的目录可能在同一个时间刻度里再变，先不信
        let sig = if st.ctime + 2 > self.now { 0 } else { signature(&st) };
        let mut subs = Vec::new();
        if sig == 0 || sig != d.sig {
            let files = self.list(&d.path, &mut subs);
            let sig = if files.is_some() { sig } else { 0 };
            let files = files.unwrap_or_default();
            out.changed |= sig != d.sig || files != *d.files;
            d = Dir { sig, path: d.path, files: Cow::Owned(files) };
        }
        path.pop();
        path.push(b'/');
        let len = path.len();
        for (key, name) in entries(&d.files) {
            path.truncate(len);
            path.extend_from_slice(name);
            path.push(0);
            let Some(st) = stat(&self.fd, path) else { continue };
            let old = self.files.get(&key);
            out.found += 1;
            out.known += old.is_some() as usize;
            let old = old.copied().unwrap_or(0);
            if st.mtime >= self.since {
                out.recent.push(Recent { path: self.full(&d.path).join(OsStr::from_bytes(name)), key, size: st.size, mtime: st.mtime });
            }
            if st.size != old {
                out.todo.push(Todo { path: self.full(&d.path).join(OsStr::from_bytes(name)), key, old, size: st.size });
            }
        }
        out.dirs.push(d);
        for sub in subs {
            let paths = self.paths.get_or_init(|| self.old.iter().map(|d| d.path.clone()).collect());
            if !paths.contains(&sub[..]) {
                self.visit(Dir { path: Cow::Owned(sub), ..Dir::default() }, path, out);
            }
        }
    }

    fn full(&self, dir: &[u8]) -> PathBuf {
        if dir.is_empty() { self.root.to_path_buf() } else { self.root.join(OsStr::from_bytes(dir)) }
    }

    /// 列出一个目录：返回 `Dir::files`，子目录（相对根目录）放进 `subs`
    fn list(&self, dir: &[u8], subs: &mut Vec<Vec<u8>>) -> Option<Vec<u8>> {
        let mut files = Vec::new();
        for e in fs::read_dir(self.full(dir)).ok()?.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name();
            let bytes = name.as_bytes();
            // 工具输出目录里只有正文，几万个文件，跳过
            if ft.is_dir() && name != "tool-results" {
                subs.push(if dir.is_empty() { bytes.to_vec() } else { [dir, b"/", bytes].concat() });
            } else if ft.is_file() && (name.as_bytes().ends_with(b".jsonl") || name.as_bytes().ends_with(b".jsonl.zst")) {
                let Ok(len) = u8::try_from(bytes.len()) else { continue };
                files.extend_from_slice(&fnv(&[e.path().as_os_str().as_bytes()]).to_le_bytes());
                files.push(len);
                files.extend_from_slice(bytes);
            }
        }
        Some(files)
    }
}

fn signature(s: &Statx) -> u64 {
    let dev = (s.dev[0] as u64) << 32 | s.dev[1] as u64;
    [dev, s.ino, s.ctime, s.ctime_ns as u64].iter().fold(1, |h: u64, v| (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29)) | 1
}

impl Walk<'_> {
    pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.dirs.iter().flat_map(|d| entries(&d.files)).map(|e| e.0)
    }

    /// 所有目录，相对根目录；根目录是空
    pub fn dirs(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.dirs.iter().map(|d| &d.path[..])
    }

    /// 该写回的缓存内容；没变就是 None
    pub fn cache(&self, root: &Path) -> Option<Vec<u8>> {
        if !self.changed {
            return None;
        }
        let mut o = MAGIC.to_vec();
        o.extend_from_slice(&self.listed.to_le_bytes());
        o.extend_from_slice(&fnv(&[root.as_os_str().as_bytes()]).to_le_bytes());
        for d in &self.dirs {
            o.extend_from_slice(&d.sig.to_le_bytes());
            for part in [&d.path, &d.files] {
                o.extend_from_slice(&(part.len() as u64).to_le_bytes());
                o.extend_from_slice(part);
            }
        }
        let c = checksum(&o);
        o.extend_from_slice(&c.to_le_bytes());
        Some(o)
    }
}

/// 返回上次完整列举的时间和各个目录。只用于同一个根目录，时间不对也不用。
fn parse<'a>(root: &Path, cache: &'a [u8], now: u64) -> Option<(u64, Vec<Dir<'a>>)> {
    let mut r = Rd(checked(cache)?);
    if r.take(8)? != MAGIC {
        return None;
    }
    let listed = r.u64()?;
    if listed > now || now - listed > MAX_AGE || r.u64()? != fnv(&[root.as_os_str().as_bytes()]) {
        return None;
    }
    let mut dirs = Vec::with_capacity(1024);
    while !r.0.is_empty() {
        let sig = r.u64()?;
        let mut part = || {
            let n = r.u64()?;
            r.take(n as usize).map(Cow::Borrowed)
        };
        dirs.push(Dir { sig, path: part()?, files: part()? });
    }
    (!dirs.is_empty()).then_some((listed, dirs))
}

//! 实时用量：建立今天的会话表，之后只靠内核通知更新，不轮询。
//!
//! 一个 epoll 管三样东西：inotify（日志、会话状态、系统时区）、到零点的定时器、正在跑的进程（退出即知）。
//! 都没动静就一次也不醒。

use crate::codex::Follow;
use crate::day::{id_of, Day, NONE};
use crate::json;
use crate::look;
use crate::pace::Pace;
use crate::scan::{self, Buf, Event};
use crate::seen::{Known, Msg, Seen};
use crate::store::{fnv, Files};
use crate::view::{self, Range, Tool, Val};
use crate::walk::{walk_since, Recent};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_long, c_void, CString, OsStr};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

/// x86-64 上内核要求 12 字节紧排，别的架构是自然对齐
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy)]
struct Ready {
    events: u32,
    data: u64,
}
extern "C" {
    fn inotify_init1(f: c_int) -> c_int;
    fn inotify_add_watch(fd: c_int, p: *const c_char, m: u32) -> c_int;
    fn read(fd: c_int, b: *mut c_void, n: usize) -> isize;
    fn epoll_create1(f: c_int) -> c_int;
    fn epoll_ctl(e: c_int, op: c_int, fd: c_int, ev: *mut Ready) -> c_int;
    fn epoll_wait(e: c_int, ev: *mut Ready, n: c_int, ms: c_int) -> c_int;
    fn timerfd_create(clock: c_int, f: c_int) -> c_int;
    fn timerfd_settime(fd: c_int, f: c_int, new: *const [i64; 4], old: *mut c_void) -> c_int;
    fn syscall(n: c_long, ...) -> c_long;
}
const NONBLOCK: c_int = 0o4000;
const CLOEXEC: c_int = 0o2000000;
const IN_MODIFY: u32 = 0x2;
const IN_CLOSE_WRITE: u32 = 0x8;
const IN_MOVED_TO: u32 = 0x80;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const IN_OVERFLOW: u32 = 0x4000;
const IN_IGNORED: u32 = 0x8000;
const IN_ONLYDIR: u32 = 0x100_0000;
const IN_ISDIR: u32 = 0x4000_0000;
/// epoll 里的编号；其余的是进程号
const FILES: u64 = u64::MAX;
const CLOCK: u64 = u64::MAX - 1;

/// 没有状态文件的会话（`claude -p`、Codex），最后一条回复之后这么久还算在跑
const FRESH: i64 = 90;
/// 状态写着在忙、但这么久没有任何动静，就当它在等着，有回复再亮起来
const STALE: i64 = 600;
/// 答完以后等这么久还没有下文，就算结束了
const REST: i64 = 600;
/// 主会话已经空闲、子代理没写收工：可能是后台的，也可能是被打断的，只等这么久
const ALONE: i64 = 180;
/// 找名字时看日志末尾这么多
const TAIL: u64 = 128 << 10;
/// 一次新增超过这么多就分块读
const SMALL: u64 = 4 << 20;

fn owned(fd: c_int) -> Option<OwnedFd> {
    // SAFETY: 刚由系统调用返回，没有别人持有。
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

#[derive(Clone)]
enum Dir {
    Claude(PathBuf),
    Codex(PathBuf),
    /// 会话状态
    Status(PathBuf),
    /// /etc，只看 localtime
    Zone,
}

struct Proc {
    /// 状态文件的名字
    file: Vec<u8>,
    id: u64,
    busy: bool,
    /// 状态什么时候变的
    at: i64,
    name: String,
    cwd: String,
    /// 进程没了它就可读
    _fd: Option<OwnedFd>,
}

pub struct Reply {
    pub sess: u16,
    pub usd: f64,
    pub model: u16,
    /// 是哪个子代理的，主会话的是 None
    pub agent: Option<u64>,
}
/// 一个子代理：`…/subagents/…/agent-x.jsonl`，旁边的 `agent-x.meta.json` 记着它的类型和短标题
#[derive(Default)]
pub struct Agent {
    pub sess: u16,
    pub kind: String,
    pub title: String,
    /// 最近用的型号，还没有回复就是 NONE
    pub model: u16,
    /// 今天花了多少
    pub usd: f64,
    pub on: bool,
    pub pace: Pace,
    path: PathBuf,
    last: i64,
    /// 收工了。Claude Code 会在它结束的同时往 meta 里写 `finished: true`；再被叫起来时先有新的请求行
    done: bool,
}
/// 一次醒来看到的变化
#[derive(Default)]
pub struct Batch {
    pub replies: Vec<Reply>,
    /// 名字变了
    pub names: bool,
    /// 谁在跑可能变了
    pub status: bool,
    /// 过了零点
    pub rolled: bool,
    /// 时钟、时区改了，或者通知丢了：重新建表
    pub reload: bool,
    pub events: usize,
    pub bytes: u64,
}

pub struct Live {
    ep: OwnedFd,
    note: OwnedFd,
    clock: OwnedFd,
    root: PathBuf,
    /// `usage.today`
    cache: PathBuf,
    dirs: HashMap<i32, Dir>,
    /// 每个日志读到了哪里（键是全路径的哈希）
    pos: Files,
    /// 今天的内容全都认过归属的日志，写进缓存
    done: HashSet<u64>,
    follow: HashMap<u64, Follow>,
    seen: Seen,
    procs: HashMap<u32, Proc>,
    /// 最近有动静的子代理，键是日志路径的哈希
    pub agents: HashMap<u64, Agent>,
    /// 最近有动静的主会话的节奏，键是会话编号
    paces: HashMap<u64, Pace>,
    /// 进程什么时候退出的：在那之前的回复不再算“刚有动静”
    closed: HashMap<u64, i64>,
    pub day: Day,
    /// 今天之前的 6 天，最后一个是昨天
    pub past: Vec<Val>,
    /// 今天之前最近 7 个有用量的日子各花了多少
    used: Vec<f64>,
    pub report: Report,
}

/// 启动时各步用了多久，给 --stats 看
#[derive(Default)]
pub struct Report {
    pub refresh_ms: f64,
    pub walk_ms: f64,
    pub scan_ms: f64,
    pub total_ms: f64,
    pub files: usize,
    pub bytes: u64,
    pub dirs: usize,
    /// 今天的消息、其中不知道归谁的
    pub msgs: (usize, usize),
    /// 主窗口算出来的今天
    pub view: Val,
}
impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "共 {:.0} ms：更新存档 {:.0}、列目录挂通知 {:.0}（{} 个目录）、认会话 {:.0}（{} 个文件 {:.0} MB）；今天 {} 条消息，{} 条不知道归谁",
            self.total_ms, self.refresh_ms, self.walk_ms, self.dirs, self.scan_ms, self.files, self.bytes as f64 / 1e6, self.msgs.0, self.msgs.1
        )
    }
}

/// 日志属于哪个会话：`项目/编号.jsonl` 或 `项目/编号/…/agent-x.jsonl`。返回编号和主日志的路径。
fn session_of(root: &Path, p: &Path) -> Option<(String, PathBuf)> {
    let mut parts = p.strip_prefix(root).ok()?.components().map(|c| c.as_os_str().to_string_lossy());
    let (project, second) = (parts.next()?, parts.next());
    let Some(id) = second else {
        return Some((project.trim_end_matches(".jsonl").into(), p.into()));
    };
    let id = id.trim_end_matches(".jsonl").to_string();
    let main = root.join(&*project).join(format!("{id}.jsonl"));
    Some((id, main))
}
fn is_agent(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n.as_bytes().starts_with(b"agent-")) && p.components().any(|c| c.as_os_str() == "subagents")
}
/// 子代理的类型、短标题、收工没有
fn meta(log: &Path) -> (String, String, bool) {
    let (mut kind, mut title, mut done) = (String::new(), String::new(), false);
    if let Ok(b) = fs::read(log.with_extension("meta.json")) {
        json::fields(&b, |k, v| match k {
            b"agentType" => kind = json::string(v),
            b"description" => title = json::string(v),
            b"finished" => done = v == b"true",
            _ => {}
        });
    }
    (kind, title, done)
}
fn mtime(p: &Path) -> i64 {
    let t = p.metadata().and_then(|m| m.modified()).ok();
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}
/// 只看日志末尾就知道现在的节奏
fn tail_pace(p: &Path) -> Pace {
    let mut pace = Pace::default();
    if let Ok(f) = File::open(p) {
        let size = f.metadata().map_or(0, |m| m.len());
        let mut b = vec![0; (2 * TAIL).min(size) as usize];
        if f.read_exact_at(&mut b, size - (2 * TAIL).min(size)).is_ok() {
            b.split(|c| *c == b'\n').for_each(|l| pace.line(l));
        }
    }
    pace
}
fn codex_id(p: &Path) -> u64 {
    let n = p.file_name().unwrap_or_default().to_string_lossy();
    id_of(n.trim_end_matches(".zst").trim_end_matches(".jsonl"))
}

/// 标题行：(可靠程度, 名字)。这种行总是以类型开头。
fn title(line: &[u8]) -> Option<(u8, String)> {
    let (rank, key) = if line.starts_with(b"{\"type\":\"custom-title\"") {
        (3, &b"customTitle"[..])
    } else if line.starts_with(b"{\"type\":\"ai-title\"") {
        (2, &b"aiTitle"[..])
    } else {
        return None;
    };
    let mut name = String::new();
    json::fields(line, |k, v| if k == key { name = json::string(v) })?;
    (!name.trim().is_empty()).then_some((rank, name))
}

/// 从主日志里找名字和工作目录。Claude Code 会反复把标题写到末尾，所以先看末尾，没有再看开头。
fn describe(p: &Path) -> (u8, String, String) {
    let mut best = (0, String::new(), String::new());
    let Ok(f) = File::open(p) else { return best };
    let size = f.metadata().map_or(0, |m| m.len());
    let mut b = vec![0; TAIL.min(size) as usize];
    let n = b.len() as u64;
    for at in [size - n, 0] {
        if f.read_exact_at(&mut b, at).is_err() {
            break;
        }
        for l in b.split(|c| *c == b'\n').rev() {
            if let Some((r, t)) = title(l).filter(|t| t.0 > best.0) {
                (best.0, best.1) = (r, t);
            }
            // 工作目录只取字段名后面那一段，不解析也不留正文
            if best.2.is_empty() {
                let key = b"\"cwd\":\"";
                let hit = l.windows(key.len()).position(|w| w == key).map(|i| &l[i + key.len()..]);
                if let Some(v) = hit.and_then(|v| v.split(|c| *c == b'"').next()) {
                    best.2 = base(&String::from_utf8_lossy(v));
                }
            }
        }
        if best.0 > 0 && !best.2.is_empty() {
            break;
        }
    }
    best
}
fn base(cwd: &str) -> String {
    cwd.trim_end_matches('/').rsplit('/').next().unwrap_or("").into()
}

/// 日志按时间往后写：二分找到 `first` 这个小时大概从哪里开始，宁早勿晚
fn seek_hour(p: &Path, size: u64, first: i64) -> u64 {
    let (mut lo, mut hi) = (0, size);
    let Ok(f) = File::open(p) else { return 0 };
    let mut b = vec![0; 64 << 10];
    while hi - lo > 2 * scan::CHUNK as u64 {
        let mid = lo + (hi - lo) / 2;
        let key = b"\"timestamp\":\"";
        let hour = (0..8).find_map(|i| {
            let n = f.read_at(&mut b, mid + i * (64 << 10)).ok()?;
            let i = b[..n].windows(key.len()).position(|w| w == key)?;
            scan::hour_of(&b[..n][i + key.len()..])
        });
        match hour {
            Some(h) if (h as i64) < first => lo = mid,
            _ => hi = mid, // 看不出来就往前找
        }
    }
    lo
}

fn alive(pid: u32, start: &str) -> bool {
    let Ok(s) = fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    // 进程名里可能有空格和括号，从最后一个右括号往后数，第 20 个是启动时刻
    let now = s.rsplit(')').next().and_then(|s| s.split_whitespace().nth(19));
    start.is_empty() || start.bytes().any(|c| !c.is_ascii_digit()) || now == Some(start)
}

/// 会话状态文件。同一个目录里还有别的文件（.key），只有名字是“进程号.json”的才会打开。
fn is_status(name: &[u8]) -> bool {
    name.strip_suffix(b".json").is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
}

impl Live {
    /// 后台线程里跑：读存档、扫今天的日志、挂上通知
    pub fn load() -> Result<Live, String> {
        let t0 = std::time::Instant::now();
        let ms = |t: std::time::Instant| t.elapsed().as_secs_f64() * 1e3;
        view::reload_zone();
        let mut db = crate::refresh_keep(None)?;
        let refresh_ms = ms(t0);
        let now = crate::now() as i64;
        let off = view::utc_offset();
        let v = view::build_for(&db, Tool::All, Range::Today, now, off);
        let mut day = Day::new(v.today, off, &db.models);
        for m in db.seen.since((day.first() - 24).max(0) as u32)? {
            day.seed(m);
        }
        day.fill(&db.rows);
        let past = (1..=6).rev().map(|n| v.days.iter().find(|d| d.day == v.today - n).map_or(Val::default(), |d| d.sum)).collect();
        let mut used: Vec<f64> = v.days.iter().filter(|d| d.day < v.today && d.sum.usd > 0.0).map(|d| d.sum.usd).collect();
        used.drain(..used.len().saturating_sub(7));
        let mut l = Live::open(crate::root(), crate::db_path().with_file_name("usage.today"), day, past)?;
        l.pos = std::mem::take(&mut db.files);
        l.seen = std::mem::take(&mut db.seen);
        l.used = used;
        l.report = Report { refresh_ms, view: v.total, ..Report::default() };
        drop((v, db));
        l.watch(Path::new("/etc"), Dir::Zone, IN_MOVED_TO | IN_CREATE);
        l.scan(&crate::sources(&crate::db_path()))?;
        l.statuses();
        l.day.paint();
        l.save();
        l.report.msgs = l.day.count();
        l.report.dirs = l.dirs.len();
        l.report.total_ms = ms(t0);
        Ok(l)
    }

    fn open(root: PathBuf, cache: PathBuf, day: Day, past: Vec<Val>) -> Result<Live, String> {
        // SAFETY: 都只是建描述符。
        let (note, ep, clock) = unsafe { (inotify_init1(NONBLOCK | CLOEXEC), epoll_create1(CLOEXEC), timerfd_create(0, NONBLOCK | CLOEXEC)) };
        let fail = || crate::lang::tr("系统不给用文件通知", "File notifications are unavailable").to_string();
        let l = Live {
            note: owned(note).ok_or_else(fail)?,
            ep: owned(ep).ok_or_else(fail)?,
            clock: owned(clock).ok_or_else(fail)?,
            root,
            cache,
            dirs: HashMap::new(),
            pos: Files::default(),
            done: HashSet::new(),
            follow: HashMap::new(),
            seen: Seen::default(),
            procs: HashMap::new(),
            agents: HashMap::new(),
            paces: HashMap::new(),
            closed: HashMap::new(),
            day,
            past,
            used: Vec::new(),
            report: Report::default(),
        };
        l.listen(note, FILES);
        l.listen(clock, CLOCK);
        l.arm();
        Ok(l)
    }
    /// 挂上会话状态目录，读现有的
    fn statuses(&mut self) {
        let Some(d) = self.root.parent().map(|p| p.join("sessions")) else { return };
        self.watch(&d, Dir::Status(d.clone()), IN_CLOSE_WRITE | IN_MOVED_TO | IN_DELETE);
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            self.status(&d, e.file_name().as_bytes());
        }
    }

    pub fn fd(&self) -> c_int {
        self.ep.as_raw_fd()
    }
    fn listen(&self, fd: c_int, data: u64) {
        let mut e = Ready { events: 1, data };
        // SAFETY: 两个描述符都有效；1 是 EPOLL_CTL_ADD。描述符关掉时内核自动摘除。
        unsafe { epoll_ctl(self.ep.as_raw_fd(), 1, fd, &mut e) };
    }
    fn watch(&mut self, p: &Path, d: Dir, mask: u32) {
        let Ok(c) = CString::new(p.as_os_str().as_bytes()) else { return };
        // SAFETY: 路径以 0 结尾。
        let wd = unsafe { inotify_add_watch(self.note.as_raw_fd(), c.as_ptr(), mask | IN_ONLYDIR) };
        if wd >= 0 {
            self.dirs.insert(wd, d);
        }
    }
    /// 定到下一个本地零点。用墙上时钟：睡眠醒来照样准；时钟被改也会立刻醒一次。
    fn arm(&self) {
        let end = (self.day.first() + 24) * 3600;
        let at = [0, 0, (end - crate::clock_shift()).max(1), 0]; // 间隔、时刻，各是秒和纳秒
        // SAFETY: 3 是 TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET。
        unsafe { timerfd_settime(self.clock.as_raw_fd(), 3, &at, std::ptr::null_mut()) };
    }

    fn root_id(&self) -> u64 {
        fnv(&[self.root.as_os_str().as_bytes()])
    }
    pub fn save(&self) {
        let files: Vec<_> = self.done.iter().filter_map(|k| Some((*k, *self.pos.get(k)?))).collect();
        let _ = self.day.save(&self.cache, self.root_id(), &files); // 只是缓存
    }

    /// 挂上所有日志目录的通知，再读今天改过的日志
    fn scan(&mut self, sources: &[scan::Source]) -> Result<(), String> {
        let t = std::time::Instant::now();
        let now = crate::now();
        let start = self.day.first() * 3600;
        let mask = IN_MODIFY | IN_CREATE | IN_MOVED_TO;
        let mut files: Vec<(Recent, bool)> = Vec::new();
        for src in sources {
            let names = fs::read(&src.cache).unwrap_or_default();
            let mut have = HashSet::new();
            // 先挂通知再看大小，中间写入的才不会漏；看的时候又冒出新目录就再来一遍
            for _ in 0..5 {
                let Some(w) = walk_since(&src.root, &names, &self.pos, now, start) else { break };
                let fresh: Vec<PathBuf> = w.dirs().filter(|d| !have.contains(*d)).map(|d| src.root.join(OsStr::from_bytes(d))).collect();
                have.extend(w.dirs().map(<[u8]>::to_vec));
                if fresh.is_empty() {
                    files.extend(w.recent.into_iter().map(|r| (r, src.codex)));
                    break;
                }
                for d in fresh {
                    // 根目录后面的斜杠会让路径哈希对不上，重新拼一遍
                    let d: PathBuf = d.components().collect();
                    self.watch(&d, if src.codex { Dir::Codex(d.clone()) } else { Dir::Claude(d.clone()) }, mask);
                }
            }
        }
        self.report.walk_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = std::time::Instant::now();
        let old = {
            let (root, seen) = (self.root_id(), &mut self.seen);
            self.day.restore(&self.cache, root, |k| matches!(seen.find(k), Ok(Known::Counted(_)))).unwrap_or_default()
        };

        // 每个日志从哪里读起：缓存里记着的位置，否则从今天开始的地方
        struct Job {
            path: PathBuf,
            key: u64,
            sess: u16,
            from: u64,
            size: u64,
        }
        let (mut jobs, mut codex) = (Vec::new(), Vec::new());
        let mut mains: HashMap<u16, PathBuf> = HashMap::new();
        let mut live = Vec::new();
        for (r, is_codex) in files {
            if is_codex {
                if old.get(&r.key) == Some(&r.size) && self.pos.get(&r.key) == Some(&r.size) {
                    self.done.insert(r.key);
                    continue;
                }
                codex.push(r);
                continue;
            }
            let Some((id, main)) = session_of(&self.root, &r.path) else { continue };
            let sess = self.day.session(id_of(&id));
            let s = &mut self.day.sessions[sess as usize];
            s.last = s.last.max(r.mtime);
            mains.insert(sess, main);
            if is_agent(&r.path) && now as i64 - r.mtime < STALE {
                live.push((r.key, sess, r.path.clone(), r.mtime));
            }
            let read = self.pos.get(&r.key).copied().unwrap_or(0);
            let from = match old.get(&r.key) {
                Some(&p) if p <= r.size => p.min(read),
                _ => seek_hour(&r.path, r.size, self.day.first()),
            };
            self.done.insert(r.key);
            if from < r.size {
                jobs.push(Job { path: r.path, key: r.key, sess, from, size: r.size });
            } else {
                self.pos.insert(r.key, from);
            }
        }
        for (s, main) in &mains {
            let (rank, name, cwd) = describe(main);
            let s = &mut self.day.sessions[*s as usize];
            if now as i64 - s.last < STALE {
                self.paces.insert(s.id, tail_pace(main));
            }
            if s.born == 0 {
                s.born = born(main).unwrap_or(s.last);
            }
            s.call(rank, name);
            if !cwd.is_empty() {
                s.cwd = cwd;
            }
        }
        for r in codex {
            self.read_codex(&r.path, r.key, r.mtime, &mut Batch::default());
        }

        jobs.sort_by_key(|j| std::cmp::Reverse(j.size - j.from));
        let run = |jobs: &[Job], l: &mut Live| {
            let bytes: u64 = jobs.iter().map(|j| j.size - j.from).sum();
            let workers = if bytes < 8 << 20 { 1 } else { 4 };
            let (at, ends) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
            let table = Mutex::new((&mut l.day, &mut l.seen));
            let work = || {
                let mut buf = Buf::new(4 * scan::CHUNK);
                while let Some(j) = jobs.get(at.fetch_add(1, Relaxed)) {
                    let end = scan::read_events(&j.path, j.from, bytes >= scan::DIRECT_FROM, &mut buf, |batch| {
                        let mut t = table.lock().unwrap();
                        let (day, seen) = &mut *t;
                        batch.iter().for_each(|e| _ = take(day, seen, e, j.sess));
                    });
                    // 读不了的留在原位置，等它下次变动
                    ends.lock().unwrap().extend(end.map(|e| (j.key, e)));
                }
            };
            std::thread::scope(|s| {
                (1..workers).for_each(|_| _ = s.spawn(work));
                work();
            });
            let ends = ends.into_inner().unwrap();
            l.report.files += jobs.len();
            l.report.bytes += bytes;
            ends
        };
        let ends = run(&jobs, self);
        // 时间次序乱的日志：还有不知道归谁的，就把前面跳过的部分也读一遍
        if self.day.sum(|s| s == NONE).tok > 0 {
            jobs.iter_mut().for_each(|j| (j.size, j.from) = (j.from, 0));
            jobs.retain(|j| j.size > 0 && !old.contains_key(&j.key));
            run(&jobs, self);
        }
        self.pos.extend(ends);
        for (key, sess, path, time) in live {
            self.survey(key, sess, path, time);
        }
        self.report.scan_ms = t.elapsed().as_secs_f64() * 1e3;
        Ok(())
    }

    /// 有动静时调用，把能读的都读掉
    pub fn poll(&mut self) -> Batch {
        let mut out = Batch::default();
        let mut ev = [Ready { events: 0, data: 0 }; 16];
        // SAFETY: 缓冲区长度与个数一致；超时 0，不等。
        let n = unsafe { epoll_wait(self.ep.as_raw_fd(), ev.as_mut_ptr(), 16, 0) }.max(0) as usize;
        let ready: Vec<u64> = ev[..n].iter().map(|e| e.data).collect();
        out.events = n;
        if ready.contains(&FILES) || ready.contains(&CLOCK) {
            self.files(&mut out); // 零点到了也先把昨天的读完
        }
        for pid in ready.iter().filter(|d| **d < CLOCK) {
            if let Some(p) = self.procs.remove(&(*pid as u32)) {
                self.closed.insert(p.id, crate::now() as i64);
            }
            out.status = true;
        }
        if ready.contains(&CLOCK) {
            let mut b = [0u64; 1];
            // SAFETY: 读 8 字节；时钟被改过时返回错误，也算读过了。
            unsafe { read(self.clock.as_raw_fd(), b.as_mut_ptr().cast(), 8) };
            self.tick(&mut out);
        }
        if !out.replies.is_empty() {
            self.day.paint();
        }
        out
    }

    /// 看看是不是该换一天了
    fn tick(&mut self, out: &mut Batch) {
        view::reload_zone();
        let now = crate::now() as i64;
        let off = view::utc_offset();
        // 夏令时在今天之内切换：零点那一刻的偏移才算数，和主窗口一样到时重建
        let today = (now + off).div_euclid(3600).div_euclid(24);
        if off != self.day.off || !(self.day.day..=self.day.day + 1).contains(&today) {
            out.reload = true;
            return;
        }
        if today == self.day.day + 1 {
            self.past.remove(0);
            let total = self.day.total();
            self.past.push(total);
            if total.usd > 0.0 {
                self.used.push(total.usd);
                self.used.drain(..self.used.len().saturating_sub(7));
            }
            self.day.roll();
            self.agents.retain(|_, a| !a.done);
            let all: Vec<_> = self.agents.iter().map(|(k, a)| (*k, a.sess, a.path.clone(), a.last)).collect();
            for (key, sess, path, last) in all {
                self.survey(key, sess, path, last); // 金额从今天重新算
            }
            out.rolled = true;
        }
        self.arm();
    }

    fn files(&mut self, out: &mut Batch) {
        let mut buf = [0u64; 4096]; // 按 8 字节对齐
        let mut hot: Vec<(PathBuf, bool)> = Vec::new();
        let mut known = HashSet::new();
        let mut status: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        let mut metas: Vec<PathBuf> = Vec::new();
        let mut zone = false;
        loop {
            // SAFETY: 缓冲区够大；描述符是非阻塞的。
            let n = unsafe { read(self.note.as_raw_fd(), buf.as_mut_ptr().cast(), size_of_val(&buf)) };
            if n <= 0 {
                break;
            }
            // SAFETY: 前 n 字节刚由内核写好。
            let mut b = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
            while b.len() >= 16 {
                let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
                let (wd, mask, len) = (w(0) as i32, w(4), w(12) as usize);
                let name = b[16..16 + len].split(|c| *c == 0).next().unwrap_or(&[]);
                b = &b[16 + len..];
                if mask & IN_OVERFLOW != 0 {
                    out.reload = true;
                }
                if mask & IN_IGNORED != 0 {
                    self.dirs.remove(&wd);
                    continue;
                }
                match self.dirs.get(&wd) {
                    Some(Dir::Status(d)) if is_status(name) => {
                        if !status.iter().any(|s| s.1 == name) {
                            status.push((d.clone(), name.to_vec()));
                        }
                    }
                    Some(Dir::Zone) => zone |= name == b"localtime",
                    Some(d @ (Dir::Claude(p) | Dir::Codex(p))) => {
                        let codex = matches!(d, Dir::Codex(_));
                        if mask & IN_ISDIR != 0 {
                            if name != b"tool-results" {
                                let p = p.join(OsStr::from_bytes(name));
                                self.adopt(&p, codex, &mut hot);
                            }
                        } else if (name.ends_with(b".jsonl") || name.ends_with(b".jsonl.zst")) && known.insert((wd, name.to_vec())) {
                            hot.push((p.join(OsStr::from_bytes(name)), codex));
                        } else if name.starts_with(b"agent-") && name.ends_with(b".meta.json") && known.insert((wd, name.to_vec())) {
                            metas.push(p.join(OsStr::from_bytes(&name[..name.len() - 10])).with_extension("jsonl"));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (p, codex) in hot {
            let key = fnv(&[p.as_os_str().as_bytes()]);
            if codex {
                self.read_codex(&p, key, crate::now() as i64, out);
            } else {
                self.read_claude(&p, key, out);
            }
        }
        // 日志先读完，再看收工没有：meta 总是最后写
        for log in metas {
            if let Some(a) = self.agents.get_mut(&fnv(&[log.as_os_str().as_bytes()])) {
                let (kind, title, done) = meta(&log);
                (a.kind, a.title) = (kind, title);
                a.done |= done;
                out.status = true;
            }
        }
        for (d, name) in status {
            self.status(&d, &name);
            out.status = true;
        }
        if zone {
            self.tick(out);
        }
    }

    /// 新出现的目录：连同里面的都挂上，已经写进去的文件也读
    fn adopt(&mut self, d: &Path, codex: bool, hot: &mut Vec<(PathBuf, bool)>) {
        self.watch(d, if codex { Dir::Codex(d.into()) } else { Dir::Claude(d.into()) }, IN_MODIFY | IN_CREATE | IN_MOVED_TO);
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else { continue };
            let (p, name) = (e.path(), e.file_name());
            if t.is_dir() && name != "tool-results" {
                self.adopt(&p, codex, hot);
            } else if t.is_file() && (name.as_bytes().ends_with(b".jsonl") || name.as_bytes().ends_with(b".jsonl.zst")) {
                hot.push((p, codex));
            }
        }
    }

    fn read_claude(&mut self, p: &Path, key: u64, out: &mut Batch) {
        let Ok(f) = File::open(p) else { return };
        let size = f.metadata().map_or(0, |m| m.len());
        let mut at = self.pos.get(&key).copied().unwrap_or(0);
        if size < at {
            at = 0; // 被重写过：从头读，重复的靠编号去掉
        }
        if size == at {
            return;
        }
        let Some((id, main)) = session_of(&self.root, p) else { return };
        let id = id_of(&id);
        let agent = is_agent(p).then_some(key);
        let from = out.replies.len();
        let mut paced = false;
        out.bytes += size - at;
        if size - at > SMALL {
            let mut found = Vec::new();
            let end = scan::read_events(p, at, false, &mut Buf::new(4 * scan::CHUNK), |b| {
                found.extend(b.iter().map(|e| (e.id, e.hour, e.model.to_string(), e.flags, e.t)));
            });
            for (id_, hour, model, flags, t) in found {
                self.event(&Event { id: id_, hour, model: &model, flags, t }, id, &main, out);
            }
            at = end.unwrap_or(at);
            if let Some(s) = self.day.find(id) {
                let (rank, name, _) = describe(&main);
                out.names |= self.day.sessions[s as usize].call(rank, name);
            }
        } else {
            let mut b = vec![0; (size - at) as usize];
            if f.read_exact_at(&mut b, at).is_err() {
                return;
            }
            let Some(end) = b.iter().rposition(|c| *c == b'\n') else { return };
            // 节奏接着往下记；第一次见到的在后面从日志末尾建
            let mut pace = match agent {
                Some(k) => self.agents.get_mut(&k).map(|a| std::mem::take(&mut a.pace)),
                None => self.paces.remove(&id),
            };
            if let Some(q) = &mut pace {
                let was = q.mark();
                b[..end].split(|c| *c == b'\n').for_each(|l| q.line(l));
                out.status |= was != q.mark();
                paced = true;
            }
            match (agent.and_then(|k| self.agents.get_mut(&k)), pace) {
                (Some(a), Some(q)) => a.pace = q,
                (None, Some(q)) => _ = self.paces.insert(id, q),
                _ => {}
            }
            for l in b[..end].split(|c| *c == b'\n') {
                if let Some(e) = scan::parse_line(l) {
                    self.event(&e, id, &main, out);
                } else if let Some((rank, name)) = title(l) {
                    if let Some(s) = self.day.find(id) {
                        out.names |= self.day.sessions[s as usize].call(rank, name);
                    }
                }
            }
            at += end as u64 + 1;
        }
        self.pos.insert(key, at);
        self.done.insert(key);
        out.replies[from..].iter_mut().for_each(|r| r.agent = agent);
        let now = crate::now() as i64;
        let Some(key) = agent else {
            if !paced {
                self.paces.insert(id, tail_pace(p));
                out.status = true;
            }
            return;
        };
        if !paced {
            let sess = self.day.find(id).unwrap_or_else(|| self.meet(id, &main));
            self.survey(key, sess, p.into(), now);
            out.status = true;
            return;
        }
        let a = self.agents.get_mut(&key).unwrap();
        a.usd += out.replies[from..].iter().map(|r| r.usd).sum::<f64>();
        a.last = now;
        a.done = a.pace.ended;
        if let Some(r) = out.replies[from..].last() {
            a.model = r.model;
        }
    }

    /// 第一次见到的子代理：分块读一遍日志，加出今天的花费；节奏只看末尾
    fn survey(&mut self, key: u64, sess: u16, path: PathBuf, last: i64) {
        let (kind, title, done) = meta(&path);
        let mut a = Agent { sess, kind, title, model: NONE, last, pace: tail_pace(&path), ..Agent::default() };
        let mut cost: HashMap<u64, (u64, f64)> = HashMap::new();
        let read = scan::read_events(&path, 0, false, &mut Buf::new(4 * scan::CHUNK), |all| {
            for e in all {
                a.model = self.day.model(e.model);
                if self.day.has(e.hour) {
                    let (tok, one) = (e.t.iter().sum(), cost.entry(e.id).or_default());
                    if tok > one.0 {
                        *one = (tok, crate::price::cost(e.model, e.flags, &e.t));
                    }
                }
            }
        });
        if read.is_err() {
            return;
        }
        a.usd = cost.values().map(|c| c.1).sum();
        // 收工以后又被叫起来的：日志比 meta 新
        a.done = a.pace.ended || done && mtime(&path) <= mtime(&path.with_extension("meta.json")) + 2;
        a.path = path;
        self.agents.insert(key, a);
    }

    fn event(&mut self, e: &Event, id: u64, main: &Path, out: &mut Batch) {
        // 不是今天的不用为它建会话；跨零点那一小会儿的留在表里，换天时再算
        if (e.hour as i64) < self.day.first() - 24 {
            return;
        }
        let s = self.day.find(id).unwrap_or_else(|| self.meet(id, main));
        if let Some(usd) = take(&mut self.day, &mut self.seen, e, s) {
            self.day.sessions[s as usize].last = crate::now() as i64;
            let model = self.day.model(e.model);
            out.replies.push(Reply { sess: s, usd, model, agent: None });
        }
    }

    /// 今天第一次见到的会话
    fn meet(&mut self, id: u64, main: &Path) -> u16 {
        let i = self.day.session(id);
        let (rank, name, cwd) = describe(main);
        let s = &mut self.day.sessions[i as usize];
        s.born = born(main).unwrap_or(crate::now() as i64);
        s.call(rank, name);
        s.cwd = cwd;
        i
    }

    fn read_codex(&mut self, p: &Path, key: u64, time: i64, out: &mut Batch) {
        let f = self.follow.entry(key).or_default();
        let Ok(all) = f.more(p) else { return };
        let cwd = base(f.cwd());
        let first = self.day.first();
        if all.iter().any(|e| e.hour as i64 >= first) || self.day.find(codex_id(p)).is_some() {
            let i = self.day.session(codex_id(p));
            let s = &mut self.day.sessions[i as usize];
            if s.born == 0 {
                s.born = born(p).unwrap_or(time);
            }
            s.cwd = cwd;
            for e in &all {
                if let Some(usd) = take(&mut self.day, &mut self.seen, &e.event(), i) {
                    let model = self.day.model(&e.model);
                    out.replies.push(Reply { sess: i, usd, model, agent: None });
                }
            }
            if !all.is_empty() {
                let s = &mut self.day.sessions[i as usize];
                s.last = s.last.max(time);
            }
        }
        if let Ok(m) = p.metadata() {
            self.pos.insert(key, m.len());
            self.done.insert(key);
        }
    }

    // ---------- 谁在跑 ----------

    fn status(&mut self, dir: &Path, name: &[u8]) {
        if !is_status(name) {
            return;
        }
        let old = self.procs.iter().find(|p| p.1.file == name).map(|p| *p.0).and_then(|k| self.procs.remove(&k));
        let Ok(b) = fs::read(dir.join(OsStr::from_bytes(name))) else {
            if let Some(p) = old {
                self.closed.insert(p.id, crate::now() as i64); // 正常退出会删掉状态文件
            }
            return;
        };
        let (mut pid, mut id, mut busy, mut at, mut title, mut cwd, mut start) = (0, 0, None, 0, String::new(), String::new(), String::new());
        json::fields(&b, |k, v| match k {
            b"pid" => pid = json::num(v) as u32,
            b"sessionId" => id = id_of(&json::string(v)),
            b"status" => busy = Some(json::text(v) == b"busy"),
            b"statusUpdatedAt" => at = json::num(v) as i64 / 1000,
            b"name" => title = json::string(v),
            b"cwd" => cwd = json::string(v),
            b"procStart" => start = json::string(v),
            _ => {}
        });
        // 没写状态的旧版本：当作没有这个文件，看最近有没有回复
        let Some(busy) = busy.filter(|_| alive(pid, &start)) else { return };
        // SAFETY: 434 是 pidfd_open，各架构相同；进程恰好没了就返回错误。
        let fd = owned(unsafe { syscall(434, pid as c_long, 0 as c_long) } as c_int); // 空闲的也盯：它可能还带着后台子代理
        if let Some(f) = &fd {
            self.listen(f.as_raw_fd(), pid as u64);
        }
        self.procs.insert(pid, Proc { file: name.to_vec(), id, busy, at: at + crate::clock_shift(), name: title, cwd, _fd: fd });
    }

    /// 重新判断每个会话在不在跑；返回最早什么时候要再看一次
    pub fn running(&mut self) -> Option<i64> {
        let now = crate::now() as i64;
        let mut next: Option<i64> = None;
        let mut on: HashMap<u16, bool> = HashMap::new();
        let mut rest: HashSet<u16> = HashSet::new();
        let soon = |next: &mut Option<i64>, end: i64| *next = Some(next.map_or(end, |n| n.min(end)));
        for p in self.procs.values() {
            let s = self.day.find(p.id);
            // 刚开口、今天还没有用量的会话也要有恒星
            let s = match s {
                None if !p.busy || now - p.at >= STALE => continue,
                None => {
                    let i = self.day.session(p.id);
                    self.day.sessions[i as usize].born = p.at;
                    i
                }
                Some(s) => s,
            };
            let it = &mut self.day.sessions[s as usize];
            it.call(1, p.name.clone());
            if it.cwd.is_empty() {
                it.cwd = base(&p.cwd);
            }
            let end = p.at.max(it.last) + STALE;
            let busy = p.busy && now < end;
            // 答完了在等人，或者忙得太久没有动静：恒星暗着留一阵
            let leave = if busy { end } else { p.at.max(it.last) + REST + if p.busy { STALE } else { 0 } };
            if now < leave {
                soon(&mut next, leave);
                rest.insert(s);
            }
            *on.entry(s).or_default() |= busy;
        }
        // 子代理：没收工、近来有动静、会话的进程还在。后台的子代理在主会话空闲时也算，会话跟着算在跑
        self.agents.retain(|_, a| now < a.last + STALE);
        let mut helped = HashSet::new();
        for a in self.agents.values_mut() {
            let end = a.last + match on.get(&a.sess) {
                Some(true) if !a.kind.is_empty() => STALE,
                Some(false) if !a.kind.is_empty() => ALONE,
                _ => FRESH, // 没有进程可查，或者连 meta 都没有
            };
            let shut = !on.contains_key(&a.sess) && self.closed.get(&self.day.sessions[a.sess as usize].id).is_some_and(|t| *t >= a.last);
            a.on = !a.done && !shut && now < end;
            if a.on {
                soon(&mut next, end);
                helped.insert(a.sess);
            }
        }
        for (i, s) in self.day.sessions.iter_mut().enumerate() {
            let n = i as u16;
            let busy = on.get(&n).copied().unwrap_or_else(|| {
                // 没有进程可查，只能看最近有没有回复；退出了的马上算结束
                let end = s.last + if now < s.last + FRESH { FRESH } else { REST };
                if now < end && self.closed.get(&s.id).is_none_or(|t| *t < s.last) {
                    soon(&mut next, end);
                    rest.insert(n);
                }
                now < s.last + FRESH && rest.contains(&n)
            }) || helped.contains(&n);
            s.run = if !busy && !rest.contains(&n) { 0 } else if s.run > 0 { s.run } else { now };
            s.idle = s.run > 0 && !busy;
        }
        // 在画面上的，速率到时候要归零
        let show = self.paces.iter().filter(|p| self.day.find(*p.0).is_some_and(|i| self.day.sessions[i as usize].busy())).map(|p| p.1);
        for p in show.chain(self.agents.values().filter(|a| a.on).map(|a| &a.pace)) {
            let end = p.until().ceil() as i64;
            if end > now {
                soon(&mut next, end);
            }
        }
        next
    }

    /// 会话或子代理现在的节奏：(在不在流, 每秒多少 token)
    pub fn rate(&self, id: u64) -> (bool, Option<f32>) {
        let p = self.agents.get(&id).map(|a| &a.pace).or_else(|| self.paces.get(&id));
        p.map_or((false, None), |p| p.now(crate::now() as f64))
    }

    /// 平常一天花多少：今天之前最近 7 个有用量的日子的平均，当天不变
    pub fn usual(&self) -> f64 {
        if self.used.is_empty() { look::USUAL } else { self.used.iter().sum::<f64>() / self.used.len() as f64 }
    }
}

fn born(p: &Path) -> Option<i64> {
    let m = p.metadata().ok()?;
    let t = m.created().or_else(|_| m.modified()).ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

/// 记一条用量；表里没有的先问存档，以前就计过的不再计
fn take(day: &mut Day, seen: &mut Seen, e: &Event, s: u16) -> Option<f64> {
    if !day.knows(e) && day.has(e.hour) {
        match seen.find(e.id >> 16) {
            // 用量没留下，但日子对得上：就是这一条，照日志记；日子更早的是复制件
            Ok(Known::Counted(d)) if e.hour / 24 & 0xffff > d => return None,
            Ok(Known::Counted(_)) => day.seed(Msg { id: e.id & !0xffff, hour: e.hour / 24 * 24, t: [0; 5] }),
            Ok(Known::With(m)) => day.seed(m),
            _ => {} // 没见过；存档被主窗口换过新的一份、读不到了，也当没见过
        }
    }
    day.add(e, s)
}

/// --float-check：只建表，报用时、内存，和主窗口的合计对一遍。不打印会话名。
pub fn check() -> Result<(), String> {
    let mut l = Live::load()?;
    l.running();
    scan::trim();
    let (a, b) = (l.day.total(), l.report.view);
    println!("{}", l.report);
    println!("会话 {}，在跑 {}，在等人 {}，有名字 {}，归不出会话的用量 {:?}", l.day.sessions.len(), l.day.sessions.iter().filter(|s| s.busy()).count(), l.day.sessions.iter().filter(|s| s.idle).count(), l.day.sessions.iter().filter(|s| s.rank > 1).count(), l.day.sum(|s| s == NONE));
    println!("今天：会话表 {} token ${:.6}，主窗口 {} token ${:.6}，{}", a.tok, a.usd, b.tok, b.usd, if a.tok == b.tok && (a.usd - b.usd).abs() < 1e-6 { "一致" } else { "不一致" });
    let speed = |id: u64| l.rate(id).1.map_or("—".into(), |v| format!("{v:.0}"));
    let stars: Vec<String> = l.day.sessions.iter().filter(|s| s.busy()).map(|s| speed(s.id)).collect();
    let around: Vec<String> = l.agents.iter().filter(|a| a.1.on).map(|(k, a)| format!("{} ${:.2} {} t/s", a.kind, a.usd, speed(*k))).collect();
    println!("在跑的会话 t/s：{stars:?}；子代理：{around:?}；平常一天 ${:.0}，黑洞大小 {:.3}", l.usual(), look::bulk(a.usd, l.usual()));
    let mut each: Vec<u64> = (0..l.day.sessions.len() as u16).map(|i| l.day.sum(|s| s == i).tok).collect();
    each.sort_unstable_by(|a, b| b.cmp(a));
    println!("各会话 token：{each:?}");
    let s = fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines().filter(|l| l.starts_with("VmHWM") || l.starts_with("VmRSS")).for_each(|l| println!("{l}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn at(t: i64) -> String {
        let (y, m, d) = scan::civil(t.div_euclid(86_400));
        let s = t.rem_euclid(86_400);
        format!("{y}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", s / 3600, s / 60 % 60, s % 60)
    }
    fn reply(id: &str, t: i64, out: u64) -> String {
        format!(r#"{{"cwd":"/home/u/demo","type":"assistant","timestamp":"{}","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-opus-5-6","usage":{{"input_tokens":0,"output_tokens":{out}}}}}}}"#, at(t)) + "\n"
    }
    fn append(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        File::options().create(true).append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
    }
    fn dir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cu-live-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("projects")).unwrap();
        fs::create_dir_all(d.join("sessions")).unwrap();
        d
    }
    fn live(d: &Path, now: i64, pos: Files) -> Live {
        let day = Day::new(now.div_euclid(86_400), 0, &[]);
        let mut l = Live::open(d.join("projects"), d.join("usage.today"), day, vec![Val::default(); 6]).unwrap();
        l.pos = pos;
        l.scan(&[scan::Source { root: d.join("projects"), cache: d.join("none"), codex: false }, scan::Source { root: d.join("codex"), cache: d.join("none"), codex: true }]).unwrap();
        l.statuses();
        l
    }
    fn tok(l: &Live, name: &str) -> u64 {
        let i = l.day.find(id_of(name)).unwrap();
        l.day.sum(|s| s == i).tok
    }

    #[test]
    fn follows_files_as_they_grow() {
        let d = dir("grow");
        let now = crate::now() as i64;
        let p = d.join("projects/p");
        append(&p.join("a.jsonl"), &(reply("0", now - 3 * 86_400, 9) + &reply("1", now, 100)));
        append(&p.join("a/subagents/agent-x.jsonl"), &reply("2", now, 10));
        fs::create_dir_all(d.join("codex/2026")).unwrap();
        let mut l = live(&d, now, Files::default());
        assert_eq!((tok(&l, "a"), l.day.total().tok, l.day.sessions.len()), (110, 110, 1));
        assert_eq!(l.poll().events, 0);
        // 同一条再写一遍、半行、别的类型的行：都没有新用量
        let (whole, next) = (reply("1", now, 100), reply("3", now, 1000));
        append(&p.join("a.jsonl"), &format!("{whole}{{\"type\":\"user\"}}\n{}", &next[..50]));
        let b = l.poll();
        assert!(b.events > 0 && b.replies.is_empty() && !b.names);
        append(&p.join("a.jsonl"), &next[50..]);
        assert_eq!(l.poll().replies.len(), 1);
        // 新项目、新的多层目录，建好就写；标题
        append(&p.join("b/subagents/w/agent-y.jsonl"), &reply("4", now, 5));
        append(&d.join("projects/q/c.jsonl"), &(reply("5", now, 7) + "{\"type\":\"custom-title\",\"customTitle\":\"\\u540d\"}\n"));
        append(&p.join("tool-results/no.jsonl"), &reply("6", now, 7));
        assert_eq!(l.poll().replies.len(), 2);
        assert_eq!((tok(&l, "a"), tok(&l, "b"), tok(&l, "c"), l.day.total().tok), (1110, 5, 7, 1122));
        assert_eq!(l.day.sessions[l.day.find(id_of("c")).unwrap() as usize].title, "名");
        append(&d.join("projects/q/c.jsonl"), "{\"type\":\"custom-title\",\"customTitle\":\"改\"}\n");
        assert!(l.poll().names);
        // Codex：型号在前面的行里，接着读也认得
        let c = d.join("codex/2026/rollout-1.jsonl");
        append(&c, &format!("{{\"timestamp\":\"{}\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"/x/y\",\"model\":\"gpt-6-sol\"}}}}\n", at(now)));
        l.poll();
        append(&c, &format!("{{\"timestamp\":\"{}\",\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"z\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":4}}}}}}\n", at(now)));
        assert_eq!(l.poll().replies.len(), 1);
        let s = &l.day.sessions[l.day.find(id_of("rollout-1")).unwrap() as usize];
        assert_eq!((s.cwd.as_str(), l.day.models.last().unwrap().as_str()), ("y", "codex/gpt-6-sol"));
        // 存下再开：存档也读到同样位置的话就不重读，也是同样的数
        l.save();
        let again = live(&d, now, l.pos.clone());
        assert_eq!((again.day.total(), again.report.bytes, tok(&again, "a")), (l.day.total(), 0, 1110));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn stars_follow_status_files_and_processes() {
        let d = dir("run");
        let now = crate::now() as i64;
        append(&d.join("projects/p/a.jsonl"), &reply("1", now, 100));
        let mut l = live(&d, now, Files::default());
        let on = |l: &mut Live, n: &str| {
            l.running();
            l.day.find(id_of(n)).is_some_and(|i| l.day.sessions[i as usize].busy())
        };
        let waits = |l: &Live, n: &str| l.day.find(id_of(n)).is_some_and(|i| l.day.sessions[i as usize].idle);
        assert!(on(&mut l, "a")); // 没有状态文件，刚有回复
        let mut child = std::process::Command::new("sleep").arg("0.4").spawn().unwrap();
        let say = |id: &str, st: &str, t: i64| {
            let tmp = d.join("tmp");
            fs::write(&tmp, format!(r#"{{"pid":{},"sessionId":"{id}","cwd":"/x/demo","status":"{st}","statusUpdatedAt":{}}}"#, child.id(), t * 1000)).unwrap();
            fs::rename(tmp, d.join(format!("sessions/{}.json", child.id()))).unwrap();
        };
        fs::write(d.join("sessions/1.key"), "x").unwrap();
        say("a", "idle", now);
        assert!(l.poll().status && !on(&mut l, "a") && waits(&l, "a")); // 答完了，暗着等
        let since = l.day.sessions[0].run;
        // 等太久就算结束
        l.day.sessions[0].last -= REST;
        say("a", "idle", now - REST);
        l.poll();
        assert!(!on(&mut l, "a") && !waits(&l, "a") && l.day.sessions[0].run == 0);
        l.day.sessions[0].last += REST;
        say("a", "idle", now);
        l.poll();
        assert!(!on(&mut l, "a") && waits(&l, "a") && since > 0);
        say("a", "busy", now);
        assert!(l.poll().status && on(&mut l, "a"));
        // 还没有回复的新会话也有；忙了很久没动静的不算
        say("n", "busy", now);
        l.poll();
        assert!(on(&mut l, "n"));
        assert_eq!(l.day.sessions[1].name(0).split(' ').next(), Some("demo"));
        say("n", "busy", now - STALE - 5);
        l.poll();
        assert!(!on(&mut l, "n") && waits(&l, "n")); // 也许是个很长的命令：先暗着
        say("n", "busy", now - STALE - REST - 5);
        l.poll();
        assert!(!on(&mut l, "n") && !waits(&l, "n"));
        say("n", "busy", now);
        l.poll();
        assert!(on(&mut l, "n") && l.running().is_some());
        // 进程没了，状态文件还写着在忙
        child.wait().unwrap();
        assert!(l.poll().status && !on(&mut l, "n") && !waits(&l, "n")); // 关掉的不等
        assert_eq!(l.poll().events, 0);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn agents_run_until_their_meta_says_finished() {
        let d = dir("agent");
        let now = crate::now() as i64;
        let ask = |id: &str, t: i64| format!(r#"{{"type":"api-request","id":"{id}","timestamp":"{}"}}"#, at(t)) + "\n";
        let say = |id: &str, refer: &str, t: i64, stop: &str| {
            format!(r#"{{"type":"assistant","requestRef":"{refer}","timestamp":"{}","message":{{"id":"m{id}","model":"claude-sonnet-5-6","stop_reason":"{stop}","usage":{{"input_tokens":0,"output_tokens":1000}}}}}}"#, at(t)) + "\n"
        };
        let sub = d.join("projects/p/a/subagents");
        let (log, meta) = (sub.join("agent-1.jsonl"), sub.join("agent-1.meta.json"));
        append(&d.join("projects/p/a.jsonl"), &(ask("q0", now - 12) + &say("0", "q0", now - 2, "tool_use")));
        let mut l = live(&d, now, Files::default());
        // 真的进程，免得走“没有状态文件”的规则
        let mut child = std::process::Command::new("sleep").arg("0.6").spawn().unwrap();
        let state = |st: &str| fs::write(d.join(format!("sessions/{}.json", child.id())), format!(r#"{{"pid":{},"sessionId":"a","status":"{st}","statusUpdatedAt":{}}}"#, child.id(), now * 1000)).unwrap();
        state("busy");
        l.poll();
        l.running();
        assert_eq!(l.rate(id_of("a")), (true, Some(100.0)));
        // meta 先写，日志后写
        append(&meta, r#"{"agentType":"Explore","description":"找 \"x\"","toolUseId":"t"}"#);
        append(&log, &ask("q1", now - 5));
        assert!(l.poll().status);
        l.running();
        let key = *l.agents.keys().next().unwrap();
        let a = &l.agents[&key];
        assert_eq!((a.on, a.kind.as_str(), a.title.as_str(), a.model, a.usd), (true, "Explore", "找 \"x\"", NONE, 0.0));
        assert_eq!(l.rate(key), (true, None)); // 正在回答，还没量到
        append(&log, &say("1", "q1", now, "tool_use"));
        let b = l.poll();
        assert_eq!((b.replies.len(), b.replies[0].agent), (1, Some(key)));
        assert!((l.agents[&key].usd - b.replies[0].usd).abs() < 1e-12 && l.agents[&key].model != NONE);
        assert_eq!(l.rate(key), (true, Some(200.0)));
        // 主会话空闲了，后台的还在跑：会话的恒星也留着
        state("idle");
        l.poll();
        l.running();
        assert!(l.agents[&key].on && l.day.sessions[0].busy());
        // 主会话空闲时，没写收工的只留一小会儿
        l.agents.get_mut(&key).unwrap().last -= ALONE;
        l.running();
        assert!(!l.agents[&key].on);
        l.agents.get_mut(&key).unwrap().last += ALONE;
        // 没有新用量、也不是请求的行，不惊动画面
        append(&log, "{\"type\":\"user\"}\n");
        assert!(!l.poll().status);
        // 收工
        fs::write(&meta, r#"{"agentType":"Explore","description":"x","finished":true}"#).unwrap();
        assert!(l.poll().status);
        l.running();
        assert!(!l.agents[&key].on && l.day.sessions[0].idle);
        // 又被叫起来：先有请求行；这次以 end_turn 收尾
        append(&log, &ask("q2", now));
        l.poll();
        l.running();
        assert!(l.agents[&key].on);
        append(&log, &say("2", "q2", now + 1, "end_turn"));
        assert_eq!(l.poll().replies.len(), 1);
        l.running();
        assert!(!l.agents[&key].on);
        // 重新打开也认得：收工的不算；进程一退出，没收工的也不算
        append(&sub.join("workflows/w/agent-2.jsonl"), &ask("q3", now));
        l.poll();
        l.running();
        assert_eq!(l.agents.values().filter(|a| a.on).count(), 1);
        let mut again = live(&d, now, Files::default());
        again.running();
        assert_eq!((again.agents.len(), again.agents.values().filter(|a| a.on).count()), (2, 1));
        assert!((again.agents[&key].usd - l.agents[&key].usd).abs() < 1e-12);
        child.wait().unwrap();
        l.poll();
        l.running();
        assert!(l.agents.values().all(|a| !a.on) && l.day.sessions[0].run == 0);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn usual_day_is_the_mean_of_the_last_seven_used() {
        let d = dir("usual");
        let now = crate::now() as i64;
        let mut l = live(&d, now, Files::default());
        assert_eq!(l.usual(), look::USUAL);
        l.used = vec![100.0, 300.0];
        assert_eq!(l.usual(), 200.0);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn finds_where_a_day_starts() {
        let d = dir("seek");
        let p = d.join("a.jsonl");
        let pad = "x".repeat(20_000);
        let base = 1_798_110_000;
        let mut s = String::new();
        let mut starts = Vec::new();
        for i in 0..600 {
            starts.push(s.len() as u64);
            s += &format!("{{\"type\":\"user\",\"t\":\"{pad}\",\"timestamp\":\"{}\"}}\n", at(base + i * 600));
        }
        fs::write(&p, &s).unwrap();
        for i in [0, 1, 300, 599] {
            let hour = (base + i * 600) / 3600;
            let first = starts[(0..600).find(|j| (base + j * 600) / 3600 == hour).unwrap() as usize];
            let from = seek_hour(&p, s.len() as u64, hour);
            assert!(from <= first && first - from < 4 << 20, "{i}: {from} {first}");
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn names_and_paths() {
        let r = Path::new("/r");
        let s = |p: &str| session_of(r, Path::new(p)).unwrap();
        assert_eq!(s("/r/p/u1.jsonl"), ("u1".into(), "/r/p/u1.jsonl".into()));
        assert_eq!(s("/r/p/u1/subagents/workflows/w/agent-3.jsonl"), ("u1".into(), "/r/p/u1.jsonl".into()));
        assert!(is_status(b"123.json") && !is_status(b"123.key") && !is_status(b".json") && !is_status(b"a.json") && !is_status(b"1.json.tmp"));
        assert_eq!(title(br#"{"type":"ai-title","aiTitle":"x"}"#), Some((2, "x".into())));
        assert!(title(br#"{"type":"user","customTitle":"x"}"#).is_none() && title(br#"{"type":"custom-title","customTitle":" "}"#).is_none());
        assert!(alive(std::process::id(), "") && !alive(std::process::id(), "1") && !alive(u32::MAX, ""));
    }
}

//! 增量扫描 ~/.claude/projects 下的 *.jsonl：只读每个文件上次之后新增的部分。

use crate::seen::{Known, Msg};
use crate::store::{fnv, Db, Files, Key, Tokens};
use crate::walk::{walk, Todo};
use crate::{json, price};
use std::collections::HashSet;
use std::ffi::{c_int, c_void};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

extern "C" {
    fn memchr(s: *const c_void, c: c_int, n: usize) -> *const c_void;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn malloc_trim(pad: usize) -> c_int;
}

pub fn find_byte(h: &[u8], c: u8) -> Option<usize> {
    // SAFETY: 指针和长度来自同一个切片；返回值为空或指向切片内部。
    let p = unsafe { memchr(h.as_ptr().cast(), c as c_int, h.len()) };
    (!p.is_null()).then(|| p as usize - h.as_ptr() as usize)
}

pub static TOTAL: AtomicU64 = AtomicU64::new(0);
pub static DONE: AtomicU64 = AtomicU64::new(0);

/// 去重编号只留这么多天；日志本身早就被 Claude Code 清掉了。
const KEEP_DAYS: u32 = 120;
pub const CHUNK: usize = 1 << 20;
/// 文件系统和磁盘的块大小；直接读盘要求位置、长度、内存地址都对齐到它
const PAGE: usize = 4096;
/// 新增超过这么多（基本只有第一次）就绕过系统的文件缓存直接读盘：
/// 省一次拷贝，也不把别的程序的缓存全挤出去
pub const DIRECT_FROM: u64 = 1 << 30;
const O_DIRECT: c_int = if cfg!(any(target_arch = "arm", target_arch = "aarch64")) { 0o200000 } else { 0o40000 };

/// 去重编号：高 48 位哈希，低 16 位是日期
pub fn event_id(parts: &[&[u8]], hour: u32) -> u64 {
    fnv(parts) & !0xffff | (hour / 24) as u64 & 0xffff
}

#[derive(Debug, PartialEq)]
pub struct Event<'a> {
    pub id: u64,
    pub hour: u32,
    pub model: &'a str,
    pub flags: u8,
    pub t: Tokens,
}

/// `2026-12-24T10:23:39.210Z` → 1970 年起的小时数
pub fn hour_of(ts: &[u8]) -> Option<u32> {
    if ts.len() < 14 || ts[4] != b'-' || ts[7] != b'-' || ts[10] != b'T' {
        return None;
    }
    let n = |a: usize, b: usize| json::num(&ts[a..b]) as i64;
    let days = days_from_civil(n(0, 4), n(5, 7), n(8, 10));
    u32::try_from(days * 24 + n(11, 13)).ok()
}

/// `2026-12-24T10:23:39.210Z` → 1970 年起的秒数
pub fn stamp(ts: &[u8]) -> Option<f64> {
    let n = |a: usize, b: usize| ts.get(a..b).map(|v| json::num(v) as f64);
    Some(hour_of(ts)? as f64 * 3600.0 + n(14, 16)? * 60.0 + n(17, 19)? + n(20, 23).unwrap_or(0.0) / 1e3)
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

/// 读到顶层的 `type` 且不是 assistant。`b` 可以是一行的开头一段。
fn is_other(b: &[u8]) -> bool {
    let mut other = false;
    json::object(b, &mut 0, |k, i| {
        let v = json::value(b, i)?;
        other = k == b"type" && v != b"\"assistant\"";
        (k != b"type").then_some(())
    });
    other
}

pub fn parse_line(line: &[u8]) -> Option<Event<'_>> {
    let (mut ts, mut rid, mut uuid) = (&b""[..], &b""[..], &b""[..]);
    let (mut mid, mut model, mut usage) = (&b""[..], &b""[..], &b""[..]);
    let mut assistant = false;
    json::object(line, &mut 0, |k, i| {
        if k == b"message" {
            return json::object(line, i, |k, i| {
                let v = json::value(line, i)?;
                match k {
                    b"id" => mid = json::text(v),
                    b"model" => model = json::text(v),
                    b"usage" => usage = v,
                    _ => {}
                }
                Some(())
            });
        }
        let v = json::value(line, i)?;
        match k {
            b"type" if json::text(v) == b"assistant" => assistant = true,
            b"type" => return None, // 大半的行在这里就结束，不用看后面的正文
            b"timestamp" => ts = json::text(v),
            b"requestId" => rid = json::text(v),
            b"uuid" => uuid = json::text(v),
            _ => {}
        }
        Some(())
    })?;
    if !assistant || model.is_empty() || model[0] == b'<' {
        return None; // <synthetic>：本地生成的提示，没有用量
    }
    let (mut inp, mut out, mut cw, mut cr, mut w5, mut w1, mut flags) = (0, 0, 0, 0, 0, 0, 0u8);
    json::fields(usage, |k, v| match k {
        b"input_tokens" => inp = json::num(v),
        b"output_tokens" => out = json::num(v),
        b"cache_creation_input_tokens" => cw = json::num(v),
        b"cache_read_input_tokens" => cr = json::num(v),
        b"cache_creation" => {
            json::fields(v, |k, v| match k {
                b"ephemeral_5m_input_tokens" => w5 = json::num(v),
                b"ephemeral_1h_input_tokens" => w1 = json::num(v),
                _ => {}
            });
        }
        b"speed" if json::text(v) == b"fast" => flags |= price::FAST,
        b"inference_geo" if json::text(v) == b"us" => flags |= price::US,
        _ => {}
    })?;
    // 没有分时长明细时，总数按 5 分钟缓存算
    if w5 + w1 < cw {
        w5 = cw - w1;
    }
    if inp + w5 + w1 + cr > 100_000 {
        flags |= price::LONG;
    }
    if inp + out + w5 + w1 + cr == 0 {
        return None;
    }
    let hour = hour_of(ts)?;
    Some(Event {
        id: if mid.is_empty() { event_id(&[b"u", uuid], hour) } else { event_id(&[mid, rid], hour) },
        hour,
        model: std::str::from_utf8(model).ok()?,
        flags,
        t: [inp, out, w5, w1, cr],
    })
}

/// 本轮见到的消息，按编号查；比标准库的 HashMap 省一半内存
#[derive(Default)]
struct Fresh {
    msgs: Vec<Msg>,
    /// 开放寻址：`msgs` 的下标加 1，0 是空位
    slots: Vec<u32>,
}

impl Fresh {
    /// 编号所在的格子，没有就是该放它的空格子
    fn slot(&self, key: u64) -> usize {
        let mask = self.slots.len() - 1;
        let mut i = key as usize & mask;
        while self.slots[i] != 0 && self.msgs[self.slots[i] as usize - 1].key() != key {
            i = (i + 1) & mask;
        }
        i
    }

    fn get(&mut self, key: u64) -> Option<&mut Msg> {
        if self.slots.is_empty() {
            return None;
        }
        let i = self.slots[self.slot(key)] as usize;
        i.checked_sub(1).map(|i| &mut self.msgs[i])
    }

    /// `m` 必须是还没有的
    fn insert(&mut self, m: Msg) {
        if (self.msgs.len() + 1) * 4 > self.slots.len() * 3 {
            self.slots = vec![0; (self.slots.len() * 2).max(1024)];
            for i in 0..self.msgs.len() {
                let s = self.slot(self.msgs[i].key());
                self.slots[s] = i as u32 + 1;
            }
        }
        let s = self.slot(m.key());
        self.msgs.push(m);
        self.slots[s] = self.msgs.len() as u32;
    }
}

struct Sink<'a> {
    db: &'a mut Db,
    fresh: Fresh,
    /// 以前计过、这一轮见到更完整的：先前计的用量
    replaced: Vec<Msg>,
    /// 各型号是否按提示长短分档计价，下标是型号
    tiered: Vec<bool>,
    err: Option<String>,
}

impl Sink<'_> {
    /// 同一条消息会出现多次：偶尔先写半截用量再写完整的，也会随会话复制到别的文件。
    /// 取最完整的用量、最早的时间，结果与读取顺序和分几轮读无关。
    fn add(&mut self, e: &Event) {
        if e.hour < self.db.cutoff || self.err.is_some() {
            return;
        }
        let model = self.db.model_id(e.model);
        self.tiered.extend(self.db.models[self.tiered.len()..].iter().map(|m| price::tier(&price::display(m)).is_some()));
        let flags = if self.tiered[model as usize] { e.flags } else { e.flags & !price::LONG };
        let tag = model << 3 | flags as u16;
        let new = Msg { id: e.id & !0xffff | tag as u64, hour: e.hour, t: e.t.map(|v| v.min(u32::MAX as u64) as u32) };
        if let Some(m) = self.fresh.get(new.key()) {
            *m = m.fuller(new);
            return;
        }
        match self.db.seen.find(new.key()) {
            Ok(Known::No) => self.fresh.insert(new),
            Ok(Known::Counted(_)) => {}
            Ok(Known::With(old)) => {
                let m = old.fuller(new);
                if m != old {
                    self.replaced.push(old);
                    self.fresh.insert(m);
                }
            }
            Err(e) => self.err = Some(e),
        }
    }

    /// 把这一轮的消息计进每小时的数字，有新用量返回 true
    fn finish(self) -> Result<bool, String> {
        let Sink { db, mut fresh, replaced, err, .. } = self;
        if let Some(e) = err {
            return Err(e);
        }
        let key = |m: &Msg| Key { hour: m.hour, model: m.id as u16 >> 3, flags: m.id as u8 & 7 };
        for old in replaced {
            let row = db.rows.get_mut(&key(&old)).filter(|r| r.iter().zip(old.tokens()).all(|(&a, b)| a >= b));
            if let Some(r) = row {
                r.iter_mut().zip(old.tokens()).for_each(|(a, b)| *a -= b);
                if *r == [0; 5] {
                    db.rows.remove(&key(&old));
                }
            } else if let Some(m) = fresh.get(old.key()) {
                // 那一小时已经并进整天的合计，减不出来：保持原来计的，只留编号
                *m = Msg { t: [0; 5], ..old };
            }
        }
        db.seen.recent.retain(|m| fresh.get(m.key()).is_none());
        let mut msgs = fresh.msgs;
        for m in msgs.iter().filter(|m| m.total() > 0) {
            let row = db.rows.entry(key(m)).or_default();
            row.iter_mut().zip(m.tokens()).for_each(|(a, b)| *a += b);
        }
        let any = !msgs.is_empty();
        msgs.append(&mut db.seen.recent);
        msgs.sort_unstable_by_key(Msg::key);
        db.seen.recent = msgs;
        Ok(any)
    }
}

/// 一块内存：前面放上一段剩下的半行，后面 CHUNK 字节读新内容，分界处对齐到 PAGE。没用到的部分不占物理内存。
pub struct Buf {
    mem: Vec<u8>,
    head: usize,
}

impl Buf {
    pub fn new(room: usize) -> Buf {
        let mem = vec![0; room + PAGE + CHUNK];
        let head = room + mem[room..].as_ptr().align_offset(PAGE);
        Buf { mem, head }
    }

    /// 把 `from` 到末尾挪到分界处之前
    fn carry(&mut self, from: usize, end: usize) {
        let n = end - from;
        if n > self.head {
            let mut b = Buf::new(n * 2);
            b.mem[b.head - n..b.head].copy_from_slice(&self.mem[from..end]);
            *self = b;
        } else {
            self.mem.copy_within(from..end, self.head - n);
        }
    }
}

fn read_file(p: &Path, from: u64, direct: bool, buf: &mut Buf, sink: &Mutex<Sink>) -> io::Result<u64> {
    read_events(p, from, direct, buf, |batch| {
        let mut s = sink.lock().unwrap();
        batch.iter().for_each(|e| s.add(e));
    })
}

/// 读 [from, 文件尾) 里的整行，每读一块把其中的用量交给 `each`；返回读到的位置（最后一个换行之后）。
pub fn read_events(p: &Path, from: u64, mut direct: bool, buf: &mut Buf, mut each: impl FnMut(&[Event])) -> io::Result<u64> {
    let mut f = match File::options().read(true).custom_flags(if direct { O_DIRECT } else { 0 }).open(p) {
        Err(_) if direct => File::open(p),
        r => r,
    }?;
    // 从对齐的位置读起，跳过开头已经处理过的
    let mut at = from - from % PAGE as u64;
    let mut skip = (from - at) as usize;
    let (mut pos, mut carry, mut other) = (from, 0, false);
    loop {
        let head = buf.head;
        let n = match f.read_at(&mut buf.mem[head..head + CHUNK], at) {
            Err(_) if direct => {
                (f, direct) = (File::open(p)?, false); // 这个文件系统不支持直接读
                continue;
            }
            r => r?,
        };
        if n < skip {
            return Ok(pos);
        }
        DONE.fetch_add((n - skip) as u64, Relaxed);
        let end = head + n;
        let mut start = head - carry + skip;
        skip = 0;
        let b = &buf.mem[..end];
        let mut last = (0, [0; 5]);
        let mut batch: Vec<Event> = Vec::new();
        while let Some(i) = find_byte(&b[start..], b'\n') {
            // `other`：这一行的开头在前面的块里，已经知道不是要找的
            if let Some(e) = (!other).then(|| parse_line(&b[start..start + i])).flatten() {
                // 同一条消息按内容块拆成连续几行，用量通常相同
                if (e.id, e.t) != last {
                    last = (e.id, e.t);
                    batch.push(e);
                }
            }
            other = false;
            start += i + 1;
            pos = at + start as u64 - head as u64;
        }
        if !batch.is_empty() {
            each(&batch);
        }
        drop(batch);
        if n < CHUNK {
            return Ok(pos); // 到文件尾了；读的时候又长出来的下次再说
        }
        // 剩下半行。几 MB 的行都是别的类型，开头就看得出来，不用攒着
        other = other || is_other(&b[start..]);
        carry = if other { 0 } else { end - start };
        buf.carry(end - carry, end);
        at += n as u64;
    }
}

#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

/// 同一时间只允许一个进程更新存档；别的进程正拿着锁就返回 None，锁文件打不开是错误。
pub fn lock(path: &Path) -> Result<Option<Lock>, String> {
    let fail = |e: io::Error| crate::trf!("存档目录用不了 {}：{}", "Cannot use the data folder {}: {}", path.display(), e);
    let f = File::options().create(true).append(true).open(path).map_err(fail)?;
    // SAFETY: fd 在 f 存活期间有效；LOCK_EX | LOCK_NB。
    if unsafe { flock(f.as_raw_fd(), 2 | 4) } == 0 {
        return Ok(Some(Lock(f)));
    }
    match io::Error::last_os_error() {
        e if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        e => Err(fail(e)),
    }
}

pub fn trim() {
    // SAFETY: 只是让 glibc 把空闲内存还给系统。
    unsafe { malloc_trim(0) };
}

/// 一处日志：根目录、它的目录缓存文件（见 walk.rs）、是不是 Codex 的
pub struct Source {
    pub root: PathBuf,
    pub cache: PathBuf,
    pub codex: bool,
}

#[cfg(test)]
pub fn update(root: &Path, cache: &Path, db: &mut Db, now: u64) -> Result<bool, String> {
    update_all(&[Source { root: root.into(), cache: cache.into(), codex: false }], db, now)
}

/// 有新内容返回 true。`from` 的第一处是 Claude Code 的。
pub fn update_all(from: &[Source], db: &mut Db, now: u64) -> Result<bool, String> {
    recover_cutoff(db, now);
    let names: Vec<Vec<u8>> = from.iter().map(|s| fs::read(&s.cache).unwrap_or_default()).collect();
    let mut walks: Vec<_> = from.iter().zip(&names).map(|(s, n)| walk(&s.root, n, &db.files, now).filter(|w| w.found > 0)).collect();
    if walks.iter().all(Option::is_none) {
        // 日志目录没了或空了：历史照常显示，读取位置也留着
        return if db.rows.is_empty() { Err(crate::trf!("{} 里没有会话记录", "No session logs in {}", from[0].root.display())) } else { Ok(false) };
    }
    for (s, w) in from.iter().zip(&walks) {
        if let Some(b) = w.as_ref().and_then(|w| w.cache(&s.root)) {
            // 只是缓存，写不成或写坏了下次重新列；先写别处再改名，免得留下半份
            let tmp = s.cache.with_extension("dirs.tmp");
            let _ = fs::write(&tmp, b).and_then(|_| fs::rename(&tmp, &s.cache));
        }
    }
    let mut todo: Vec<(Todo, bool)> = Vec::new();
    for (s, w) in from.iter().zip(&mut walks) {
        todo.extend(w.iter_mut().flat_map(|w| std::mem::take(&mut w.todo)).map(|t| (t, s.codex)));
    }
    // 变短说明文件被重写过：从头读，重复的靠编号去掉。Codex 的总是从头读，见 codex.rs
    let from = |(t, codex): &(Todo, bool)| if *codex || t.size < t.old { 0 } else { t.old };
    let bytes = todo.iter().map(|t| t.0.size - from(t)).sum();
    TOTAL.store(bytes, Relaxed);
    DONE.store(0, Relaxed);
    // Claude 的目录一时不在，就先不清理读取位置
    let known: usize = walks.iter().flatten().map(|w| w.known).sum();
    let tidy = walks[0].is_some() && known != db.files.len();
    let gone: Option<HashSet<u64>> = tidy.then(|| walks.iter().flatten().flat_map(|w| w.keys()).collect());
    drop(walks);
    if todo.is_empty() && gone.is_none() {
        return Ok(false);
    }
    todo.sort_by_key(|t| std::cmp::Reverse(t.0.size - from(t)));
    let direct = bytes >= DIRECT_FROM;
    let workers = if direct { 8 } else if bytes < 8 << 20 { 1 } else { 4 };
    let sink = Mutex::new(Sink { db, fresh: Fresh::default(), replaced: Vec::new(), tiered: Vec::new(), err: None });
    let (at, ends) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let work = || {
        let mut buf = Buf::new(4 * CHUNK);
        while let Some(t) = todo.get(at.fetch_add(1, Relaxed)) {
            // 读不了的文件保持原位置，下次再试
            let end = if t.1 {
                crate::codex::read(&t.0.path).map(|f| {
                    let mut s = sink.lock().unwrap();
                    f.iter().for_each(|e| s.add(&e.event()));
                    t.0.size
                })
            } else {
                read_file(&t.0.path, from(t), direct, &mut buf, &sink)
            };
            if let Some(end) = end.ok().filter(|&e| e != t.0.old) {
                ends.lock().unwrap().push((t.0.key, end));
            }
        }
    };
    std::thread::scope(|s| {
        (1..workers).for_each(|_| _ = s.spawn(work));
        work();
    });
    let ends = ends.into_inner().unwrap();
    let changed = sink.into_inner().unwrap().finish()? || gone.is_some() || !ends.is_empty();
    if let Some(keys) = gone {
        db.files.retain(|k, _| keys.contains(k));
    }
    db.files.extend(ends);
    if let Some(last) = db.last_hour(now) {
        db.cutoff = db.cutoff.max((last / 24).saturating_sub(KEEP_DAYS) * 24);
    }
    let first = db.cutoff;
    db.seen.recent.retain(|m| m.hour >= first);
    db.updated = now;
    Ok(changed)
}

/// 旧版按系统时钟定 `cutoff`，时钟跳到未来一次，之后的新消息就全被当成早已计入。
/// 它晚于最后一条已计入的消息就是这种情况：退回到那一条，再把日志从头读一遍，补上漏掉的。
/// 编号可能已被清掉，所以那一小时和更早的一律不再计，宁可少计也不重复。
fn recover_cutoff(db: &mut Db, now: u64) {
    if let Some(last) = db.last_hour(now).filter(|&h| db.cutoff > h + 1) {
        db.cutoff = last + 1;
        db.files = Files::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{update as update_with, *};
    use crate::seen::Seen;
    use std::io::Write;
    use std::path::PathBuf;

    /// 目录缓存放在日志目录里，每次都用上
    fn update(root: &Path, db: &mut Db, now: u64) -> Result<bool, String> {
        update_with(root, &root.join("usage.dirs"), db, now)
    }

    fn line(id: &str, ts: &str, model: &str, out: u64) -> String {
        format!(
            r#"{{"x":"骗人的 \"usage\":{{}}","type":"assistant","timestamp":"{ts}","requestId":"r{id}","uuid":"u","message":{{"id":"m{id}","model":"{model}","content":[{{"type":"text","text":"\"usage\":{{\"output_tokens\":999}}"}}],"usage":{{"input_tokens":2,"cache_creation_input_tokens":30,"cache_read_input_tokens":100,"output_tokens":{out},"cache_creation":{{"ephemeral_1h_input_tokens":10,"ephemeral_5m_input_tokens":20}},"speed":"standard","inference_geo":"global"}}}}}}"#
        )
    }
    fn dir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cu-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("p/s/subagents")).unwrap();
        d
    }
    fn out_sum(db: &Db) -> u64 {
        db.rows.values().map(|t| t[1]).sum()
    }
    const T: &str = "2026-12-24T10:23:39.210Z";
    const NOW: u64 = 1_798_110_000;

    #[test]
    fn parses() {
        let l = line("1", T, "claude-opus-5-6", 7);
        let e = parse_line(l.as_bytes()).unwrap();
        assert_eq!((e.t, e.model, e.flags), ([2, 7, 20, 10, 100], "claude-opus-5-6", 0));
        assert_eq!(civil(e.hour as i64 / 24), (2026, 12, 24));
        assert_eq!(e.hour % 24, 10);
        assert_eq!(stamp(T.as_bytes()), Some(e.hour as f64 * 3600.0 + 23.0 * 60.0 + 39.21));
        assert_eq!((stamp(b"2026-12-24T10:23:39Z"), stamp(b"2026-12-24T10:2")), (stamp(b"2026-12-24T10:23:39.000Z"), None));
        assert!(parse_line(line("1", T, "<synthetic>", 7).as_bytes()).is_none());
        assert!(parse_line(&l.as_bytes()[..l.len() - 1]).is_none());
    }

    #[test]
    fn dates_round_trip() {
        for d in -1000..40_000 {
            let (y, m, dd) = civil(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
    }

    #[test]
    fn incremental_dedupe_and_partial_lines() {
        let d = dir("inc");
        let a = d.join("p/a.jsonl");
        let l1 = line("1", T, "claude-opus-5-6", 5);
        let l2 = line("2", T, "claude-opus-5-6", 11);
        // 两行同一条消息 + 写到一半的第二条
        fs::write(&a, format!("{l1}\n{l1}\n{}", &l2[..40])).unwrap();
        let mut db = Db::default();
        assert!(update(&d, &mut db, NOW).unwrap());
        assert_eq!(out_sum(&db), 5);
        // 补完第二条；另一个会话复制了第一条
        File::options().append(true).open(&a).unwrap().write_all(format!("{}\n", &l2[40..]).as_bytes()).unwrap();
        fs::write(d.join("p/s/subagents/b.jsonl"), format!("{l1}\n{}\n", line("3", T, "claude-sonnet-5-6", 100))).unwrap();
        assert!(update(&d, &mut db, NOW).unwrap());
        assert_eq!(out_sum(&db), 116);
        assert!(!update(&d, &mut db, NOW).unwrap());
        // 文件被重写变短：不重复计
        fs::write(&a, format!("{l1}\n")).unwrap();
        update(&d, &mut db, NOW).unwrap();
        assert_eq!(out_sum(&db), 116);
        // 日志删掉，历史还在
        fs::remove_file(&a).unwrap();
        assert!(update(&d, &mut db, NOW).unwrap());
        assert_eq!((out_sum(&db), db.files.len()), (116, 1));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn keeps_fullest_usage_and_earliest_time() {
        let full = line("1", "2026-12-24T10:00:00.000Z", "claude-opus-5-6", 900);
        let part = line("1", "2026-12-24T10:00:00.000Z", "claude-opus-5-6", 8);
        let copy = line("1", "2026-12-25T03:00:00.000Z", "claude-opus-5-6", 900);
        for (i, order) in [[&part, &full, &copy], [&copy, &full, &part], [&full, &copy, &part]].iter().enumerate() {
            let d = dir(&format!("full{i}"));
            fs::write(d.join("p/a.jsonl"), format!("{}\n{}\n{}\n", order[0], order[1], order[2])).unwrap();
            let mut db = Db::default();
            update(&d, &mut db, NOW).unwrap();
            assert_eq!((db.rows.len(), out_sum(&db), db.seen.len()), (1, 900, 1));
            assert_eq!(db.rows.keys().next().unwrap().hour % 24, 10);
            // 下一轮在别的文件里再见到复制件也不重复计
            fs::write(d.join("p/b.jsonl"), format!("{copy}\n")).unwrap();
            update(&d, &mut db, NOW).unwrap();
            assert_eq!(out_sum(&db), 900);
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn old_copies_after_pruning_are_ignored() {
        let d = dir("old");
        let l = line("1", T, "claude-opus-5-6", 5);
        fs::write(d.join("p/a.jsonl"), format!("{l}\n")).unwrap();
        let mut db = Db::default();
        update(&d, &mut db, NOW).unwrap();
        fs::write(d.join("p/b.jsonl"), format!("{}\n", line("9", "2027-08-01T00:00:00.000Z", "claude-opus-5-6", 1))).unwrap();
        let later = NOW + 220 * 86_400;
        update(&d, &mut db, later).unwrap();
        assert_eq!(db.seen.len(), 1);
        fs::write(d.join("p/c.jsonl"), format!("{l}\n")).unwrap();
        update(&d, &mut db, later).unwrap();
        assert_eq!(out_sum(&db), 6);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn store_survives_damage() {
        let d = dir("db");
        fs::write(d.join("p/a.jsonl"), format!("{}\n", line("1", T, "claude-opus-5-6", 5))).unwrap();
        let mut db = Db::default();
        update(&d, &mut db, NOW).unwrap();
        let p = d.join("usage.db");
        db.save(&p, NOW, 0).unwrap();
        db.save(&p, NOW, 0).unwrap();
        assert_eq!(Db::load(&p).unwrap(), db);
        let mut b = fs::read(&p).unwrap();
        b[30] ^= 1;
        fs::write(&p, &b).unwrap();
        assert_eq!(Db::load(&p).unwrap(), db); // 用 .bak
        fs::write(p.with_extension("bak"), b"x").unwrap();
        assert!(Db::load(&p).is_err());
        fs::remove_dir_all(d).unwrap();
    }

    fn at(day: u64, h: u64) -> String {
        let (y, m, d) = civil((NOW / 86_400 + day) as i64);
        format!("{y}-{m:02}-{d:02}T{h:02}:00:00.000Z")
    }

    #[test]
    fn wrong_clock_loses_nothing() {
        let d = dir("clock");
        let l1 = line("1", T, "claude-opus-5-6", 5);
        // 一条时间戳在未来的，加上系统时钟快了 400 天
        fs::write(d.join("p/a.jsonl"), format!("{l1}\n{}\n", line("f", &at(900, 1), "claude-opus-5-6", 3))).unwrap();
        let mut db = Db::default();
        update(&d, &mut db, NOW + 400 * 86_400).unwrap();
        assert!(db.cutoff as u64 <= NOW / 3600 - 119 * 24);
        for (k, sum) in [(0, 1008), (30, 2008)] {
            fs::write(d.join(format!("p/{k}.jsonl")), format!("{l1}\n{}\n", line(&at(k, 5), &at(k, 5), "claude-opus-5-6", 1000))).unwrap();
            assert!(update(&d, &mut db, NOW + k * 86_400).unwrap());
            assert_eq!(out_sum(&db), sum);
        }
        // 时钟停在 1970 年也一样
        fs::write(d.join("p/z.jsonl"), format!("{l1}\n{}\n", line("z", &at(31, 5), "claude-opus-5-6", 1000))).unwrap();
        update(&d, &mut db, 5).unwrap();
        assert_eq!(out_sum(&db), 3008);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovers_from_a_bad_cutoff() {
        let d = dir("cutoff");
        let l1 = line("1", T, "claude-opus-5-6", 5);
        fs::write(d.join("p/a.jsonl"), format!("{l1}\n")).unwrap();
        let mut db = Db::default();
        update(&d, &mut db, NOW).unwrap();
        // 旧版留下的样子：cutoff 在未来、编号清空、之后的一条读过却没计
        fs::write(d.join("p/b.jsonl"), format!("{l1}\n{}\n", line("2", &at(1, 5), "claude-opus-5-6", 1000))).unwrap();
        let mut size = |f: &str| {
            let p = d.join(f);
            db.files.insert(fnv(&[p.as_os_str().as_encoded_bytes()]), fs::metadata(&p).unwrap().len());
        };
        size("p/a.jsonl");
        size("p/b.jsonl");
        (db.cutoff, db.seen) = ((NOW / 3600) as u32 + 280 * 24, Seen::default());
        for _ in 0..3 {
            update(&d, &mut db, NOW + 86_400).unwrap();
            assert_eq!(out_sum(&db), 1005);
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn fuller_usage_in_a_later_round() {
        let d = dir("part");
        let p = d.join("usage.db");
        let mut db = Db::default();
        let part = line("1", T, "claude-opus-5-6", 8);
        let other = line("2", T, "claude-opus-5-6", 100);
        let full = line("1", "2026-12-24T09:59:59.000Z", "claude-opus-5-6", 1532);
        // 中间经过存盘；最后两轮再见到半截的和完整的都不变
        for (i, (l, sum)) in [(&part, 8), (&other, 108), (&full, 1632), (&part, 1632), (&full, 1632)].iter().enumerate() {
            fs::write(d.join(format!("p/{i}.jsonl")), format!("{l}\n")).unwrap();
            update(&d, &mut db, NOW + 60 * i as u64).unwrap();
            assert_eq!(out_sum(&db), *sum);
            if i == 1 {
                db.seen.rebase(&d, 0, 0, &db.rows).unwrap(); // 从 base 里也查得到
            }
            db.save(&p, NOW, 0).unwrap();
            db = Db::load(&p).unwrap();
        }
        // 和一次读完的结果一样
        let mut once = Db::default();
        update(&d, &mut once, NOW).unwrap();
        assert_eq!(once.rows, db.rows);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn missing_logs_keep_history() {
        let d = dir("nolog");
        let mut db = Db::default();
        assert!(update(&d, &mut db, NOW).is_err());
        assert!(update(&d.join("none"), &mut db, NOW).is_err());
        fs::write(d.join("p/a.jsonl"), format!("{}\n", line("1", T, "claude-opus-5-6", 5))).unwrap();
        update(&d, &mut db, NOW).unwrap();
        fs::remove_file(d.join("p/a.jsonl")).unwrap();
        assert_eq!(update(&d, &mut db, NOW), Ok(false));
        assert_eq!(update(&d.join("none"), &mut db, NOW), Ok(false));
        assert_eq!((out_sum(&db), db.files.len()), (5, 1));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn lock_tells_busy_from_unusable() {
        let d = dir("lock");
        let p = d.join("usage.lock");
        let held = lock(&p).unwrap();
        assert!(held.is_some());
        assert!(lock(&p).unwrap().is_none());
        drop(held);
        assert!(lock(&p).unwrap().is_some());
        assert!(lock(&d.join("none/usage.lock")).is_err());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn directory_cache_sees_every_change() {
        let (d, c) = (dir("walk"), dir("walk-cache"));
        let cache = c.join("usage.dirs"); // 放在外面，写它不会动到日志目录
        let now = crate::now() + 1000; // 刚建的目录也算早就没动过，缓存才会生效
        let l = |i: u32| format!("{}\n", line(&i.to_string(), T, "claude-opus-5-6", 1 << i));
        fs::write(d.join("p/a.jsonl"), l(0)).unwrap();
        fs::write(d.join("p/s/b.jsonl"), l(1)).unwrap();
        fs::write(d.join("p/s/subagents/c.jsonl"), l(2)).unwrap();
        let mut db = Db::default();
        let mut check = |sum: u64, files: usize| {
            update_with(&d, &cache, &mut db, now).unwrap();
            assert_eq!((out_sum(&db), db.files.len()), (sum, files));
            let names = fs::read(&cache).unwrap();
            assert!(!update_with(&d, &cache, &mut db, now).unwrap());
            assert_eq!(names, fs::read(&cache).unwrap());
        };
        check(0b111, 3);
        // 只追加，目录没变
        let mut f = File::options().append(true).open(d.join("p/s/subagents/c.jsonl")).unwrap();
        f.write_all(l(3).as_bytes()).unwrap();
        check(0b1111, 3);
        // 新文件、新的多层目录、不该看的目录和文件
        fs::write(d.join("p/s/subagents/d.jsonl"), l(4)).unwrap();
        fs::create_dir_all(d.join("q/x/y")).unwrap();
        fs::write(d.join("q/x/y/e.jsonl"), l(5)).unwrap();
        fs::create_dir_all(d.join("q/tool-results")).unwrap();
        fs::write(d.join("q/tool-results/no.jsonl"), l(20)).unwrap();
        fs::write(d.join("q/no.json"), l(20)).unwrap();
        std::os::unix::fs::symlink(d.join("p"), d.join("q/link")).unwrap();
        check(0b11_1111, 5);
        // 整个目录改名：内容重读，不重复计
        fs::rename(d.join("q"), d.join("r")).unwrap();
        check(0b11_1111, 5);
        fs::write(d.join("r/x/y/f.jsonl"), l(6)).unwrap();
        fs::remove_dir_all(d.join("p/s")).unwrap();
        check(0b111_1111, 3);
        // 缓存坏了就重新列
        fs::write(&cache, b"broken").unwrap();
        fs::write(d.join("r/x/g.jsonl"), l(7)).unwrap();
        check(0b1111_1111, 4);
        fs::remove_dir_all(c).unwrap();
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn long_lines_and_unaligned_starts() {
        let d = dir("long");
        let a = d.join("p/a.jsonl");
        let big = |kind: &str, n: usize| format!(r#"{{"type":"{kind}","message":{{"content":"{}"}}}}"#, "\"type\":".repeat(n / 7).replace('"', "'"));
        let mut long = line("3", T, "claude-opus-5-6", 4);
        long.insert_str(1, &format!(r#""pad":"{}","#, "x".repeat(6 << 20)));
        let rows = [line("1", T, "claude-opus-5-6", 1), big("user", 5 << 20), line("2", T, "claude-opus-5-6", 2), long, line("4", T, "claude-opus-5-6", 8)];
        let mut db = Db::default();
        fs::write(&a, "").unwrap();
        for (i, r) in rows.iter().enumerate() {
            // 先写半行再写完；半行不推进读取位置
            let mut f = File::options().append(true).open(&a).unwrap();
            let done = f.metadata().unwrap().len();
            f.write_all(&r.as_bytes()[..r.len() / 2]).unwrap();
            update(&d, &mut db, NOW).unwrap();
            assert_eq!(db.files.values().sum::<u64>(), done);
            f.write_all(&r.as_bytes()[r.len() / 2..]).unwrap();
            f.write_all(b"\n").unwrap();
            update(&d, &mut db, NOW).unwrap();
            assert_eq!(out_sum(&db), [1, 1, 3, 7, 15][i]);
        }
        // 直接读盘和普通读结果一样，从头读也一样
        for direct in [false, true] {
            let mut once = Db::default();
            let sink = Mutex::new(Sink { db: &mut once, fresh: Fresh::default(), replaced: vec![], tiered: vec![], err: None });
            let end = read_file(&a, 0, direct, &mut Buf::new(PAGE), &sink).unwrap();
            assert_eq!(end, fs::metadata(&a).unwrap().len());
            sink.into_inner().unwrap().finish().unwrap();
            assert_eq!(once.rows, db.rows);
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn long_flag_only_where_price_depends_on_it() {
        let d = dir("tier");
        let big = |id: &str, model: &str| line(id, T, model, 5).replace("\"cache_read_input_tokens\":100", "\"cache_read_input_tokens\":200000");
        fs::write(d.join("p/a.jsonl"), format!("{}\n{}\n", big("1", "claude-opus-5-6"), big("2", "claude-haiku-5-5"))).unwrap();
        let mut db = Db::default();
        update(&d, &mut db, NOW).unwrap();
        let mut flags: Vec<_> = db.rows.keys().map(|k| (db.models[k.model as usize].as_str(), k.flags)).collect();
        flags.sort();
        assert_eq!(flags, [("claude-haiku-5-5", price::LONG), ("claude-opus-5-6", 0)]);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn damaged_lines_never_panic() {
        let l = line("1", T, "claude-opus-5-6", 7).into_bytes();
        let mut r = 88_172_645_463_325_252u64;
        for _ in 0..50_000 {
            let mut b = l.clone();
            for _ in 0..3 {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                let i = r as usize % b.len();
                match r >> 60 {
                    0..=5 => b[i] = (r >> 40) as u8,
                    6..=9 => _ = b.remove(i),
                    10..=12 => b.truncate(i.max(1)),
                    _ => b.insert(i, b"\"{}[]\\:,"[(r >> 50) as usize % 8]),
                }
                b.resize(b.len().max(1), b'{');
            }
            let _ = (parse_line(&b), is_other(&b));
        }
    }
}

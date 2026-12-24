//! 读 OpenAI Codex 的会话记录：`$CODEX_HOME`（默认 ~/.codex）下的 sessions、archived_sessions。
//! 格式依据 openai/codex 源码里的 RolloutItem（2026-12-24 看的 main）：
//! - 新版每次回复写一行 `token_usage_record`，带回复编号、型号和这一次的用量；
//! - 旧版只有 `token_count` 事件，里面是会话累计和最近一次的用量，型号在前面的 `turn_context` 里；
//! - 放了 7 天的文件会压成 `.jsonl.zst`。
//!
//! 型号取决于前面的行，所以文件变了就从头读；重复的靠编号去掉。型号名前面加 `codex/` 记进存档。

use crate::json;
use crate::price;
use crate::scan::{event_id, find_byte, hour_of, Event, DONE};
use crate::store::Tokens;
use std::ffi::{c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::OnceLock;

pub const PREFIX: &str = "codex/";
/// 正文行可能有几十 MB；要找的行都很短，超过这么长就不攒了
const LINE_MAX: usize = 4 << 20;

pub fn roots(home: &Path) -> [PathBuf; 2] {
    let base = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".codex"));
    [base.join("sessions"), base.join("archived_sessions")]
}

pub struct Found {
    pub id: u64,
    pub hour: u32,
    pub model: String,
    pub flags: u8,
    pub t: Tokens,
}
impl Found {
    pub fn event(&self) -> Event<'_> {
        Event { id: self.id, hour: self.hour, model: &self.model, flags: self.flags, t: self.t }
    }
}

/// 一次用量：输入（含缓存）、缓存读、缓存写、输出（含思考）
#[derive(Clone, Copy, Default, PartialEq)]
struct Usage([u64; 4]);
impl Usage {
    fn parse(v: &[u8]) -> Usage {
        let mut u = [0; 4];
        json::fields(v, |k, v| match k {
            b"input_tokens" => u[0] = json::num(v),
            b"cached_input_tokens" => u[1] = json::num(v),
            b"cache_write_input_tokens" => u[2] = json::num(v),
            b"output_tokens" => u[3] = json::num(v),
            _ => {}
        });
        Usage(u)
    }
    fn tokens(&self) -> Tokens {
        let [input, read, write, out] = self.0;
        let read = read.min(input);
        let write = write.min(input - read);
        [input - read - write, out, write, 0, read]
    }
}

/// 读一个会话文件时记着的东西
#[derive(Default)]
struct Session {
    model: String,
    cwd: String,
    /// 见过 `token_usage_record` 就只认它，不再看 `token_count`
    exact: bool,
    out: Vec<Found>,
}

impl Session {
    fn line(&mut self, line: &[u8]) {
        // 行首就是时间和类型，正文行在这里就能放过
        let head = &line[..line.len().min(400)];
        if !["token_", "turn_context"].iter().any(|k| head.windows(k.len()).any(|w| w == k.as_bytes())) {
            return;
        }
        let (mut ts, mut kind, mut body) = (&b""[..], &b""[..], &b""[..]);
        let ok = json::fields(line, |k, v| match k {
            b"timestamp" => ts = json::text(v),
            b"type" => kind = json::text(v),
            b"payload" => body = v,
            _ => {}
        });
        if ok.is_none() {
            return;
        }
        match kind {
            b"turn_context" => {
                json::fields(body, |k, v| {
                    match k {
                        b"model" => self.model = String::from_utf8_lossy(json::text(v)).into_owned(),
                        b"cwd" => self.cwd = json::string(v),
                        _ => {}
                    }
                });
            }
            b"token_usage_record" => {
                let (mut id, mut model, mut usage) = (&b""[..], &b""[..], Usage::default());
                json::fields(body, |k, v| match k {
                    b"response_id" => id = json::text(v),
                    b"model" => model = json::text(v),
                    b"usage" => usage = Usage::parse(v),
                    _ => {}
                });
                self.exact = true;
                let model = if model.is_empty() { self.model.clone() } else { String::from_utf8_lossy(model).into_owned() };
                self.push(&[b"codex", id], ts, model, usage);
            }
            b"event_msg" if !self.exact => {
                let (mut kind, mut info) = (&b""[..], &b""[..]);
                json::fields(body, |k, v| match k {
                    b"type" => kind = json::text(v),
                    b"info" => info = v,
                    _ => {}
                });
                if kind != b"token_count" {
                    return;
                }
                let (mut total, mut last) = (&b""[..], &b""[..]);
                json::fields(info, |k, v| match k {
                    b"total_token_usage" => total = v,
                    b"last_token_usage" => last = v,
                    _ => {}
                });
                // 没有编号：累计加这一次的数字就足以认出同一条。同一条会重复写（刷新限额时），分叉会话也会整段抄一遍
                let (a, b) = (Usage::parse(total), Usage::parse(last));
                let mut key = [0; 64];
                key.chunks_exact_mut(8).zip(a.0.iter().chain(&b.0)).for_each(|(k, n)| k.copy_from_slice(&n.to_le_bytes()));
                self.push(&[b"codex-count", &key], ts, self.model.clone(), b);
            }
            _ => {}
        }
    }

    fn push(&mut self, id: &[&[u8]], ts: &[u8], model: String, u: Usage) {
        let t = u.tokens();
        let Some(hour) = hour_of(ts).filter(|_| t != [0; 5]) else { return };
        let model = format!("{PREFIX}{}", if model.is_empty() { "unknown" } else { &model });
        let long = price::tier(&price::display(&model)).is_some_and(|n| u.0[0] > n);
        self.out.push(Found { id: event_id(id, hour), hour, model, flags: if long { price::LONG } else { 0 }, t });
    }
}

pub fn read(p: &Path) -> io::Result<Vec<Found>> {
    let f = Counted(File::open(p)?);
    if p.extension().is_some_and(|x| x == "zst") {
        return lines(Zstd::new(f).ok_or(io::ErrorKind::Unsupported)?);
    }
    lines(f)
}

fn lines(f: impl Read) -> io::Result<Vec<Found>> {
    let mut s = Session::default();
    more(f, &mut s)?;
    Ok(s.out)
}

/// 接着读一个还在长的会话文件：记着型号和读到哪里，不用每次从头来
#[derive(Default)]
pub struct Follow {
    s: Session,
    at: u64,
}
impl Follow {
    pub fn more(&mut self, p: &Path) -> io::Result<Vec<Found>> {
        if p.extension().is_some_and(|x| x == "zst") {
            return read(p);
        }
        let mut f = File::open(p)?;
        if f.metadata()?.len() < self.at {
            *self = Follow::default();
        }
        io::Seek::seek(&mut f, io::SeekFrom::Start(self.at))?;
        self.at += more(f, &mut self.s)?;
        Ok(std::mem::take(&mut self.s.out))
    }
    pub fn cwd(&self) -> &str {
        &self.s.cwd
    }
}

/// 返回读过的整行一共多少字节
fn more(mut f: impl Read, s: &mut Session) -> io::Result<u64> {
    let mut done = 0;
    let (mut buf, mut len, mut skip) = (vec![0; 1 << 18], 0, false);
    let mut lost = 0; // 太长丢掉的部分
    loop {
        if len == buf.len() {
            if len >= LINE_MAX {
                lost += len as u64;
                (len, skip) = (0, true); // 这一行太长，丢到换行为止
            } else {
                buf.resize(len * 2, 0);
            }
        }
        let n = f.read(&mut buf[len..])?;
        if n == 0 {
            return Ok(done); // 没有换行的尾巴是还没写完的行，下次再说
        }
        len += n;
        let mut at = 0;
        while let Some(i) = find_byte(&buf[at..len], b'\n') {
            if !std::mem::take(&mut skip) {
                s.line(&buf[at..at + i]);
            }
            at += i + 1;
            done += i as u64 + 1 + std::mem::take(&mut lost);
        }
        buf.copy_within(at..len, 0);
        len -= at;
    }
}

/// 顺便报读取进度
struct Counted(File);
impl Read for Counted {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(b)?;
        DONE.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
}

// ---------- zstd：用到时才载入系统的 libzstd，没有就跳过压缩过的旧记录 ----------

extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
}
#[repr(C)]
struct Span {
    at: *mut c_void,
    size: usize,
    pos: usize,
}
struct Lib {
    new: unsafe extern "C" fn() -> *mut c_void,
    free: unsafe extern "C" fn(*mut c_void) -> usize,
    step: unsafe extern "C" fn(*mut c_void, *mut Span, *mut Span) -> usize,
    is_error: unsafe extern "C" fn(usize) -> u32,
}
fn lib() -> Option<&'static Lib> {
    static LIB: OnceLock<Option<Lib>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: 名字都以 0 结尾；四个函数的签名照 zstd.h（1.x 稳定接口），都非空才转成函数指针。
        unsafe {
            let l = dlopen(c"libzstd.so.1".as_ptr(), 1);
            if l.is_null() {
                return None;
            }
            let f = [c"ZSTD_createDStream", c"ZSTD_freeDStream", c"ZSTD_decompressStream", c"ZSTD_isError"].map(|n| dlsym(l, n.as_ptr()));
            if f.iter().any(|p| p.is_null()) {
                return None;
            }
            Some(Lib {
                new: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> *mut c_void>(f[0]),
                free: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> usize>(f[1]),
                step: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Span, *mut Span) -> usize>(f[2]),
                is_error: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(usize) -> u32>(f[3]),
            })
        }
    })
    .as_ref()
}

struct Zstd<R> {
    f: R,
    lib: &'static Lib,
    ctx: *mut c_void,
    buf: Vec<u8>,
    have: std::ops::Range<usize>,
}
impl<R: Read> Zstd<R> {
    fn new(f: R) -> Option<Self> {
        let lib = lib()?;
        // SAFETY: 建不出来返回空，下面检查。
        let ctx = unsafe { (lib.new)() };
        (!ctx.is_null()).then(|| Zstd { f, lib, ctx, buf: vec![0; 1 << 17], have: 0..0 })
    }
}
impl<R: Read> Read for Zstd<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let mut end = false;
            if self.have.is_empty() {
                let n = self.f.read(&mut self.buf)?;
                (self.have, end) = (0..n, n == 0);
            }
            let mut src = Span { at: self.buf.as_mut_ptr().cast(), size: self.have.end, pos: self.have.start };
            let mut dst = Span { at: out.as_mut_ptr().cast(), size: out.len(), pos: 0 };
            // SAFETY: 两段内存在调用期间有效，库只在 size 以内读写；ctx 由 new 建好。
            let r = unsafe { (self.lib.step)(self.ctx, &mut dst, &mut src) };
            if unsafe { (self.lib.is_error)(r) } != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.have.start = src.pos;
            if dst.pos > 0 || end {
                return Ok(dst.pos);
            }
        }
    }
}
impl<R> Drop for Zstd<R> {
    fn drop(&mut self) {
        // SAFETY: ctx 只在这里释放一次。
        unsafe { (self.lib.free)(self.ctx) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: &str = r#"{"timestamp":"2026-12-24T10:00:00.000Z","type":"turn_context","payload":{"cwd":"/x","model":"gpt-6.2-sol","effort":"high"}}"#;
    fn count(ts: &str, total: [u64; 3], last: [u64; 3]) -> String {
        let u = |u: [u64; 3]| format!(r#"{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{},"reasoning_output_tokens":1,"total_tokens":{}}}"#, u[0], u[1], u[2], u[0] + u[2]);
        format!(r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{},"last_token_usage":{},"model_context_window":400000}},"rate_limits":null}}}}"#, u(total), u(last))
    }
    fn record(id: &str, model: &str, input: u64) -> String {
        format!(r#"{{"timestamp":"2026-12-24T11:00:00.000Z","ordinal":7,"type":"token_usage_record","payload":{{"thread_id":"t","response_id":"{id}","model":"{model}","usage":{{"input_tokens":{input},"cached_input_tokens":600,"cache_write_input_tokens":100,"output_tokens":50,"reasoning_output_tokens":20,"total_tokens":1}},"turn_token_usage":{{"input_tokens":99999}},"thread_token_usage":{{"input_tokens":99999}}}}}}"#)
    }
    fn run(l: &[String]) -> Vec<Found> {
        lines(l.join("\n").as_bytes()).unwrap()
    }

    #[test]
    fn old_format_counts_each_response_once() {
        let a = count("2026-12-24T10:00:01.000Z", [1000, 400, 50], [1000, 400, 50]);
        let b = count("2026-12-24T10:05:00.000Z", [3000, 1900, 90], [2000, 1500, 40]);
        let talk = r#"{"timestamp":"x","type":"response_item","payload":{"text":"\"token_count\" \"turn_context\""}}"#.to_string();
        let f = run(&[CTX.into(), a.clone(), talk, a.clone(), b, String::new()]);
        assert_eq!(f.iter().map(|e| e.t).collect::<Vec<_>>(), [[600, 50, 0, 0, 400], [600, 50, 0, 0, 400], [500, 40, 0, 0, 1500]]);
        assert!(f[0].id == f[1].id && f[1].id != f[2].id); // 重复的一条编号相同，入账时去掉
        assert_eq!((f[0].model.as_str(), f[0].hour % 24), ("codex/gpt-6.2-sol", 10));
    }

    #[test]
    fn new_format_wins_and_long_prompts_are_flagged() {
        let c = count("2026-12-24T11:00:01.000Z", [1000, 600, 50], [1000, 600, 50]);
        let f = run(&[CTX.into(), record("r1", "gpt-6.3-astra", 1000), c, record("r2", "gpt-6.3-astra", 300_000), record("r3", "gpt-5.3-codex", 300_000), String::new()]);
        assert_eq!(f.iter().map(|e| (e.t[0], e.flags)).collect::<Vec<_>>(), [(300, 0), (299_300, price::LONG), (299_300, 0)]);
        assert_eq!(f[0].t, [300, 50, 100, 0, 600]);
    }

    #[test]
    fn unfinished_and_huge_lines() {
        let huge = format!(r#"{{"timestamp":"x","type":"turn_context","payload":"{}"}}"#, "y".repeat(LINE_MAX * 2));
        let f = run(&[CTX.into(), huge, record("r1", "", 1000), record("r2", "", 1000)]);
        assert_eq!((f.len(), f[0].model.as_str()), (1, "codex/gpt-6.2-sol")); // r2 后面没有换行
    }

    #[test]
    fn zstd_matches_plain() {
        let Some(_) = lib() else { return };
        let text = [CTX.into(), record("r1", "gpt-6-luna", 5000), "z".repeat(900_000), record("r2", "gpt-6-luna", 6000), String::new()].join("\n");
        // SAFETY: 签名照 zstd.h；输出缓冲区按 ZSTD_compressBound 的公式留够。
        let packed = unsafe {
            let l = dlopen(c"libzstd.so.1".as_ptr(), 1);
            let f: unsafe extern "C" fn(*mut u8, usize, *const u8, usize, c_int) -> usize = std::mem::transmute(dlsym(l, c"ZSTD_compress".as_ptr()));
            let mut out = vec![0; text.len() + text.len() / 128 + 1024];
            let n = f(out.as_mut_ptr(), out.len(), text.as_ptr(), text.len(), 3);
            out.truncate(n);
            out
        };
        let f = lines(Zstd::new(&packed[..]).unwrap()).unwrap();
        assert_eq!(f.iter().map(|e| e.t[0]).collect::<Vec<_>>(), [4300, 5300]);
        assert!(lines(Zstd::new(&text.as_bytes()[..]).unwrap()).is_err());
    }
}

//! 一个日志文件的节奏：现在是不是正在回答、最近每秒输出多少 token、这一轮说完没有。
//!
//! 依据 2026-12-24 对真实日志写入时机的实测（盯着文件看，每 20 毫秒一次）：
//! - `api-request` 行在请求发出后约 0.1 秒就写进日志；
//! - 回复的各行要等整条说完才一起写，每行的时间戳是那一块说完的时刻，`requestRef` 指回那条请求。
//!
//! 所以两者之间就是“正在回答”。用时从请求算起；没有请求行的旧版日志，从它前面最近的用户行或附件行算起。

use crate::{json, scan, store::fnv};

/// 最近几次、越旧越轻
const KEEP: usize = 6;
const FADE: f64 = 0.6;
/// 太短的一次不准：输出至少这么多 token、至少这么多秒
const LEAST: (u64, f64) = (50, 0.3);
/// 说完以后这么久没有新的，就不算在流了
pub const HOLD: f64 = 30.0;
/// 请求发出后最多等这么久
const WAIT: f64 = 600.0;

#[derive(Default, Clone, Debug)]
pub struct Pace {
    /// 最近一次请求：编号和时间
    ask: (u64, f64),
    /// 最近的用户行或附件行
    user: f64,
    /// 每条回复：编号、开始、说完的时间、token
    runs: Vec<(u64, f64, f64, u64)>,
    /// 请求发出去了，还没等到回复
    waiting: bool,
    /// 最后一次回复的时间
    last: f64,
    /// 最后一条回复是收尾的，后面没有再发请求
    pub ended: bool,
}

impl Pace {
    /// 依次看每一行；别的行、残缺的行不理会
    pub fn line(&mut self, l: &[u8]) {
        let (mut kind, mut ts, mut id, mut refer) = (&b""[..], &b""[..], &b""[..], &b""[..]);
        let (mut mid, mut stop, mut model, mut out) = (&b""[..], &b""[..], &b""[..], 0);
        let quick = l.starts_with(b"{\"type\":\"api-request\"");
        let whole = json::object(l, &mut 0, |k, i| {
            if k == b"message" {
                return json::object(l, i, |k, i| {
                    let v = json::value(l, i)?;
                    match k {
                        b"id" => mid = json::text(v),
                        b"stop_reason" => stop = json::text(v),
                        b"model" => model = json::text(v),
                        b"usage" => _ = json::fields(v, |k, v| if k == b"output_tokens" { out = json::num(v) }),
                        _ => {}
                    }
                    Some(())
                });
            }
            let v = json::value(l, i)?;
            match k {
                b"type" => kind = json::text(v),
                b"timestamp" => ts = json::text(v),
                b"id" => id = json::text(v),
                b"requestRef" => refer = json::text(v),
                _ => {}
            }
            // 请求行后面是一大段参数，要的都在前头
            (!quick || id.is_empty() || ts.is_empty()).then_some(())
        });
        if whole.is_none() && (id.is_empty() || ts.is_empty() || !quick) {
            return;
        }
        let Some(t) = scan::stamp(ts) else { return };
        match kind {
            b"user" | b"attachment" => self.user = t,
            b"api-request" => {
                self.ask = (fnv(&[id]), t);
                (self.waiting, self.ended) = (true, false);
            }
            b"assistant" => {
                self.waiting = false;
                self.last = self.last.max(t);
                self.ended = !matches!(stop, b"" | b"tool_use" | b"pause_turn" | b"max_tokens");
                if model.first().is_none_or(|c| *c == b'<') {
                    return;
                }
                let key = fnv(&[mid]);
                if let Some(r) = self.runs.iter_mut().find(|r| r.0 == key) {
                    (r.2, r.3) = (r.2.max(t), r.3.max(out)); // 一条回复按内容块拆成几行
                    return;
                }
                let from = if !refer.is_empty() && self.ask.0 == fnv(&[refer]) { self.ask.1 } else { self.user };
                self.runs.push((key, from, t, out));
                if self.runs.len() > KEEP {
                    self.runs.remove(0);
                }
            }
            _ => {}
        }
    }

    /// 最近几次的加权平均，还没有可用的就是 None
    fn speed(&self) -> Option<f64> {
        let ok = self.runs.iter().rev().filter(|r| r.1 > 0.0 && r.3 >= LEAST.0 && r.2 - r.1 >= LEAST.1);
        let (mut tok, mut secs, mut w) = (0.0, 0.0, 1.0);
        for r in ok {
            tok += r.3 as f64 * w;
            secs += (r.2 - r.1) * w;
            w *= FADE;
        }
        (secs > 0.0).then(|| tok / secs)
    }

    /// 有没有要让画面知道的变化：发了请求、说完了、收尾了
    pub fn mark(&self) -> (bool, bool, f64) {
        (self.waiting, self.ended, self.last)
    }

    /// 到什么时候为止算在流
    pub fn until(&self) -> f64 {
        if self.waiting { self.ask.1 + WAIT } else { self.last + HOLD }
    }
    /// (在不在流, 每秒多少 token)
    pub fn now(&self, now: f64) -> (bool, Option<f32>) {
        let on = now < self.until();
        (on, self.speed().filter(|_| on).map(|v| v as f32))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn ask(id: &str, t: i64) -> String {
        format!(r#"{{"type":"api-request","sessionId":"s","id":"{id}","timestamp":"{}","params":{{"x":[1,{{}}]}}}}"#, at(t))
    }
    fn say(mid: &str, refer: &str, t: i64, out: u64, stop: &str) -> String {
        format!(r#"{{"message":{{"id":"{mid}","model":"claude-opus-5-6","stop_reason":"{stop}","usage":{{"output_tokens":{out}}}}},"requestRef":"{refer}","type":"assistant","timestamp":"{}"}}"#, at(t))
    }
    fn at(t: i64) -> String {
        format!("2026-12-24T11:{:02}:{:02}.500Z", t / 60, t % 60)
    }
    fn feed(p: &mut Pace, l: &[String]) {
        l.iter().for_each(|l| p.line(l.as_bytes()));
    }
    const T0: f64 = 1_798_110_000.5;

    #[test]
    fn speed_counts_from_the_request() {
        let mut p = Pace::default();
        assert_eq!(p.now(T0), (false, None));
        feed(&mut p, &[ask("a", 10)]);
        // 正在回答，但还不知道多快
        assert_eq!(p.now(T0 + 40.0), (true, None));
        // 一条回复拆成三行；中间插进来的附件行不影响起点
        let user = r#"{"type":"attachment","timestamp":"2026-12-24T11:00:18.500Z"}"#.to_string();
        feed(&mut p, &[user, say("m", "a", 14, 1000, "tool_use"), say("m", "a", 20, 1000, "tool_use")]);
        assert_eq!(p.now(T0 + 20.0), (true, Some(100.0)));
        assert!(p.now(T0 + 49.0).0 && !p.now(T0 + 50.0).0 && !p.ended);
        // 下一个请求一发出就又算在流，用最近的速率
        feed(&mut p, &[ask("b", 100)]);
        assert_eq!(p.now(T0 + 300.0), (true, Some(100.0)));
        // 加权：新的一次 200/秒 × 10 秒，旧的 100/秒 × 10 秒 × 0.6
        feed(&mut p, &[say("n", "b", 110, 2000, "end_turn")]);
        assert!((p.now(T0 + 111.0).1.unwrap() - 2600.0 / 16.0).abs() < 1e-3 && p.ended);
        feed(&mut p, &[ask("c", 120)]);
        assert!(!p.ended);
    }

    #[test]
    fn short_replies_and_old_logs() {
        let mut p = Pace::default();
        // 没有请求行：从最近的用户行算起
        feed(&mut p, &[r#"{"type":"user","message":{"content":"x"},"timestamp":"2026-12-24T11:00:10.500Z"}"#.into(), say("m", "", 20, 500, "tool_use")]);
        assert_eq!(p.now(T0 + 21.0).1, Some(50.0));
        // 太少、太快的都不算
        feed(&mut p, &[say("few", "", 21, 49, "tool_use"), ask("q", 22), say("fast", "q", 22, 900, "tool_use")]);
        assert_eq!(p.now(T0 + 23.0).1, Some(50.0));
        // 本地生成的提示、残缺的行
        p.line(br#"{"message":{"id":"z","model":"<synthetic>","usage":{"output_tokens":900}},"type":"assistant","timestamp":"2026-12-24T11:00:29.500Z"}"#);
        p.line(br#"{"message":{"id":"z","model":"claude-opus-5-6","usage":{"output_"#);
        assert_eq!((p.runs.len(), p.now(T0 + 30.0).1), (3, Some(50.0)));
    }
}

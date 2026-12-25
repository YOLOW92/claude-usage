//! 今天的会话表：每条消息记着属于哪个会话，合计由消息加出来。这里不碰文件监听和界面，方便测试。
//!
//! 用量以存档为准（同样的去重、同样的“取最完整、算最早”），日志只用来认每条消息属于哪个会话，
//! 所以当天合计和主窗口的“今天”总是同一个数。`usage.today` 只是缓存：丢了、坏了、过了零点都重新扫一遍。

use crate::price;
use crate::scan::Event;
use crate::seen::Msg;
use crate::store::{checked, checksum, fnv, word, Files, Hashed, Rd, Rows, Tokens, DAY};
use crate::view::Val;
use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasherDefault;
use std::path::Path;

const MAGIC: &[u8; 8] = b"CUTODAY1";
/// 不知道属于哪个会话（日志已经删了）；也表示“还没定型号”
pub const NONE: u16 = u16::MAX;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Session {
    pub id: u64,
    pub title: String,
    /// 名字的来历：3 用户起的、2 自动起的、1 运行状态文件里的、0 没有
    pub rank: u8,
    /// 工作目录的最后一段
    pub cwd: String,
    /// 日志建立的时间；没有名字时显示它，两个会话抄了同一条消息时早的算
    pub born: i64,
    /// 最后一次有动静
    pub last: i64,
    /// 从什么时候起一直在画面上（在跑，或者答完了在等人），0 是不在
    pub run: i64,
    /// 答完了在等人
    pub idle: bool,
    /// 定颜色的型号和深浅，当天不变
    pub model: u16,
    pub shade: u8,
}
impl Session {
    pub fn busy(&self) -> bool {
        self.run > 0 && !self.idle
    }
    pub fn name(&self, off: i64) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        let t = (self.born + off).rem_euclid(86_400) / 60;
        let dir = if self.cwd.is_empty() { crate::lang::tr("会话", "Session") } else { &self.cwd };
        format!("{dir} {:02}:{:02}", t / 60, t % 60)
    }
    /// 名字只会换成来历同样可靠或更可靠的
    pub fn call(&mut self, rank: u8, title: String) -> bool {
        let new = rank >= self.rank && !title.trim().is_empty() && title != self.title;
        if new {
            (self.rank, self.title) = (rank, title);
        }
        new
    }
}

/// 48 位编号的低位和高位都要散开，标准库的表两头都用
fn slot(key: u64) -> u64 {
    key | key << 48
}

#[derive(Default)]
pub struct Day {
    /// 本地日（1970 年起）和时区偏移秒数
    pub day: i64,
    pub off: i64,
    pub models: Vec<String>,
    /// 是否按提示长短分档计价
    tiered: Vec<bool>,
    pub sessions: Vec<Session>,
    msgs: HashMap<u64, (Msg, u16), BuildHasherDefault<Hashed>>,
    /// 今天的 (会话, 型号 << 3 | 标志) → 用量
    rows: BTreeMap<(u16, u16), Tokens>,
}

impl Day {
    pub fn new(day: i64, off: i64, models: &[String]) -> Day {
        let mut d = Day { day, off, ..Day::default() };
        models.iter().for_each(|m| _ = d.model(m));
        d
    }
    /// 今天从哪个 UTC 小时开始；时区差不是整小时的地方照 view.rs 的归法
    pub fn first(&self) -> i64 {
        self.day * 24 - self.off.div_euclid(3600)
    }
    pub fn has(&self, hour: u32) -> bool {
        (self.first()..self.first() + 24).contains(&(hour as i64))
    }

    pub fn model(&mut self, m: &str) -> u16 {
        let i = self.models.iter().position(|x| x == m).unwrap_or_else(|| {
            self.models.push(m.into());
            self.tiered.push(price::tier(&price::display(m)).is_some());
            self.models.len() - 1
        });
        i as u16
    }
    pub fn find(&self, id: u64) -> Option<u16> {
        self.sessions.iter().position(|s| s.id == id).map(|i| i as u16)
    }
    pub fn session(&mut self, id: u64) -> u16 {
        self.find(id).unwrap_or_else(|| {
            self.sessions.push(Session { id, model: NONE, ..Session::default() });
            self.sessions.len() as u16 - 1
        })
    }

    /// 存档里已经计过的消息
    pub fn seed(&mut self, m: Msg) {
        self.put(m, NONE);
    }
    /// `seed` 之后调用：先把存档里今天的合计整个记在“不知道归谁”名下，之后在日志里认出一条就划走一条。
    /// 旧存档转来的消息只有编号没有用量，靠这一步合计才和主窗口一致。
    pub fn fill(&mut self, all: &Rows) {
        let mut sums: BTreeMap<u16, Tokens> = BTreeMap::new();
        for (k, t) in all.iter().filter(|(k, _)| k.flags & DAY == 0 && self.has(k.hour)) {
            sums.entry(k.model << 3 | k.flags as u16).or_default().iter_mut().zip(t).for_each(|(a, b)| *a += b);
        }
        for (tag, t) in sums {
            let r = self.rows.entry((NONE, tag)).or_default();
            *r = t;
            if *r == [0; 5] {
                self.rows.remove(&(NONE, tag));
            }
        }
    }
    /// 只有编号的一条认出来了
    fn claim(&mut self, m: Msg) {
        let k = (NONE, m.id as u16);
        if let Some(r) = self.rows.get_mut(&k).filter(|_| (self.day * 24 - self.off.div_euclid(3600)..).contains(&(m.hour as i64))) {
            r.iter_mut().zip(m.tokens()).for_each(|(a, b)| *a = a.saturating_sub(b));
            if *r == [0; 5] {
                self.rows.remove(&k);
            }
        }
    }
    pub fn knows(&self, e: &Event) -> bool {
        self.msgs.contains_key(&slot(e.id >> 16))
    }
    fn put(&mut self, m: Msg, s: u16) {
        self.msgs.insert(slot(m.key()), (m, s));
        self.tally(m, s, true);
    }
    fn tally(&mut self, m: Msg, s: u16, plus: bool) {
        if !self.has(m.hour) || m.total() == 0 {
            return;
        }
        let k = (s, m.id as u16);
        let r = self.rows.entry(k).or_default();
        r.iter_mut().zip(m.tokens()).for_each(|(a, b)| *a = if plus { *a + b } else { a.saturating_sub(b) });
        if *r == [0; 5] {
            self.rows.remove(&k);
        }
    }
    fn cost(&self, tag: u16, t: &Tokens) -> f64 {
        price::cost(&self.models[tag as usize >> 3], tag as u8 & 7, t)
    }

    /// 日志里见到一条用量。今天的合计变了就返回多了多少钱。
    pub fn add(&mut self, e: &Event, s: u16) -> Option<f64> {
        if (e.hour as i64) < self.first() - 24 {
            return None;
        }
        let model = self.model(e.model);
        let flags = if self.tiered[model as usize] { e.flags } else { e.flags & !price::LONG };
        let new = Msg { id: e.id & !0xffff | (model << 3 | flags as u16) as u64, hour: e.hour, t: e.t.map(|v| v.min(u32::MAX as u64) as u32) };
        let old = self.msgs.get(&slot(new.key())).copied();
        // 全是 0 的是旧存档转来的，只知道是哪个 UTC 日计过的。日子对得上就照日志记，更晚的是复制件
        if old.is_some_and(|(m, _)| m.total() == 0 && new.hour / 24 > m.hour / 24) {
            return None;
        }
        let Some((old, was)) = old.filter(|o| o.0.total() > 0) else {
            if old.is_some() {
                self.claim(new);
            }
            self.put(new, s);
            return self.has(new.hour).then(|| self.cost(new.id as u16, &new.tokens()));
        };
        let m = old.fuller(new);
        let mine = was == NONE || self.sessions[s as usize].born < self.sessions[was as usize].born;
        let s = if mine { s } else { was };
        if (m, s) == (old, was) {
            return None;
        }
        self.tally(old, was, false);
        self.put(m, s);
        let usd = |m: &Msg| if self.has(m.hour) { self.cost(m.id as u16, &m.tokens()) } else { 0.0 };
        (m != old).then(|| usd(&m) - usd(&old))
    }

    /// 各型号的用量，金额从高到低；写法不同但是同一型号的合在一起
    pub fn mix(&self, of: impl Fn(u16) -> bool) -> Vec<(u16, Val)> {
        let mut v: Vec<(u16, Val)> = Vec::new();
        for (&(_, tag), t) in self.rows.iter().filter(|r| of(r.0 .0)) {
            let (m, val) = (tag >> 3, Val { tok: t.iter().sum(), usd: self.cost(tag, t) });
            let core = price::core(&self.models[m as usize]);
            match v.iter_mut().find(|x| price::core(&self.models[x.0 as usize]) == core) {
                Some(x) => x.1.add(val),
                None => v.push((m, val)),
            }
        }
        v.sort_by(|a, b| b.1.usd.total_cmp(&a.1.usd).then(b.1.tok.cmp(&a.1.tok)));
        v
    }
    pub fn sum(&self, of: impl Fn(u16) -> bool) -> Val {
        let mut v = Val::default();
        self.rows.iter().filter(|r| of(r.0 .0)).for_each(|(k, t)| v.add(Val { tok: t.iter().sum(), usd: self.cost(k.1, t) }));
        v
    }
    pub fn total(&self) -> Val {
        self.sum(|_| true)
    }
    /// 今天有几条消息、几条不知道属于谁
    pub fn count(&self) -> (usize, usize) {
        let today = || self.msgs.values().filter(|m| self.has(m.0.hour) && m.0.total() > 0);
        (today().count(), today().filter(|m| m.1 == NONE).count())
    }

    /// (系列, 该系列从新到旧的名次)，和 view.rs 里的配色一致
    pub fn tint(&self, model: u16) -> (u8, u8) {
        let of = |m: &str| (price::core(m).to_string(), price::version(price::core(m)));
        let me = of(&self.models[model as usize]).1;
        let mut newer: Vec<_> = self.models.iter().map(|m| of(m)).filter(|o| o.1 .0 == me.0 && o.1 .1 > me.1).collect();
        newer.sort();
        newer.dedup();
        (me.0, newer.len().min(254) as u8)
    }

    /// 给有用量、还没定颜色的会话定下型号和深浅。深浅按同一型号里出现的先后错开。
    pub fn paint(&mut self) {
        let mut todo: Vec<u16> = (0..self.sessions.len() as u16).filter(|&i| self.sessions[i as usize].model == NONE).collect();
        todo.sort_by_key(|&i| (self.sessions[i as usize].born, self.sessions[i as usize].id));
        for i in todo {
            let Some(&(m, _)) = self.mix(|s| s == i).first() else { continue };
            let core = |m: u16| price::core(&self.models[m as usize]);
            let n = self.sessions.iter().filter(|s| s.model != NONE && core(s.model) == core(m)).count();
            let s = &mut self.sessions[i as usize];
            (s.model, s.shade) = (m, n.min(255) as u8);
        }
    }

    /// 过了零点：昨天的消息只留作去重，颜色重新分
    pub fn roll(&mut self) {
        self.day += 1;
        let keep = self.first() - 24;
        self.msgs.retain(|_, m| m.0.hour as i64 >= keep);
        self.rows.clear();
        let all: Vec<_> = self.msgs.values().copied().collect();
        all.into_iter().for_each(|(m, s)| self.tally(m, s, true));
        self.sessions.iter_mut().for_each(|s| (s.model, s.shade) = (NONE, 0));
        self.paint();
    }

    // ---------- 缓存 ----------

    /// `files` 是读过的日志各读到了哪里
    pub fn save(&self, p: &Path, root: u64, files: &[(u64, u64)]) -> std::io::Result<()> {
        let mut o = MAGIC.to_vec();
        let w = |o: &mut Vec<u8>, v: u64| o.extend_from_slice(&v.to_le_bytes());
        let text = |o: &mut Vec<u8>, s: &str| {
            w(o, s.len() as u64);
            o.extend_from_slice(s.as_bytes());
        };
        [self.day as u64, self.off as u64, root, self.models.len() as u64].iter().for_each(|&v| w(&mut o, v));
        self.models.iter().for_each(|m| text(&mut o, m));
        w(&mut o, self.sessions.len() as u64);
        for s in &self.sessions {
            [s.id, s.born as u64, s.last as u64, s.rank as u64 | (s.shade as u64) << 8 | (s.model as u64) << 16].iter().for_each(|&v| w(&mut o, v));
            text(&mut o, &s.title);
            text(&mut o, &s.cwd);
        }
        // 用量也留一份：旧存档转来的消息在存档里只有编号
        let own: Vec<_> = self.msgs.values().filter(|m| m.1 != NONE && m.0.total() > 0).collect();
        w(&mut o, own.len() as u64);
        for (m, s) in own {
            o.extend_from_slice(&m.bytes());
            w(&mut o, *s as u64);
        }
        files.iter().for_each(|&(k, v)| [k, v].iter().for_each(|&v| w(&mut o, v)));
        let c = checksum(&o);
        w(&mut o, c);
        let tmp = p.with_extension("today.tmp");
        std::fs::write(&tmp, o)?;
        std::fs::rename(tmp, p)
    }

    /// 读回会话和各条消息的归属；不是今天的、别的日志目录的都不要。返回各日志读到的位置。
    /// `bare`：这个编号在存档里是不是计过、但没留用量
    pub fn restore(&mut self, p: &Path, root: u64, mut bare: impl FnMut(u64) -> bool) -> Option<Files> {
        let b = std::fs::read(p).ok()?;
        let mut r = Rd(checked(&b)?);
        if r.take(8)? != MAGIC || [r.u64()?, r.u64()?, r.u64()?] != [self.day as u64, self.off as u64, root] {
            return None;
        }
        fn text(r: &mut Rd) -> Option<String> {
            let n = r.u64()? as usize;
            String::from_utf8(r.take(n)?.to_vec()).ok()
        }
        // 存档里的型号次序可能不同，换成现在的编号
        let mut models = Vec::new();
        for _ in 0..r.u64()? {
            models.push(self.model(&text(&mut r)?));
        }
        let mut all = Vec::new();
        for _ in 0..r.u64()? {
            let [id, born, last, look] = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
            let model = models.get((look >> 16) as usize).copied().unwrap_or(NONE);
            all.push(Session { id, title: text(&mut r)?, rank: look as u8, cwd: text(&mut r)?, born: born as i64, last: last as i64, run: 0, idle: false, model, shade: (look >> 8) as u8 });
        }
        let n = r.u64()? as usize;
        let own = r.take(n.checked_mul(40)?)?;
        let n = all.len();
        self.sessions = all;
        for c in own.chunks_exact(40) {
            let (mut m, s) = (Msg::from_bytes(c), word(&c[32..]) as u16);
            let Some(&model) = models.get(m.id as u16 as usize >> 3).filter(|_| (s as usize) < n) else { continue };
            m.id = m.id & !0xffff | (model << 3) as u64 | m.id & 7;
            match self.msgs.get(&slot(m.key())).copied() {
                Some((old, _)) if old.total() == 0 => self.claim(m),
                Some((old, was)) => {
                    self.tally(old, was, false);
                    m = old.fuller(m);
                }
                None if bare(m.key()) => self.claim(m),
                None => {}
            }
            self.put(m, s);
        }
        Some(r.0.chunks_exact(16).map(|c| (word(c), word(&c[8..]))).collect())
    }
}

pub fn id_of(name: &str) -> u64 {
    fnv(&[name.as_bytes()])
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const H: u32 = 499_475; // 2026-12-24T11Z，东京 20 点
    const JST: i64 = 32_400;
    fn day() -> Day {
        Day::new((H as i64 + 9).div_euclid(24), JST, &["claude-opus-5-6".into()])
    }
    fn ev(id: u64, hour: u32, model: &str, out: u64) -> Event<'_> {
        Event { id: id << 16, hour, model, flags: 0, t: [0, out, 0, 0, 0] }
    }
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn counts_each_message_once() {
        let mut d = day();
        let (a, b) = (d.session(1), d.session(2));
        d.sessions[b as usize].born = 9;
        let one = price::cost("claude-opus-5-6", 0, &[0, 1000, 0, 0, 0]);
        assert!(close(d.add(&ev(1, H, "claude-opus-5-6", 100), a).unwrap(), one / 10.0));
        // 更完整的补差额；同样的、半截的、别的会话抄去的都不再计
        assert!(close(d.add(&ev(1, H, "claude-opus-5-6", 1000), a).unwrap(), one * 0.9));
        for (n, s) in [(1000, a), (100, a), (1000, b)] {
            assert_eq!(d.add(&ev(1, H, "claude-opus-5-6", n), s), None);
        }
        assert_eq!((d.total().tok, d.sum(|s| s == b).tok, d.count()), (1000, 0, (1, 0)));
        // 昨天的不计，今天再见到它的复制件也不计；更早的不留
        assert_eq!(d.add(&ev(2, H - 24, "claude-opus-5-6", 7), a), None);
        assert_eq!(d.add(&ev(2, H, "claude-opus-5-6", 7), a), None);
        assert_eq!(d.add(&ev(3, H - 60, "claude-opus-5-6", 7), a), None);
        assert_eq!((d.total().tok, d.msgs.len()), (1000, 2));
        // 先见到复制件：归日志建得早的那个
        assert!(d.add(&ev(4, H, "claude-opus-5-6", 5), b).is_some());
        assert_eq!(d.add(&ev(4, H, "claude-opus-5-6", 5), a), None);
        assert_eq!((d.sum(|s| s == a).tok, d.sum(|s| s == b).tok), (1005, 0));
    }

    #[test]
    fn archive_amounts_win_and_get_an_owner() {
        let mut d = day();
        let msg = |id: u64, hour, out| Msg { id: id << 16, hour, t: [0, out, 0, 0, 0] };
        d.seed(msg(5, H, 50));
        d.seed(msg(6, H - 24, 50));
        // 旧存档转来的只知道是哪个 UTC 日
        d.seed(msg(7, H / 24 * 24, 0));
        d.seed(msg(8, H / 24 * 24 - 24, 0));
        // 存档里今天一共 170：第 5 条的 50、第 7 条的 50、日志已经没了的 70
        let key = |hour, flags| crate::store::Key { hour, model: 0, flags };
        d.fill(&[(key(H, 0), [0, 170, 0, 0, 0]), (key(H - 24, 0), [0, 9, 0, 0, 0]), (key(H, DAY), [0, 9, 0, 0, 0])].into());
        assert_eq!((d.total().tok, d.count()), (170, (1, 1)));
        let a = d.session(1);
        for id in [5, 6, 7, 8, 5, 7] {
            d.add(&ev(id, H, "claude-opus-5-6", 50), a);
            assert_eq!(d.total().tok, 170, "{id}");
        }
        assert_eq!((d.sum(|s| s == a).tok, d.sum(|s| s == NONE).tok, d.count()), (100, 70, (2, 0)));
    }

    #[test]
    fn midnight() {
        let mut d = day();
        let a = d.session(1);
        d.add(&ev(1, H, "claude-opus-5-6", 100), a);
        // 东京零点是 15Z；零点刚过、日期还没切换时到的不算今天，切换后就算
        assert_eq!(d.add(&ev(2, H + 4, "claude-opus-5-6", 7), a), None);
        d.paint();
        assert_eq!((d.total().tok, d.sessions[0].model), (100, 0));
        d.roll();
        assert_eq!((d.total().tok, d.count(), d.sessions[0].model), (7, (1, 0), 0));
        d.roll();
        assert_eq!((d.total().tok, d.msgs.len(), d.sessions[0].model), (0, 1, NONE));
    }

    #[test]
    fn colours_stay_for_the_day_and_differ_within_a_model() {
        let mut d = day();
        for i in 0..3 {
            let s = d.session(10 + i);
            d.sessions[s as usize].born = 100 - i as i64;
            d.add(&ev(20 + i, H, "claude-opus-5-6", 100), s);
        }
        d.paint();
        let look = |d: &Day| d.sessions.iter().map(|s| (s.model, s.shade)).collect::<Vec<_>>();
        assert_eq!(look(&d), [(0, 2), (0, 1), (0, 0)]);
        // 后来换了型号、来了新会话，原来的都不变
        d.add(&ev(30, H, "claude-sonnet-5-6", 1_000_000), 0);
        let s = d.session(99);
        d.add(&ev(31, H, "us.anthropic.claude-opus-5-6-v1:0", 1), s);
        d.paint();
        assert_eq!(look(&d)[..3], [(0, 2), (0, 1), (0, 0)]);
        assert_eq!(d.sessions[3].shade, 3);
        assert_eq!((d.mix(|s| s == 0).len(), d.mix(|_| true).len()), (2, 2));
        d.model("claude-opus-5-9");
        assert_eq!((d.tint(0), d.tint(1)), ((0, 1), (1, 0)));
    }

    #[test]
    fn cache_round_trip() {
        let p = std::env::temp_dir().join(format!("cu-today-{}", std::process::id()));
        let mut d = day();
        let a = d.session(1);
        d.sessions[0].call(2, "自动".into());
        assert!(d.sessions[0].call(3, "名字".into()) && !d.sessions[0].call(2, "自动".into()) && !d.sessions[0].call(3, " ".into()));
        d.add(&ev(1, H, "claude-sonnet-5-6", 100), a);
        d.paint();
        d.save(&p, 5, &[(7, 70), (8, 80)]).unwrap();
        // 用量来自存档，归属和颜色来自缓存
        let mut e = Day::new(d.day, JST, &["x".into(), "claude-sonnet-5-6".into()]);
        e.seed(Msg { id: 1 << 16 | 1 << 3, hour: H, t: [0, 100, 0, 0, 0] });
        e.seed(Msg { id: 2 << 16 | 1 << 3, hour: H, t: [0, 1, 0, 0, 0] });
        let f = e.restore(&p, 5, |_| false).unwrap();
        assert_eq!((f.len(), f[&8], e.sum(|s| s == 0).tok, e.total().tok), (2, 80, 100, 101));
        assert_eq!(e.count(), (2, 1));
        // 存档里只剩编号的，用量从缓存来
        let mut z = Day::new(d.day, JST, &[]);
        z.seed(Msg { id: 1 << 16, hour: H / 24 * 24, t: [0; 5] });
        z.restore(&p, 5, |_| false).unwrap();
        assert_eq!((z.total().tok, z.sum(|s| s == 0).tok), (100, 100));
        assert_eq!((e.sessions[0].title.as_str(), e.sessions[0].model, e.sessions[0].rank), ("名字", 1, 3));
        for (day, off, root) in [(d.day + 1, JST, 5), (d.day, 0, 5), (d.day, JST, 6)] {
            assert!(Day::new(day, off, &[]).restore(&p, root, |_| false).is_none());
        }
        let mut b = std::fs::read(&p).unwrap();
        b[40] ^= 1;
        std::fs::write(&p, b).unwrap();
        assert!(Day::new(d.day, JST, &[]).restore(&p, 5, |_| false).is_none());
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn unnamed_sessions_get_folder_and_time() {
        let s = Session { cwd: "demo".into(), born: 1_798_110_000, ..Session::default() };
        assert_eq!(s.name(JST), "demo 20:00");
    }
}

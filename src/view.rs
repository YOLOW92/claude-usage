//! 把每小时的统计数字汇总成界面要画的东西。这里不碰图形库，方便测试。

use crate::lang::{en, tr};
use crate::price;
use crate::scan::{civil, days_from_civil};
use crate::store::{Db, Tokens};
use std::ffi::{c_char, c_int, c_long};

#[repr(C)]
struct Tm {
    f: [c_int; 9],
    gmtoff: c_long,
    zone: *const c_char,
}
extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
    fn tzset();
}

pub fn utc_offset() -> i64 {
    offset_at(crate::now() as i64)
}

/// 重新看一眼系统时区：换了时区的话之后的 `offset_at` 才会跟着变
pub fn reload_zone() {
    // SAFETY: glibc 内部加锁。
    unsafe { tzset() };
}

pub fn offset_at(t: i64) -> i64 {
    let mut tm = Tm { f: [0; 9], gmtoff: 0, zone: std::ptr::null() };
    // SAFETY: 布局与 glibc 的 struct tm 一致，两个指针都有效。
    unsafe { localtime_r(&t, &mut tm) };
    tm.gmtoff as i64
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Range {
    Today,
    Days(i64),
    All,
    /// 钻进去看的一段：本地日，两端都含
    Span { from: i64, to: i64 },
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Val {
    pub tok: u64,
    pub usd: f64,
}
impl Val {
    pub fn add(&mut self, o: Val) {
        self.tok += o.tok;
        self.usd += o.usd;
    }
    pub fn get(&self, money: bool) -> f64 {
        if money { self.usd } else { self.tok as f64 }
    }
}

pub struct Series {
    /// 在 View::series 里的下标，也是 Bucket::by_slot 的下标
    pub slot: usize,
    pub name: String,
    pub t: Tokens,
    pub val: Val,
    /// 各类 token 的金额，次序同 Tokens
    pub usd: [f64; 5],
    pub exact: bool,
    /// 每百万 token 单价，次序同 Tokens
    pub price: Option<[f64; 5]>,
    /// (系列, 深浅)。系列见 price::FAMILIES，5 是别的名字，255 是折叠项；
    /// 深浅是该系列在存档出现过的型号里从新到旧的名次，0 最新；配色按四种深浅循环
    pub tint: (u8, u8),
}

pub struct Bucket {
    pub short: String,
    pub long: String,
    pub by_slot: Vec<Val>,
    pub sum: Val,
    /// 覆盖的本地日，两端都含，不超出所选范围
    pub from: i64,
    pub to: i64,
}

pub struct Day {
    pub day: i64,
    pub sum: Val,
    /// 金额最高的 slot；等于 series.len() 表示没有用量，或最高的型号不在所选范围里
    pub top: usize,
}

pub struct View {
    /// 按金额从高到低，最多 8 个：再多就是前 7 个加一个"其他 N 个"
    pub series: Vec<Series>,
    /// 从下往上堆叠的 slot：同系列相邻、新版本在下，折叠项在最上
    pub order: Vec<usize>,
    pub buckets: Vec<Bucket>,
    pub unit: &'static str,
    pub total: Val,
    pub t: Tokens,
    pub prev: Option<(Val, &'static str)>,
    /// 所选范围内仍有逐小时数据的部分
    pub heat: [[Val; 24]; 7],
    /// heat 覆盖了多少天
    pub heat_days: i64,
    /// 连续的本地日，包含所选范围，至少 371 天
    pub days: Vec<Day>,
    pub first_day: i64,
    pub today: i64,
    /// 0 小时 1 天 2 周 3 月 4 季 5 年
    pub grain: u8,
}

const WEEK: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
pub fn weekday(day: i64) -> usize {
    (day + 3).rem_euclid(7) as usize
}
pub fn week_name(i: usize) -> &'static str {
    if en() { ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][i] } else { WEEK[i] }
}
pub fn month_name(m: i64) -> String {
    let names = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    if en() { names[(m - 1) as usize % 12].into() } else { format!("{m} 月") }
}

/// 只看哪个工具的
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Tool {
    #[default]
    All,
    Claude,
    Codex,
}
impl Tool {
    fn has(self, model: &str) -> bool {
        self == Tool::All || model.starts_with(crate::codex::PREFIX) == (self == Tool::Codex)
    }
}
/// 两种工具都有记录才需要切换
pub fn both(db: &Db) -> bool {
    [Tool::Claude, Tool::Codex].iter().all(|t| db.models.iter().any(|m| t.has(m)))
}
fn monday(d: i64) -> i64 {
    d - weekday(d) as i64
}
/// 公元 0 年起的月数
fn month(d: i64) -> i64 {
    let (y, m, _) = civil(d);
    y * 12 + m - 1
}

/// Key.flags 里的"整天行"：旧数据压成每天一行，hour 是本地 0 点
const WHOLE: usize = 8;
const MAX_SERIES: usize = 8;
/// 日历图至少画 53 周
const CALENDAR: i64 = 371;

/// 桶数不超过约 100 的最细一档
fn grain(from: i64, to: i64) -> u8 {
    if to - from < 92 {
        1
    } else if (monday(to) - monday(from)) / 7 < 100 {
        2
    } else if month(to) - month(from) < 96 {
        3
    } else if month(to) / 3 - month(from) / 3 < 100 {
        4
    } else {
        5
    }
}

/// d 所在那个桶的最后一天
fn bucket_end(grain: u8, d: i64) -> i64 {
    let months = match grain {
        1 => return d,
        2 => return monday(d) + 6,
        3 => 1,
        4 => 3,
        _ => 12,
    };
    let next = (month(d) / months + 1) * months;
    days_from_civil(next / 12, next % 12 + 1, 1) - 1
}

/// 横轴上的短名和提示框里的长名。桶多时这里占大头，所以直接拼，不走 format!
fn label(grain: u8, from: i64, to: i64, this_year: i64) -> (String, String) {
    let num = |s: &mut String, n: i64| price::digits(s, n as f64, 0, false);
    let day = |s: &mut String, d: i64, year: bool| {
        let (y, m, d) = civil(d);
        if year && y != this_year {
            num(s, y);
            s.push('/');
        }
        num(s, m);
        s.push('/');
        num(s, d);
    };
    let (mut short, mut long) = (String::with_capacity(8), String::with_capacity(32));
    if grain <= 2 {
        day(&mut short, from, false);
        day(&mut long, from, true);
        if grain == 1 {
            long.push(' ');
            long.push_str(week_name(weekday(from)));
        } else {
            long.push_str(" – ");
            day(&mut long, to, true);
        }
        return (short, long);
    }
    let (y, m, _) = civil(from);
    match grain {
        3 => (format!("{y}/{m}"), if en() { format!("{} {y}", month_name(m)) } else { format!("{y} 年 {m} 月") }),
        4 => (format!("{y} Q{}", (m + 2) / 3), if en() { format!("Q{} {y}", (m + 2) / 3) } else { format!("{y} 年第 {} 季度", (m + 2) / 3) }),
        _ => (y.to_string(), if en() { y.to_string() } else { format!("{y} 年") }),
    }
}

/// 存档里出现过的型号；写法不同但显示名相同的算一个
struct Model<'a> {
    /// 存档里的原名，显示名从它来
    raw: &'a str,
    core: &'a str,
    fam: u8,
    ver: [u16; 3],
}

/// 从 from 日 0 点到 to 日结束的本地小时
fn hours_of(from: i64, to: i64) -> std::ops::Range<i64> {
    from * 24..(to + 1) * 24
}

/// 返回型号表，和 db.models 每一项对应的下标
fn models(db: &Db) -> (Vec<Model<'_>>, Vec<usize>) {
    let mut out: Vec<Model> = Vec::new();
    let of = db.models.iter().map(|m| {
        let core = price::core(m);
        out.iter().position(|o| o.core == core).unwrap_or_else(|| {
            let (fam, ver) = price::version(core);
            out.push(Model { raw: m, core, fam, ver });
            out.len() - 1
        })
    });
    let of = of.collect();
    (out, of)
}

#[cfg(test)]
pub fn build(db: &Db, range: Range, now: i64, off: i64) -> View {
    build_for(db, Tool::All, range, now, off)
}

pub fn build_for(db: &Db, tool: Tool, range: Range, now: i64, off: i64) -> View {
    let keep: Vec<bool> = db.models.iter().map(|m| tool.has(m)).collect();
    let rows = || db.rows.iter().filter(|(k, _)| keep[k.model as usize]);
    // 时区差不是整小时的地方，一小时的数据归到它开始时所在的本地小时
    let off_h = off.div_euclid(3600);
    let now_h = (now + off).div_euclid(3600);
    let today = now_h.div_euclid(24);
    // “全部”的起点要扫完才知道，先不设下限
    let (mut start, end) = match range {
        Range::Today => (today, today),
        Range::Days(n) => (today - n.max(1) + 1, today),
        Range::All => (i64::MIN / 100, today),
        Range::Span { from, to } => (from.min(to).min(today), from.max(to).min(today)),
    };

    // 第一遍：范围内每个型号 × 标志的 token 总数，由它定出有哪些 series
    let mut sums: Vec<Tokens> = vec![[0; 5]; db.models.len() * 16];
    let mut first_h = now_h;
    let hours = hours_of(start, end);
    for (k, tk) in rows() {
        let h = k.hour as i64 + off_h;
        first_h = first_h.min(h);
        if hours.contains(&h) {
            let s = &mut sums[k.model as usize * 16 + (k.flags & 15) as usize];
            s.iter_mut().zip(tk).for_each(|(a, b)| *a += b);
        }
    }
    let first_day = first_h.div_euclid(24);
    match range {
        Range::All => start = first_day,
        Range::Span { .. } => start = start.max(first_day).min(end),
        _ => {}
    }
    // 只看一天就按小时分；那天已经压成整天行时分不了，按天给一个桶
    let whole_day = sums.chunks_exact(16).any(|m| m[WHOLE..].iter().flatten().any(|&n| n > 0));
    let hourly = range == Range::Today || start == end && !whole_day && matches!(range, Range::Span { .. });

    let rates: Vec<[Option<price::Price>; 8]> = db.models.iter().map(|m| price::prices(m)).collect();
    let (models, model_of) = models(db);
    let mut found: Vec<Option<Series>> = models.iter().map(|_| None).collect();
    for (i, t) in sums.iter().enumerate() {
        if t.iter().all(|&n| n == 0) || hourly && i % 16 >= WHOLE {
            continue;
        }
        let (rate, m) = (&rates[i / 16], model_of[i / 16]);
        let s = found[m].get_or_insert_with(|| Series {
            slot: 0,
            name: price::display(models[m].raw),
            t: [0; 5],
            val: Val::default(),
            usd: [0.0; 5],
            exact: true,
            price: rate[0].map(|p| p.per_m),
            tint: (models[m].fam, models.iter().filter(|o| o.fam == models[m].fam && o.ver > models[m].ver).count().min(254) as u8),
        });
        let p = rate[i % 8];
        s.exact &= p.is_some_and(|p| p.exact);
        for j in 0..5 {
            s.t[j] += t[j];
            s.usd[j] += t[j] as f64 * p.map_or(0.0, |p| p.per_m[j]) / 1e6;
        }
    }
    let mut found: Vec<(usize, Series)> = found.into_iter().enumerate().filter_map(|(m, s)| Some((m, s?))).collect();
    for (_, s) in &mut found {
        s.val = Val { tok: s.t.iter().sum(), usd: s.usd.iter().sum() };
    }
    found.sort_by(|(_, a), (_, b)| b.val.usd.total_cmp(&a.val.usd).then(b.val.tok.cmp(&a.val.tok)).then_with(|| a.name.cmp(&b.name)));
    let shown = if found.len() > MAX_SERIES { MAX_SERIES - 1 } else { found.len() };
    let n = found.len().min(MAX_SERIES);
    // 不在所选范围里的型号记到第 n 格，只有 days 会用到
    let mut slot_of = vec![n; models.len()];
    found.iter().enumerate().for_each(|(i, (m, _))| slot_of[*m] = i.min(shown));
    let mut order: Vec<usize> = (0..shown).collect();
    order.sort_by_key(|&i| (models[found[i].0].fam, std::cmp::Reverse(models[found[i].0].ver)));
    order.extend(shown..n);
    let mut series: Vec<Series> = found.into_iter().map(|(_, s)| s).collect();
    if n > shown {
        let rest = series.split_off(shown);
        let mut o = Series { slot: 0, name: crate::trf!("其他 {} 个", "{} others", rest.len()), t: [0; 5], val: Val::default(), usd: [0.0; 5], exact: true, price: None, tint: (255, 0) };
        for s in rest {
            o.val.add(s.val);
            o.exact &= s.exact;
            for j in 0..5 {
                o.t[j] += s.t[j];
                o.usd[j] += s.usd[j];
            }
        }
        series.push(o);
    }
    series.iter_mut().enumerate().for_each(|(i, s)| s.slot = i);
    let (mut total, mut t) = (Val::default(), [0; 5]);
    for s in &series {
        total.add(s.val);
        t.iter_mut().zip(s.t).for_each(|(a, b)| *a += b);
    }

    // 日历覆盖的日子：至少 371 天，尽量到今天为止，但总要包含所选范围
    let cal = if end - start + 1 >= CALENDAR {
        (start, end)
    } else {
        let last = if start > today - CALENDAR { today } else { end };
        (last - CALENDAR + 1, last)
    };
    // 前一段等长，而且同样截到现在这个钟点：今天才过了一半，不能拿去和完整的一天比
    let len = end - start + 1;
    let prev_hours = match range {
        Range::All => 0..0,
        _ => (start - len) * 24..((end + 1) * 24).min(now_h + 1) - len * 24,
    };
    let prev_label = match range {
        Range::Today => tr("比昨天同时段", "vs same time yesterday"),
        Range::Days(7) => tr("比前 7 天", "vs previous 7 days"),
        Range::Days(30) => tr("比前 30 天", "vs previous 30 days"),
        Range::Days(90) => tr("比前 90 天", "vs previous 90 days"),
        Range::Days(365) => tr("比前 365 天", "vs previous 365 days"),
        _ => tr("比前一段", "vs previous period"),
    };

    // 第二遍：按天 × slot 累加；每行有 n + 1 格
    #[derive(Clone, Copy)]
    struct Class {
        slot: usize,
        per_tok: [f64; 5],
    }
    let classes: Vec<Class> = rates
        .iter()
        .zip(&model_of)
        .flat_map(|(r, &m)| r.map(|p| Class { slot: slot_of[m], per_tok: p.map_or([0.0; 5], |p| p.per_m.map(|v| v / 1e6)) }))
        .collect();
    let w = n + 1;
    let mut grid = vec![Val::default(); (cal.1 - cal.0 + 1) as usize * w];
    let mut by_hour = vec![Val::default(); if hourly { 24 * w } else { 0 }];
    let mut whole = vec![false; (cal.1 - cal.0 + 1) as usize];
    let mut heat = [[Val::default(); 24]; 7];
    let mut prev = Val::default();
    let first_weekday = weekday(cal.0);
    let hours = hours_of(start, end);
    let grid_hours = hours_of(cal.0, cal.1);
    let needed = if range == Range::All { grid_hours.clone() } else { grid_hours.start.min(prev_hours.start)..grid_hours.end };
    for (k, tk) in rows() {
        let h = k.hour as i64 + off_h;
        if !needed.contains(&h) {
            continue;
        }
        let c = &classes[k.model as usize * 8 + (k.flags & 7) as usize];
        // 先转 i64：有符号数转浮点只要一条指令
        let usd = c.per_tok.iter().zip(tk).map(|(p, &n)| p * n as i64 as f64).sum();
        let v = Val { tok: tk.iter().sum(), usd };
        if prev_hours.contains(&h) {
            prev.add(v);
        }
        if h < grid_hours.start {
            continue;
        }
        let i = (h - grid_hours.start) as u32;
        let (d, hr) = ((i / 24) as usize, (i % 24) as usize);
        grid[d * w + c.slot].add(v);
        if k.flags as usize & WHOLE != 0 {
            whole[d] = true;
        } else if hours.contains(&h) {
            heat[(d + first_weekday) % 7][hr].add(v);
            if hourly {
                by_hour[hr * w + c.slot].add(v);
            }
        }
    }

    let days = grid.chunks_exact(w).zip(cal.0..).map(|(row, day)| {
        let (mut sum, mut top, mut best) = (row[n], n, row[n]);
        for (i, v) in row[..n].iter().enumerate() {
            sum.add(*v);
            // 金额都是 0（没有单价的型号）时看 token
            if v.usd > best.usd || v.usd == best.usd && v.tok > best.tok {
                (top, best) = (i, *v);
            }
        }
        Day { day, sum, top }
    });
    let days: Vec<Day> = days.collect();

    let bucket = |rows: &[Val], (short, long), from, to| {
        let mut by_slot = vec![Val::default(); n];
        let mut sum = Val::default();
        for row in rows.chunks_exact(w) {
            by_slot.iter_mut().zip(row).for_each(|(a, b)| a.add(*b));
        }
        by_slot.iter().for_each(|v| sum.add(*v));
        Bucket { short, long, by_slot, sum, from, to }
    };
    let this_year = civil(today).0;
    let mut buckets = Vec::new();
    let mut unit = 0;
    if hourly {
        let day = if start == today { tr("今天", "Today").to_string() } else { label(1, start, start, this_year).1 };
        for (h, row) in by_hour.chunks_exact(w).enumerate() {
            buckets.push(bucket(row, (if en() { h.to_string() } else { format!("{h}时") }, format!("{day} {h}:00–{}:00", h + 1)), start, start));
        }
    } else {
        unit = grain(start, end);
        let mut from = start;
        while from <= end {
            let to = bucket_end(unit, from).min(end);
            let rows = (from - cal.0) as usize * w..(to - cal.0 + 1) as usize * w;
            buckets.push(bucket(&grid[rows], label(unit, from, to, this_year), from, to));
            from = to + 1;
        }
    }
    // 同一张图上不许撞色：同系列里深浅重了的，换成还没用到的
    for i in 0..series.len() {
        let (fam, step) = series[i].tint;
        let used = |s: u8| series[..i].iter().any(|o| o.tint == (fam, s));
        let step = step % 8;
        let free = if used(step) { (0..8).find(|s| !used(*s)).unwrap_or(step) } else { step };
        series[i].tint = (fam, free);
    }
    let heat_from = start.max(first_day).min(end + 1);
    let squeezed = whole[(heat_from - cal.0) as usize..=(end - cal.0) as usize].iter().filter(|w| **w).count() as i64;
    View {
        series,
        order,
        buckets,
        unit: if en() { ["Hourly", "Daily", "Weekly", "Monthly", "Quarterly", "Yearly"] } else { ["每小时", "每天", "每周", "每月", "每季", "每年"] }[unit as usize],
        total,
        t,
        prev: (prev.tok > 0 && first_day * 24 <= prev_hours.start).then_some((prev, prev_label)),
        heat,
        heat_days: end - heat_from + 1 - squeezed,
        days,
        first_day,
        today,
        grain: unit,
    }
}

pub fn date(day: i64) -> String {
    let (y, m, d) = civil(day);
    debug_assert_eq!(days_from_civil(y, m, d), day);
    format!("{y}-{m:02}-{d:02}")
}

/// 保留三位左右有效数字
pub fn tok(n: f64) -> String {
    let mut s = String::with_capacity(16);
    let mut f = |v: f64, u: &str| {
        price::digits(&mut s, v, if v >= 99.95 { 0 } else if v >= 9.995 { 1 } else { 2 }, false);
        s.push_str(u);
    };
    if n < 9999.5 {
        price::digits(&mut s, n, 0, true);
    } else if en() {
        match n {
            _ if n < 9.9995e5 => f(n / 1e3, "K"),
            _ if n < 9.9995e8 => f(n / 1e6, "M"),
            _ if n < 9.9995e11 => f(n / 1e9, "B"),
            _ => f(n / 1e12, "T"),
        }
    } else if n < 9.9995e7 {
        f(n / 1e4, " 万");
    } else if n < 9.9995e11 {
        f(n / 1e8, " 亿");
    } else {
        f(n / 1e12, " 万亿");
    }
    s
}

pub fn usd(v: f64) -> String {
    let mut s = String::with_capacity(16);
    s.push('$');
    price::digits(&mut s, v, if v >= 99.95 { 0 } else { 2 }, true);
    s
}

pub fn val(v: f64, money: bool) -> String {
    if money { usd(v) } else { tok(v) }
}

/// 坐标轴刻度：去掉多余的小数零
pub fn axis(v: f64, money: bool) -> String {
    if money {
        return if v < 1000.0 { price::unit(v) } else { usd(v) };
    }
    let (n, u) = if en() {
        if v >= 1e12 { (v / 1e12, "T") } else if v >= 1e9 { (v / 1e9, "B") } else if v >= 1e6 { (v / 1e6, "M") } else if v >= 1e4 { (v / 1e3, "K") } else { (v, "") }
    } else if v >= 1e8 { (v / 1e8, " 亿") } else if v >= 1e4 { (v / 1e4, " 万") } else { (v, "") };
    let mut s = String::with_capacity(16);
    price::digits(&mut s, n, 2, false);
    s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
    s.push_str(u);
    s
}

/// 1、2、2.5、5 × 10ⁿ 的步长，分成约四格
pub fn step(max: f64) -> f64 {
    if max <= 0.0 {
        return 1.0;
    }
    let raw = max / 4.0;
    let p = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|m| m * p).find(|s| *s >= raw * 0.999).unwrap_or(p * 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Key;

    const JST: i64 = 9 * 3600;
    fn at(y: i64, m: i64, d: i64, h: i64) -> i64 {
        (days_from_civil(y, m, d) * 24 + h) * 3600 - JST
    }
    fn db(e: &[(i64, &str, u64)]) -> Db {
        let mut db = Db::default();
        for (t, m, out) in e {
            let model = db.model_id(m);
            db.rows.entry(Key { hour: (t / 3600) as u32, model, flags: 0 }).or_default()[1] += out;
        }
        db
    }

    #[test]
    fn tokyo_day_boundary_and_prev() {
        let now = at(2026, 12, 24, 10);
        let d = db(&[
            (at(2026, 12, 24, 0), "claude-opus-5-6", 1),
            (at(2026, 12, 23, 23), "claude-opus-5-6", 10),
            (at(2026, 12, 23, 10), "claude-sonnet-5-6", 100),
            (at(2026, 12, 22, 5), "claude-opus-5-5", 1000),
        ]);
        let v = build(&d, Range::Today, now, JST);
        assert_eq!((v.total.tok, v.buckets.len(), v.buckets[0].sum.tok), (1, 24, 1));
        assert_eq!(v.prev.unwrap().0.tok, 100); // 23 点那条还没到
        let v = build(&d, Range::Days(7), now, JST);
        assert_eq!((v.total.tok, v.buckets.len(), v.buckets[5].sum.tok), (1111, 7, 110));
        assert!(v.prev.is_none()); // 历史不够长
        let v = build(&d, Range::All, now, JST);
        assert_eq!((v.buckets.len(), v.buckets[0].short.as_str()), (3, "12/22"));
        assert_eq!(v.heat[weekday(days_from_civil(2026, 12, 24))][0].tok, 1);
        assert_eq!(week_name(weekday(days_from_civil(2026, 12, 24))), "周四");
    }

    #[test]
    fn long_history_groups() {
        let now = at(2028, 12, 24, 10);
        for (y, n) in [(2028, "每周"), (2026, "每月")] {
            let d = db(&[(at(y, 1, 5, 0), "claude-opus-5-6", 1), (now, "claude-opus-5-6", 2)]);
            let v = build(&d, Range::All, now, JST);
            assert_eq!((v.unit, v.total.tok), (n, 3));
            assert_eq!((v.buckets[0].sum.tok, v.buckets.last().unwrap().sum.tok), (1, 2));
        }
    }

    #[test]
    fn colors_stay_with_model() {
        let d = db(&[(at(2026, 12, 24, 1), "claude-fable-5-2", 1), (at(2026, 12, 24, 1), "claude-opus-5-6", 1)]);
        let v = build(&d, Range::Today, at(2026, 12, 24, 2), JST);
        let s = |n: &str| v.series.iter().find(|s| s.name == n).unwrap().tint;
        assert_eq!((s("Opus 5.6"), s("Fable 5.2")), ((0, 0), (3, 0)));
    }

    /// 每天三个钟头、几个型号；型号随年份换代。squeeze：90 天以前的压成整天行。
    fn synth(years: i64, squeeze: bool) -> (Db, i64) {
        let now = at(2041, 12, 24, 10);
        let today = (now + JST) / 86_400;
        let mut db = Db::default();
        for d in today - years * 365..=today {
            let gen = (d - today + 15 * 365) / 500; // 0..=10
            for (i, fam) in ["opus", "sonnet", "haiku", "fable", "other"].iter().enumerate() {
                let model = db.model_id(&format!("claude-{fam}-{}-{}", 6 + gen / 5, gen % 5));
                for h in [0, 9, 23] {
                    if d == today && h > 9 {
                        continue;
                    }
                    let old = squeeze && d < today - 90;
                    let hour = d * 24 + if old { 0 } else { h } - 9;
                    let flags = (d % 5) as u8 | if old { 8 } else { 0 };
                    let row = db.rows.entry(Key { hour: hour as u32, model, flags }).or_default();
                    row.iter_mut().enumerate().for_each(|(j, n)| *n += (d as u64 * 7919 + i as u64 * 104_729 + h as u64 * 31) % 1000 * (j as u64 + 1));
                }
            }
        }
        (db, now)
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * (1.0 + a.abs())
    }
    /// 各处的合计都要对得上
    fn conserved(v: &View, from: i64, to: i64) {
        let sum = |it: &mut dyn Iterator<Item = Val>| it.fold(Val::default(), |mut a, b| (a.add(b), a).1);
        let n = v.series.len();
        let mut parts = vec![
            sum(&mut v.series.iter().map(|s| s.val)),
            sum(&mut v.series.iter().map(|s| Val { tok: s.t.iter().sum(), usd: s.usd.iter().sum() })),
            sum(&mut v.buckets.iter().map(|b| b.sum)),
            sum(&mut v.days.iter().filter(|d| (from..=to).contains(&d.day)).map(|d| d.sum)),
        ];
        for s in &v.series {
            parts.push(sum(&mut v.buckets.iter().map(|b| b.by_slot[s.slot])));
            let p = parts.pop().unwrap();
            assert!(p.tok == s.val.tok && near(p.usd, s.val.usd), "{}", s.name);
        }
        for p in parts {
            assert!(p.tok == v.total.tok && near(p.usd, v.total.usd), "{p:?} {:?}", v.total);
        }
        assert_eq!(v.t.iter().sum::<u64>(), v.total.tok);
        assert!(n <= 8 && v.buckets.len() <= 100 && v.buckets.iter().all(|b| b.by_slot.len() == n));
        let mut o = v.order.clone();
        o.sort_unstable();
        assert!(o.into_iter().eq(0..n) && v.series.iter().enumerate().all(|(i, s)| s.slot == i));
        assert!(v.days.windows(2).all(|w| w[0].day + 1 == w[1].day) && v.days.len() >= 371);
        assert!(v.days[0].day <= from && to <= v.days.last().unwrap().day);
        assert!(v.days.iter().all(|d| d.top <= n && (d.sum.tok == 0) <= (d.top == n)));
        if v.grain > 0 {
            assert!(v.buckets.windows(2).all(|w| w[0].to + 1 == w[1].from));
            assert_eq!((v.buckets[0].from, v.buckets.last().unwrap().to), (from, to));
        }
    }

    #[test]
    fn years_of_data_conserve_totals() {
        for (years, unit, n) in [(1, "每周", 53), (5, "每月", 61), (15, "每季", 61)] {
            for squeeze in [false, true] {
                let (db, now) = synth(years, squeeze);
                let today = (now + JST) / 86_400;
                let all = build(&db, Range::All, now, JST);
                conserved(&all, all.first_day, today);
                assert_eq!((all.unit, all.buckets.len(), all.first_day), (unit, n, today - years * 365));
                assert_eq!(all.total.tok, db.rows.values().flatten().sum::<u64>());
                assert_eq!(all.days.len() as i64, years * 365 + if years == 1 { 6 } else { 1 });
                assert_eq!(all.heat_days, if squeeze { 91 } else { years * 365 + 1 });
                // 一层层钻进去，数字和外面那根柱子一样
                for b in all.buckets.iter().step_by(7).chain(all.buckets.last()) {
                    let v = build(&db, Range::Span { from: b.from, to: b.to }, now, JST);
                    conserved(&v, b.from, b.to);
                    assert!(v.total.tok == b.sum.tok && near(v.total.usd, b.sum.usd));
                    let b = &v.buckets[0];
                    let w = build(&db, Range::Span { from: b.from, to: b.to }, now, JST);
                    conserved(&w, b.from, b.to);
                    assert_eq!(w.total.tok, b.sum.tok);
                }
                for r in [Range::Today, Range::Days(7), Range::Days(30)] {
                    let v = build(&db, r, now, JST);
                    let days = if let Range::Days(n) = r { n } else { 1 };
                    conserved(&v, today - days + 1, today);
                    assert_eq!(v.heat_days, days);
                    assert_eq!(v.heat.iter().flatten().map(|c| c.tok).sum::<u64>(), v.total.tok);
                    assert!(v.prev.is_some());
                }
            }
        }
    }

    #[test]
    fn grains_stay_near_a_hundred() {
        let to = days_from_civil(2041, 12, 24);
        for len in 1..40 * 366 {
            let (from, mut n) = (to - len + 1, 0);
            let g = grain(from, to);
            let mut d = from;
            while d <= to {
                let end = bucket_end(g, d);
                assert!(end >= d);
                (d, n) = (end + 1, n + 1);
            }
            assert!(n <= 100, "{len} 天 {n} 桶");
        }
        assert_eq!([92, 93, 690, 800, 2800, 3000, 9000, 9500].map(|l| grain(to - l + 1, to)), [1, 2, 2, 3, 3, 4, 4, 5]);
        assert_eq!(label(2, to - 2, to, 2041).1, "12/22 – 12/24");
        assert_eq!(label(2, to - 2, to, 2042).1, "2041/12/22 – 2041/12/24");
        assert_eq!((label(4, to, to, 2041).0, label(5, to, to, 2041).0), ("2041 Q4".into(), "2041".into()));
    }

    #[test]
    fn folds_past_eight() {
        let t = at(2026, 12, 24, 1);
        let names: Vec<String> = (1..=10).map(|i| format!("claude-sonnet-4-{i}")).collect();
        let rows: Vec<_> = names.iter().enumerate().map(|(i, n)| (t, n.as_str(), 1000 * (10 - i as u64))).collect();
        for (count, last) in [(8, "Sonnet 4.8"), (9, "其他 2 个"), (10, "其他 3 个")] {
            let v = build(&db(&rows[..count]), Range::Today, t, JST);
            conserved(&v, v.first_day, v.first_day);
            let s = &v.series[7];
            assert_eq!((v.series.len(), s.name.as_str(), v.order[7] == 7), (8, last, count > 8));
            if count > 8 {
                assert_eq!((s.tint.0, s.price.is_none(), s.val.tok), (255, true, if count == 9 { 5000 } else { 6000 }));
            }
        }
    }

    #[test]
    fn codex_and_claude_split() {
        let t = at(2026, 12, 24, 10);
        let d = db(&[(t, "claude-opus-5-6", 1), (t, "codex/gpt-6.3-astra", 10), (t, "codex/gpt-6.2-sol", 100)]);
        let look = |tool| {
            let v = build_for(&d, tool, Range::Today, t, JST);
            (v.total.tok, v.order.iter().map(|&i| v.series[i].name.clone()).collect::<Vec<_>>().join(","))
        };
        assert!(both(&d) && !both(&db(&[(t, "claude-opus-5-6", 1)])));
        assert_eq!(look(Tool::All), (111, "Opus 5.6,GPT-6.3 Astra,GPT-6.2 Sol".into()));
        assert_eq!((look(Tool::Claude).0, look(Tool::Codex).0), (1, 110));
    }

    #[test]
    fn order_and_tints() {
        let t = at(2026, 12, 24, 1);
        let old = at(2026, 1, 5, 1);
        let mut d = db(&[
            (t, "claude-opus-5-5", 9000),
            (t, "claude-sonnet-5-6", 8000),
            (t, "claude-opus-5-6", 5000),
            (t, "claude-opus-5", 100),
            (t, "zeta-7", 7),
            (old, "claude-opus-4-8", 1),
            (old, "claude-opus-4-1", 1_000_000),
        ]);
        // 写法不同、显示名相同的合成一个
        let alias = d.model_id("claude-opus-5-6-20261201");
        d.rows.insert(Key { hour: (t / 3600) as u32, model: alias, flags: 0 }, [0, 1, 0, 0, 0]);
        let look = |r| {
            let v = build(&d, r, t, JST);
            let name = |i: usize| v.series[i].name.clone();
            (v.series.iter().map(|s| (s.name.clone(), s.tint)).collect::<std::collections::HashMap<_, _>>(), v.order.iter().map(|&i| name(i)).collect::<Vec<_>>(), v)
        };
        let (tints, order, v) = look(Range::Today);
        assert_eq!(order, ["Opus 5.6", "Opus 5.5", "Opus 5", "Sonnet 5.6", "Zeta 7"]);
        assert_eq!(v.series.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Opus 5.5", "Opus 5.6", "Sonnet 5.6", "Opus 5", "Zeta 7"]);
        assert_eq!((v.series[1].val.tok, v.series[4].exact, v.series[4].val.usd), (5001, false, 0.0));
        // 换个范围，次序变了，颜色不变；不在范围里的型号也占名次
        let (all, _, v) = look(Range::All);
        assert_eq!(v.series[0].name, "Opus 4.1");
        assert!(tints.iter().all(|(k, c)| all[k] == *c));
        assert_eq!(["Opus 5.6", "Opus 5.5", "Opus 5", "Opus 4.8", "Opus 4.1", "Zeta 7"].map(|n| all[n]), [(0, 0), (0, 1), (0, 2), (0, 3), (0, 4), (5, 0)]);
        // 日历上那天最贵的型号不在所选范围里
        let v = build(&d, Range::Today, t, JST);
        let day = |x: i64| v.days.iter().find(|d| d.day == (x + JST) / 86_400).unwrap();
        assert_eq!((day(t).top, day(old).top, day(old).sum.tok, day(old + 86_400).top), (0, 5, 1_000_001, 5));
    }

    #[test]
    fn whole_day_rows() {
        let now = at(2026, 12, 24, 10);
        let today = (now + JST) / 86_400;
        let mut d = db(&[(now, "claude-opus-5-6", 1), (at(2026, 9, 2, 3), "claude-opus-5-6", 10)]);
        for (day, n) in [(1, 100), (2, 1000)] {
            d.rows.insert(Key { hour: (at(2026, 9, day, 0) / 3600) as u32, model: 0, flags: 8 | price::FAST }, [0, n, 0, 0, 0]);
        }
        let v = build(&d, Range::All, now, JST);
        assert_eq!((v.total.tok, v.first_day, v.unit), (1111, days_from_civil(2026, 9, 1), "每周"));
        assert_eq!(v.heat.iter().flatten().map(|c| c.tok).sum::<u64>(), 11);
        assert_eq!(v.heat_days, today - v.first_day + 1 - 2);
        assert!(near(v.total.usd, (11.0 * 20.0 + 1100.0 * 40.0) / 1e6));
        // 压过的那天分不出小时，按天给一个桶，数字不丢
        let sep = v.first_day;
        let v = build(&d, Range::Span { from: sep + 1, to: sep + 1 }, now, JST);
        assert_eq!((v.buckets.len(), v.grain, v.buckets[0].sum.tok, v.heat_days), (1, 1, 1010, 0));
        assert_eq!(v.prev.unwrap().0.tok, 100);
        // 今天万一有整天行（时钟跳过），不计入按小时的图
        d.rows.insert(Key { hour: (at(2026, 12, 24, 0) / 3600) as u32, model: 0, flags: 8 }, [0, 5, 0, 0, 0]);
        let v = build(&d, Range::Today, now, JST);
        assert_eq!((v.total.tok, v.grain, v.buckets.len(), v.buckets[10].sum.tok), (1, 0, 24, 1));
    }

    #[test]
    fn drill_down_and_same_time_comparison() {
        let now = at(2026, 12, 24, 10);
        let day = |d: i64| days_from_civil(2026, 12, d);
        let m = "claude-opus-5-6";
        let d = db(&[(at(2026, 11, 1, 0), m, 1), (at(2026, 12, 17, 10), m, 10), (at(2026, 12, 17, 11), m, 100), (at(2026, 12, 20, 23), m, 1000), (now, m, 5)]);
        // 今天才到 10 点：前一段的最后一天也只算到 10 点
        let v = build(&d, Range::Days(7), now, JST);
        assert_eq!((v.total.tok, v.prev), (1005, Some((Val { tok: 10, usd: 10.0 * 20.0 / 1e6 }, "比前 7 天"))));
        let v = build(&d, Range::Span { from: day(20), to: day(20) }, now, JST);
        assert_eq!((v.unit, v.buckets.len(), v.buckets[23].sum.tok), ("每小时", 24, 1000));
        assert_eq!((v.buckets[23].long.as_str(), v.buckets[23].from), ("12/20 周日 23:00–24:00", day(20)));
        // 过去的一段是完整的，前一段也取完整
        let v = build(&d, Range::Span { from: day(18), to: day(20) }, now, JST);
        assert_eq!((v.total.tok, v.prev.unwrap().0.tok, v.prev.unwrap().1), (1000, 110, "比前一段"));
        // 首尾颠倒、超出今天、早于历史
        let v = build(&d, Range::Span { from: day(90), to: 0 }, now, JST);
        assert_eq!((v.total.tok, v.buckets.len(), v.prev), (1116, 54, None));
        let v = build(&d, Range::Span { from: 5, to: 9 }, now, JST);
        assert_eq!((v.total.tok, v.buckets.len(), v.heat_days, v.days[370].day), (0, 24, 0, 9));
    }

    #[test]
    fn empty_future_and_clock_set_back() {
        let now = at(2026, 12, 24, 10);
        for r in [Range::Today, Range::Days(30), Range::All, Range::Span { from: 0, to: 1 << 40 }] {
            let v = build(&Db::default(), r, now, JST);
            assert_eq!((v.total.tok, v.series.len(), v.days.len(), v.prev), (0, 0, 371, None));
            let d = db(&[(at(2030, 1, 1, 0), "claude-opus-5-6", 9), (now, "claude-opus-5-6", 1)]);
            let v = build(&d, r, now, JST);
            assert_eq!(v.total.tok, 1);
            // 时钟退到所有数据之前
            let v = build(&d, r, at(2020, 1, 1, 0), JST);
            assert_eq!((v.total.tok, v.first_day), (0, days_from_civil(2020, 1, 1)));
        }
    }

    #[test]
    fn formats() {
        assert_eq!(tok(9999.0), "9,999");
        assert_eq!(tok(12_345.0), "1.23 万");
        assert_eq!(tok(28_750_000.0), "2875 万");
        assert_eq!(tok(1.5e9), "15.0 亿");
        assert_eq!((usd(0.1), usd(612.4), usd(34038.6)), ("$0.10".into(), "$612".into(), "$34,039".into()));
        assert_eq!((axis(2.5e8, false), axis(5e7, false), axis(0.0, false)), ("2.5 亿".into(), "5000 万".into(), "0".into()));
        // 2.5 的倍数不能四舍五入成整数，否则刻度变成 $3、$5、$8、$10
        assert_eq!([0.0, 0.025, 0.5, 1.0, 2.5, 7.5, 2500.0].map(|v| axis(v, true)), ["$0", "$0.025", "$0.50", "$1", "$2.50", "$7.50", "$2,500"]);
        assert_eq!([0.0, 999.0, 1000.0, 9999.4].map(tok), ["0", "999", "1,000", "9,999"]);
        assert_eq!([0.0, 0.004, 99.94, 99.95, 999.6, 1_234_567.8].map(usd), ["$0.00", "$0.00", "$99.94", "$100", "$1,000", "$1,234,568"]);
        assert_eq!((tok(9999.5), tok(9.9995e7), tok(3.2e11)), ("1.00 万".into(), "1.00 亿".into(), "3200 亿".into()));
        assert_eq!((step(3109.0), step(4.1e8)), (1000.0, 2e8));
    }
}

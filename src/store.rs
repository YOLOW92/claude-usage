//! 存档。只有统计数字、读取位置和去重编号，没有对话内容。
//!
//! `usage.db` 是每次更新都重写的小文件：逐小时的数字、读取位置、最近的消息，以及它用哪一份
//! `usage-N.base`（见 seen.rs）。写新文件、落盘、再改名，上一份留作 `usage.bak`。
//!
//! 断电安全：先让 base N+1 落盘，再换上引用它的 `usage.db`，最后才删没人引用的旧 N。
//! 任何时刻断电，`usage.db`、`usage.tmp`、`usage.bak` 里总有一份完整，而且它引用的 base 还在；
//! 读取位置和已计入的消息在同一份里，所以退回上一份只是重读一小段日志，不丢也不重复。

use crate::price;
use crate::seen::{remove_unused, unwritable, Base, Msg, Seen};
use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"CUSAGE02";
/// 旧格式：全部去重编号都在 `usage.db` 里，没有 base
const MAGIC_V1: &[u8; 8] = b"CUSAGE01";

/// `Key::flags` 的这一位表示整天合计，`hour` 是那个本地日 0 点所在的 UTC 小时
pub const DAY: u8 = 8;
/// 逐小时的数字保留这么多天，更早的合并成每天一行
const HOURLY_DAYS: i64 = 90;
/// 最近的消息攒到这么多就并进新的 base
const RECENT_MAX: usize = 8 << 10;
/// 已计用量留这么久，等更完整的行出现
const USAGE_HOURS: u32 = 48;
pub const ROW: usize = 48;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Key {
    /// 1970 年起的 UTC 小时数
    pub hour: u32,
    pub model: u16,
    pub flags: u8,
}

/// 输入、输出、5 分钟缓存写、1 小时缓存写、缓存读
pub type Tokens = [u64; 5];
pub type Rows = HashMap<Key, Tokens>;

/// 键本来就是哈希值，直接用
#[derive(Default)]
pub struct Hashed(u64);
impl Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("只用于 u64 键")
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}
/// 文件路径哈希 → 已读到的位置
pub type Files = HashMap<u64, u64, BuildHasherDefault<Hashed>>;

#[derive(Default, Debug)]
pub struct Db {
    pub models: Vec<String>,
    pub rows: Rows,
    pub files: Files,
    pub seen: Seen,
    /// 早于这一小时的消息都已计入，不再看；更早日期的去重编号已清掉
    pub cutoff: u32,
    pub updated: u64,
    /// 这份是从哪个文件读来的；保存时只有它能转成 .bak
    source: Option<PathBuf>,
    /// 读来的是旧格式
    v1: bool,
}

impl PartialEq for Db {
    fn eq(&self, o: &Db) -> bool {
        (&self.models, &self.rows, &self.files, &self.seen, self.cutoff, self.updated)
            == (&o.models, &o.rows, &o.files, &o.seen, o.cutoff, o.updated)
    }
}

pub fn fnv(parts: &[&[u8]]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in parts {
        for &c in *p {
            h = (h ^ c as u64).wrapping_mul(0x100_0000_01b3);
        }
        h = (h ^ 0xff).wrapping_mul(0x100_0000_01b3);
    }
    // 让高位也充分混合
    h ^= h >> 32;
    h = h.wrapping_mul(0xd6e8_feb8_6659_fd93);
    h ^ (h >> 32)
}

pub fn checksum(b: &[u8]) -> u64 {
    let step = |h: u64, w: u64| (h ^ w).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    let h = u64s(b).fold(b.len() as u64, step);
    match b.chunks_exact(8).remainder() {
        [] => h,
        r => {
            let mut w = [0u8; 8];
            w[..r.len()].copy_from_slice(r);
            step(h, u64::from_le_bytes(w))
        }
    }
}

fn u64s(b: &[u8]) -> impl Iterator<Item = u64> + '_ {
    b.chunks_exact(8).map(word)
}

pub fn word(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}

pub fn put_row(o: &mut Vec<u8>, k: &Key, t: &Tokens) {
    o.extend_from_slice(&((k.hour as u64) << 32 | (k.model as u64) << 8 | k.flags as u64).to_le_bytes());
    t.iter().for_each(|v| o.extend_from_slice(&v.to_le_bytes()));
}

pub fn get_row(b: &[u8]) -> (Key, Tokens) {
    let k = word(b);
    let mut t = [0; 5];
    t.iter_mut().zip(u64s(&b[8..ROW])).for_each(|(a, v)| *a = v);
    (Key { hour: (k >> 32) as u32, model: (k >> 8) as u16, flags: k as u8 }, t)
}

/// 按小端 u64 依次读，不够就是 None
pub struct Rd<'a>(pub &'a [u8]);
impl<'a> Rd<'a> {
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(word)
    }
    /// 先是个数，再是每个 `size` 字节的内容
    fn list(&mut self, size: usize) -> Option<std::slice::ChunksExact<'a, u8>> {
        let n = self.u64()? as usize;
        Some(self.take(n.checked_mul(size)?)?.chunks_exact(size))
    }
}

/// 末尾 8 字节是校验和，对得上才返回正文
pub fn checked(b: &[u8]) -> Option<&[u8]> {
    let (body, sum) = b.split_at(b.len().checked_sub(8)?);
    (checksum(body) == word(sum)).then_some(body)
}

/// 把 `last` 小时往前 HOURLY_DAYS 个本地日以前的逐小时行并进当天的整天行；已经合并的不动。
/// `off` 是时区偏移秒数。
fn fold_days(rows: &mut Rows, last: u32, off: i64) -> bool {
    let day = |t: i64| (t + off).div_euclid(86_400);
    let first = day(last as i64 * 3600) - HOURLY_DAYS;
    let old = |k: &Key| k.flags & DAY == 0 && day(k.hour as i64 * 3600) < first;
    let hours: Vec<Key> = rows.keys().filter(|k| old(k)).copied().collect();
    for k in &hours {
        let t = rows.remove(k).unwrap();
        let start = (day(k.hour as i64 * 3600) * 86_400 - off).div_euclid(3600);
        let row = rows.entry(Key { hour: start.max(0) as u32, model: k.model, flags: k.flags | DAY }).or_default();
        row.iter_mut().zip(t).for_each(|(a, b)| *a += b);
    }
    !hours.is_empty()
}

/// 旧格式给所有型号都打了 LONG；不分档计价的型号去掉它，合并同键的行
fn drop_useless_long(d: &mut Db) {
    let tiered: Vec<bool> = d.models.iter().map(|m| price::tier(&price::display(m)).is_some()).collect();
    for (mut k, t) in std::mem::take(&mut d.rows) {
        if !tiered.get(k.model as usize).is_some_and(|&t| t) {
            k.flags &= !price::LONG;
        }
        d.rows.entry(k).or_default().iter_mut().zip(t).for_each(|(a, b)| *a += b);
    }
}

impl Db {
    fn encode(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(256 + self.rows.len() * ROW + self.files.len() * 16 + self.seen.recent.len() * 32);
        o.extend_from_slice(MAGIC);
        let w = |o: &mut Vec<u8>, v: u64| o.extend_from_slice(&v.to_le_bytes());
        w(&mut o, self.updated);
        w(&mut o, self.cutoff as u64);
        // 每天合计在 base 里
        let hourly = || self.rows.iter().filter(|r| r.0.flags & DAY == 0);
        w(&mut o, hourly().count() as u64);
        hourly().for_each(|(k, t)| put_row(&mut o, k, t));
        w(&mut o, self.files.len() as u64);
        for (&k, &v) in &self.files {
            w(&mut o, k);
            w(&mut o, v);
        }
        w(&mut o, self.seen.recent.len() as u64);
        self.seen.recent.iter().for_each(|m| o.extend_from_slice(&m.bytes()));
        w(&mut o, self.models.len() as u64);
        for m in &self.models {
            w(&mut o, m.len() as u64);
            o.extend_from_slice(m.as_bytes());
        }
        if let Some(b) = &self.seen.base {
            b.reference().iter().for_each(|&v| w(&mut o, v));
        }
        let c = checksum(&o);
        w(&mut o, c);
        o
    }

    fn decode(b: &[u8], dir: &Path) -> Option<Db> {
        let mut r = Rd(checked(b)?);
        let magic = r.take(8)?;
        let v1 = magic == MAGIC_V1;
        if magic != MAGIC && !v1 {
            return None;
        }
        let mut d = Db { updated: r.u64()?, cutoff: r.u64()? as u32, v1, ..Db::default() };
        if v1 {
            d.cutoff *= 24; // 旧格式按天记
        }
        d.rows.extend(r.list(ROW)?.map(get_row));
        d.files.extend(r.list(16)?.map(|c| (word(c), word(&c[8..]))));
        d.seen.recent = if v1 {
            r.list(8)?.map(|c| Msg::from_dated(word(c))).collect()
        } else {
            r.list(32)?.map(Msg::from_bytes).collect()
        };
        for _ in 0..r.u64()? {
            let n = r.u64()? as usize;
            d.models.push(String::from_utf8(r.take(n)?.to_vec()).ok()?);
        }
        if !v1 && !r.0.is_empty() {
            let at = [r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?];
            d.seen.base = Some(Base::open(dir, at, &mut d.rows)?);
        }
        if v1 {
            drop_useless_long(&mut d);
        }
        r.0.is_empty().then_some(d)
    }

    /// 主文件坏了或不在，依次用写好没来得及改名的 .tmp、上一份 .bak；都坏就报错，绝不拿空的去覆盖历史。
    pub fn load(path: &Path) -> Result<Db, String> {
        let mut broken = false;
        for p in [path.to_path_buf(), tmp(path), bak(path)] {
            match fs::read(&p) {
                Ok(b) => match Db::decode(&b, dir(path)) {
                    Some(d) => return Ok(Db { source: Some(p), ..d }),
                    None => broken = true,
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(crate::trf!("读不了存档 {}：{}", "Cannot read the history file {}: {}", p.display(), e)),
            }
        }
        if broken { Err(crate::trf!("存档损坏：{}", "History file is damaged: {}", path.display())) } else { Ok(Db::default()) }
    }

    /// 已计入的消息里最晚的小时；时间戳在 `now` 一天以后的不算。
    /// 清理和合并都以它为准，不看系统时钟：时钟跳到未来时什么也不会被清掉。
    pub fn last_hour(&self, now: u64) -> Option<u32> {
        let max = now / 3600 + 24;
        self.rows.keys().map(|k| k.hour).filter(|&h| h as u64 <= max).max()
    }

    /// 写回；有该合并的旧行、或最近的消息攒多了，就先换一份新的 base。`off` 是时区偏移秒数。
    /// 从旧格式升级时，旧文件先另存一份 `usage-v1.bak`，以后不删。
    pub fn save(&mut self, path: &Path, now: u64, off: i64) -> Result<(), String> {
        if let Some(old) = self.source.as_ref().filter(|_| self.v1) {
            keep_v1(old, dir(path)).map_err(unwritable)?;
        }
        let last = self.last_hour(now).unwrap_or(0);
        let folded = fold_days(&mut self.rows, last, off);
        let old = self.seen.base.as_ref().map_or(0, |b| b.gen);
        // 整天行只存在 base 里：载入时就带着整天行、却还没有 base 的，也必须写一份，否则下次就没了
        let homeless = self.seen.base.is_none() && self.rows.keys().any(|k| k.flags & DAY != 0);
        let rebase = folded || homeless || self.seen.recent.len() > RECENT_MAX;
        if rebase {
            self.seen.rebase(dir(path), self.cutoff / 24, last.saturating_sub(USAGE_HOURS), &self.rows)?;
        }
        self.replace(path).map_err(unwritable)?;
        (self.source, self.v1) = (Some(path.to_path_buf()), false);
        if rebase {
            remove_unused(dir(path), [old, old + 1]);
        }
        Ok(())
    }

    fn replace(&self, path: &Path) -> io::Result<()> {
        let tmp = tmp(path);
        let source = self.source.as_deref();
        if source == Some(&tmp) {
            fs::rename(&tmp, bak(path))?;
        }
        let mut f = File::create(&tmp)?;
        f.write_all(&self.encode())?;
        f.sync_all()?;
        if source == Some(path) {
            fs::rename(path, bak(path))?;
        }
        fs::rename(&tmp, path)
    }

    pub fn model_id(&mut self, name: &str) -> u16 {
        if let Some(i) = self.models.iter().position(|m| m == name) {
            return i as u16;
        }
        self.models.push(name.to_string());
        (self.models.len() - 1) as u16
    }
}

/// 已经有不一样的 `usage-v1.bak` 就换个名字，不覆盖
fn keep_v1(old: &Path, dir: &Path) -> io::Result<()> {
    let b = fs::read(old)?;
    for i in 1.. {
        let to = dir.join(if i == 1 { "usage-v1.bak".into() } else { format!("usage-v1-{i}.bak") });
        match fs::read(&to) {
            Ok(have) if have == b => break,
            Ok(_) => continue,
            Err(_) => {}
        }
        let part = dir.join("usage-v1.tmp");
        let mut f = File::create(&part)?;
        f.write_all(&b)?;
        f.sync_all()?;
        fs::rename(&part, &to)?;
        return File::open(dir)?.sync_all();
    }
    Ok(())
}

fn bak(p: &Path) -> PathBuf {
    p.with_extension("bak")
}

fn tmp(p: &Path) -> PathBuf {
    p.with_extension("tmp")
}

fn dir(p: &Path) -> &Path {
    p.parent().unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_days_without_base_survive() {
        let d = std::env::temp_dir().join(format!("cu-{}-homeless", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let (p, now) = (d.join("usage.db"), 1_798_110_000u64);
        let mut db = Db::default();
        let model = db.model_id("claude-opus-5-6");
        let hour = (now / 3600) as u32;
        db.rows.insert(Key { hour: hour - 24 * 400, model, flags: DAY }, [1, 2, 3, 4, 5]);
        db.rows.insert(Key { hour, model, flags: 0 }, [5, 4, 3, 2, 1]);
        let rows = db.rows.clone();
        for _ in 0..3 {
            db.save(&p, now, 9 * 3600).unwrap();
            db = Db::load(&p).unwrap();
            assert_eq!(db.rows, rows);
        }
        fs::remove_dir_all(d).unwrap();
    }

    const NOW: u64 = 1_798_110_000;
    const HOUR: u32 = (NOW / 3600) as u32;
    const TOKYO: i64 = 9 * 3600;

    fn temp(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cu-{}-store-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn msg(i: u64, hour: u32) -> Msg {
        Msg { id: fnv(&[&i.to_le_bytes()]) & !0xffff, hour, t: [1, 2, 3, 4, i as u32] }
    }
    /// n 条消息，都计进各自的小时
    fn db(n: u64, back: impl Fn(u64) -> u32) -> Db {
        let mut d = Db::default();
        d.model_id("claude-opus-5-6");
        add(&mut d, 0..n, back);
        d
    }
    fn add(d: &mut Db, ids: std::ops::Range<u64>, back: impl Fn(u64) -> u32) {
        for i in ids {
            let m = msg(i, HOUR - back(i));
            let r = d.rows.entry(Key { hour: m.hour, model: 0, flags: 0 }).or_default();
            r.iter_mut().zip(m.tokens()).for_each(|(a, b)| *a += b);
            d.seen.recent.push(m);
        }
        d.seen.recent.sort_unstable_by_key(Msg::key);
    }
    fn sum(d: &Db) -> Tokens {
        d.rows.values().fold([0; 5], |a, t| std::array::from_fn(|i| a[i] + t[i]))
    }
    fn bases(d: &Path) -> Vec<String> {
        let names = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut v: Vec<_> = names.filter(|n| n.contains(".base")).collect();
        v.sort();
        v
    }
    /// 每条都查得到，没见过的查不到
    fn known(d: &mut Db, ids: std::ops::Range<u64>) {
        for i in ids.clone() {
            assert!(!matches!(d.seen.find(msg(i, 0).key()).unwrap(), Known::No), "{i}");
        }
        for i in ids.end..ids.end + 1000 {
            assert!(matches!(d.seen.find(msg(i, 0).key()).unwrap(), Known::No));
        }
    }
    use crate::seen::Known;

    /// 旧格式的写法，照抄旧版
    fn encode_v1(d: &Db) -> Vec<u8> {
        let mut o = MAGIC_V1.to_vec();
        let w = |o: &mut Vec<u8>, v: u64| o.extend_from_slice(&v.to_le_bytes());
        w(&mut o, d.updated);
        w(&mut o, d.cutoff as u64 / 24);
        w(&mut o, d.rows.len() as u64);
        d.rows.iter().for_each(|(k, t)| put_row(&mut o, k, t));
        w(&mut o, d.files.len() as u64);
        for (&k, &v) in &d.files {
            w(&mut o, k);
            w(&mut o, v);
        }
        w(&mut o, d.seen.recent.len() as u64);
        d.seen.recent.iter().for_each(|m| w(&mut o, m.id & !0xffff | m.hour as u64 / 24));
        w(&mut o, d.models.len() as u64);
        for m in &d.models {
            w(&mut o, m.len() as u64);
            o.extend_from_slice(m.as_bytes());
        }
        let c = checksum(&o);
        w(&mut o, c);
        o
    }

    #[test]
    fn old_format_is_upgraded() {
        let d = temp("v1");
        let p = d.join("usage.db");
        let mut old = db(20_000, |i| (i % (24 * 100)) as u32);
        old.model_id("claude-haiku-5-5");
        // 旧版给所有型号都打 LONG
        for (model, n) in [(0, 7), (1, 9)] {
            old.rows.insert(Key { hour: HOUR, model, flags: price::LONG }, [n; 5]);
        }
        old.files.insert(77, 1234);
        old.cutoff = (HOUR / 24 - 120) * 24;
        let v1 = encode_v1(&old);
        fs::write(&p, &v1).unwrap();
        let mut new = Db::load(&p).unwrap();
        assert_eq!((&new.files, new.cutoff, sum(&new)), (&old.files, old.cutoff, sum(&old)));
        assert_eq!(new.rows.len() + 1, old.rows.len());
        assert!(new.rows.contains_key(&Key { hour: HOUR, model: 1, flags: price::LONG }));
        known(&mut new, 0..20_000);
        // 一条消息也没有新增用量，只知道计过
        assert!(matches!(new.seen.find(msg(3, 0).key()), Ok(Known::Counted(_))));
        new.save(&p, NOW, TOKYO).unwrap();
        assert_eq!(&fs::read(&p).unwrap()[..8], MAGIC);
        assert_eq!(&fs::read(bak(&p)).unwrap()[..8], MAGIC_V1);
        // 旧文件另存一份；以后再存、再升级都不动它
        new.save(&p, NOW, TOKYO).unwrap();
        new.save(&p, NOW, TOKYO).unwrap();
        assert_eq!(fs::read(d.join("usage-v1.bak")).unwrap(), v1);
        assert!(new.rows.keys().any(|k| k.flags & DAY != 0));
        let mut again = Db::load(&p).unwrap();
        assert_eq!((sum(&again), again.seen.len(), &again.rows), (sum(&old), 20_000, &new.rows));
        known(&mut again, 0..20_000);
        let other = encode_v1(&db(3, |_| 1));
        fs::write(&p, &other).unwrap();
        Db::load(&p).unwrap().save(&p, NOW, TOKYO).unwrap();
        assert_eq!((fs::read(d.join("usage-v1.bak")).unwrap(), fs::read(d.join("usage-v1-2.bak")).unwrap()), (v1, other));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn base_is_replaced_and_repaired_from_its_copy() {
        let d = temp("base");
        let p = d.join("usage.db");
        let n = RECENT_MAX as u64 + 5;
        let mut a = db(n, |i| (i % 60) as u32);
        a.save(&p, NOW, 0).unwrap();
        assert_eq!(bases(&d), ["usage-1.base", "usage-1.base.bak"]);
        assert!(a.seen.recent.is_empty());
        // 少量新增只重写小文件
        add(&mut a, n..n + 10, |_| 1);
        a.save(&p, NOW, 0).unwrap();
        assert_eq!((bases(&d).len(), a.seen.recent.len()), (2, 10));
        let mut b = Db::load(&p).unwrap();
        assert_eq!(a, b);
        known(&mut b, 0..n + 10);
        // 48 小时内的留着用量，更早的只留编号
        assert!(matches!(b.seen.find(msg(1, 0).key()), Ok(Known::With(m)) if m == msg(1, HOUR - 1)));
        assert!(matches!(b.seen.find(msg(59, 0).key()), Ok(Known::Counted(_))));
        // 换两次之后，最早那份没人引用了
        for k in 1..3 {
            add(&mut a, n * k + 10..n * (k + 1) + 10, |_| 2);
            a.save(&p, NOW, 0).unwrap();
        }
        assert_eq!(bases(&d), ["usage-2.base", "usage-2.base.bak", "usage-3.base", "usage-3.base.bak"]);
        // base 坏了一处用副本；副本同一处也坏就报错
        let base = d.join("usage-3.base");
        let good = fs::read(&base).unwrap();
        let mut bad = good.clone();
        bad[5000] ^= 1;
        let end = bad.len() - 5;
        bad[end] ^= 1;
        fs::write(&base, &bad).unwrap();
        let mut b = Db::load(&p).unwrap();
        assert_eq!(a, b);
        known(&mut b, 0..n * 3 + 10);
        bad[end] ^= 1;
        fs::write(d.join("usage-3.base.bak"), &bad).unwrap();
        fs::write(&base, &bad).unwrap();
        let mut b = Db::load(&p).unwrap();
        assert!((0..n).any(|i| b.seen.find(msg(i, 0).key()).is_err()));
        add(&mut b, 9_000_000..9_000_000 + n, |_| 2);
        assert!(b.save(&p, NOW, 0).is_err());
        assert_eq!(Db::load(&p).unwrap(), a);
        fs::remove_dir_all(d).unwrap();
    }

    /// 保存过程中任何一步断电，读回来都是保存前或保存后的完整状态，而且还能接着存
    #[test]
    fn power_loss_at_any_step() {
        let n = RECENT_MAX as u64 + 5;
        for rebase in [false, true] {
            let d = temp(&format!("power{rebase}"));
            let p = d.join("usage.db");
            let mut a = db(n, |_| 3);
            a.save(&p, NOW, 0).unwrap();
            add(&mut a, n..n + 10, |_| 2);
            a.save(&p, NOW, 0).unwrap();
            let before: Vec<_> = snapshot(&d);
            let old = Db::load(&p).unwrap();
            add(&mut a, n + 10..if rebase { 2 * n + 20 } else { n + 20 }, |_| 1);
            a.save(&p, NOW, 0).unwrap();
            let after = snapshot(&d);
            let new = Db::load(&p).unwrap();
            let get = |s: &[(String, Vec<u8>)], n: &str| s.iter().find(|f| f.0 == n).unwrap().1.clone();
            let (olddb, newdb) = (get(&before, "usage.db"), get(&after, "usage.db"));
            let mut steps: Vec<(Vec<(&str, Vec<u8>)>, &[&str], &Db)> = Vec::new();
            if rebase {
                let b = get(&after, "usage-2.base");
                steps.push((vec![("usage-2.base", b[..b.len() / 2].to_vec())], &[], &old));
                steps.push((vec![("usage-2.base", b.clone()), ("usage-2.base.bak", vec![0; 9])], &[], &old));
            }
            let extra: Vec<(&str, Vec<u8>)> =
                if rebase { ["usage-2.base", "usage-2.base.bak"].map(|f| (f, get(&after, f))).to_vec() } else { vec![] };
            let with = |mut v: Vec<(&'static str, Vec<u8>)>| {
                v.extend(extra.iter().map(|(n, b)| (if n.ends_with("bak") { "usage-2.base.bak" } else { "usage-2.base" }, b.clone())));
                v
            };
            steps.push((with(vec![("usage.tmp", newdb[..100].to_vec())]), &[], &old));
            steps.push((with(vec![("usage.tmp", newdb.clone())]), &[], &old));
            // 两次改名之间
            steps.push((with(vec![("usage.tmp", newdb.clone()), ("usage.bak", olddb.clone())]), &["usage.db"], &new));
            // 改名落盘了、新文件的内容却坏了
            steps.push((with(vec![("usage.db", vec![0; 50]), ("usage.bak", olddb.clone())]), &[], &old));
            for (i, (write, remove, want)) in steps.into_iter().enumerate() {
                fs::remove_dir_all(&d).unwrap();
                fs::create_dir_all(&d).unwrap();
                before.iter().for_each(|(n, b)| fs::write(d.join(n), b).unwrap());
                write.iter().for_each(|(n, b)| fs::write(d.join(n), b).unwrap());
                remove.iter().for_each(|n| fs::remove_file(d.join(n)).unwrap());
                let mut got = Db::load(&p).unwrap();
                assert_eq!(&got, want, "换 base {rebase}，第 {i} 步");
                let have = got.seen.len() as u64;
                add(&mut got, have..have + n, |_| 1);
                got.save(&p, NOW, 0).unwrap();
                // 新的和 .bak 都能读
                assert_eq!(Db::load(&p).unwrap(), got);
                fs::remove_file(&p).unwrap();
                assert_eq!(&Db::load(&p).unwrap(), want);
            }
            fs::remove_dir_all(d).unwrap();
        }
    }
    fn snapshot(d: &Path) -> Vec<(String, Vec<u8>)> {
        fs::read_dir(d).unwrap().map(|e| e.unwrap().path()).map(|p| (p.file_name().unwrap().to_str().unwrap().into(), fs::read(&p).unwrap())).collect()
    }

    #[test]
    fn folding_keeps_totals_and_local_days() {
        for off in [TOKYO, 0, -8 * 3600, 5 * 3600 + 1800] {
            let day = |k: &Key, noon: i64| (k.hour as i64 * 3600 + noon + off).div_euclid(86_400);
            let by_day = |rows: &Rows| {
                let mut m = std::collections::BTreeMap::<(i64, u16, u8), Tokens>::new();
                for (k, t) in rows {
                    let e = m.entry((day(k, if k.flags & DAY != 0 { 43_200 } else { 0 }), k.model, k.flags & 7)).or_default();
                    e.iter_mut().zip(t).for_each(|(a, b)| *a += b);
                }
                m
            };
            let mut rows = Rows::default();
            for h in 0..200 * 24 {
                for (model, flags) in [(0, 0), (0, 2), (1, 5)] {
                    rows.insert(Key { hour: HOUR - h, model, flags }, [h as u64, 1, 2, 3, model as u64]);
                }
            }
            let want = by_day(&rows);
            assert!(fold_days(&mut rows, HOUR, off));
            assert_eq!(by_day(&rows), want);
            let today = day(&Key { hour: HOUR, model: 0, flags: 0 }, 0);
            assert!(rows.keys().all(|k| (k.flags & DAY != 0) == (day(k, 43_200) < today - 90 || k.flags & DAY != 0)));
            assert!(rows.keys().filter(|k| k.flags & DAY == 0).all(|k| day(k, 0) >= today - 90));
            // 再来一次不变；晚到的旧消息下次并进去
            let once = rows.clone();
            assert!(!fold_days(&mut rows, HOUR, off));
            assert_eq!(rows, once);
            let late = Key { hour: HOUR - 100 * 24, model: 0, flags: 2 };
            rows.insert(late, [1000; 5]);
            let want = by_day(&rows);
            assert!(fold_days(&mut rows, HOUR, off));
            assert_eq!((by_day(&rows), rows.len()), (want, once.len()));
        }
    }

    #[test]
    fn wrong_clock_folds_nothing() {
        let d = temp("foldclock");
        let mut a = db(500, |i| i as u32);
        let rows = a.rows.clone();
        a.save(&d.join("usage.db"), NOW + 400 * 86_400, TOKYO).unwrap();
        assert_eq!(a.rows, rows);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn only_a_verified_file_becomes_bak() {
        let d = temp("bak");
        let p = d.join("usage.db");
        let mut a = db(3, |_| 1);
        a.save(&p, NOW, 0).unwrap();
        a.save(&p, NOW, 0).unwrap();
        fs::write(&p, b"broken").unwrap();
        let mut b = Db::load(&p).unwrap();
        b.save(&p, NOW, 0).unwrap();
        fs::remove_file(&p).unwrap(); // 等同两次改名之间断电
        assert_eq!(Db::load(&p).unwrap(), a);
        fs::remove_dir_all(d).unwrap();
    }
}

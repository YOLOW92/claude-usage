//! 已计入的消息：去重编号，和最近两天每条消息已计的用量（之后见到更完整的好补差额）。
//!
//! 最近的一小批在 `usage.db` 里随每次更新重写。大而少变的部分在 `usage-N.base`：排好序的去重编号、
//! 最近消息的用量、90 天以前每天的合计。它写好后不再改，攒够新的就换一份 N+1；
//! `usage-N.base.bak` 是一模一样的副本。每 4 KB 一块单独校验，查哪块才读哪块。

use crate::store::{checksum, get_row, put_row, word, Rows, Tokens, DAY, ROW};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const BLOCK: usize = 4096;
const MSG: usize = 32;

/// 一条消息已计入的用量
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Msg {
    /// 高 48 位是消息的哈希，低 16 位是型号 << 3 | 标志
    pub id: u64,
    pub hour: u32,
    /// 全是 0：旧存档只留了编号，不知道当时计了多少
    pub t: [u32; 5],
}

impl Msg {
    pub fn key(&self) -> u64 {
        self.id >> 16
    }

    pub fn total(&self) -> u64 {
        self.t.iter().map(|&v| v as u64).sum()
    }

    pub fn tokens(&self) -> Tokens {
        self.t.map(u64::from)
    }

    /// 同一条消息又见到一次：取更完整的用量、更早的时间，与先后次序无关
    pub fn fuller(self, new: Msg) -> Msg {
        let best = if new.total() > self.total() { new } else { self };
        Msg { hour: self.hour.min(new.hour), ..best }
    }

    /// 去重编号：高 48 位哈希，低 16 位日期
    fn dated(&self) -> u64 {
        self.id & !0xffff | (self.hour / 24) as u64 & 0xffff
    }

    /// 旧存档里的编号
    pub fn from_dated(v: u64) -> Msg {
        Msg { id: v & !0xffff, hour: (v & 0xffff) as u32 * 24, t: [0; 5] }
    }

    pub fn bytes(&self) -> [u8; MSG] {
        let mut b = [0; MSG];
        b[..8].copy_from_slice(&self.id.to_le_bytes());
        for (d, v) in b[8..].chunks_exact_mut(4).zip([self.hour].iter().chain(&self.t)) {
            d.copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn from_bytes(b: &[u8]) -> Msg {
        let v = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        Msg { id: word(b), hour: v(8), t: [v(12), v(16), v(20), v(24), v(28)] }
    }
}

#[derive(Default, PartialEq, Debug)]
pub struct Seen {
    /// 不在 base 里、或比 base 里更新的，按编号升序
    pub recent: Vec<Msg>,
    pub base: Option<Base>,
}

pub enum Known {
    No,
    /// 计过，但用量已经不留了；是哪个 UTC 日的（1970 年起，低 16 位）
    Counted(u32),
    With(Msg),
}

impl Seen {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.recent.len() + self.base.as_ref().map_or(0, |b| b.ids.n)
    }

    /// `since` 小时起的每条消息和已计的用量
    pub fn since(&self, since: u32) -> Result<Vec<Msg>, String> {
        let mut v = self.base.as_ref().map_or(Ok(Vec::new()), Base::all_msgs)?;
        v.retain(|m| self.recent.binary_search_by_key(&m.key(), Msg::key).is_err());
        v.extend(&self.recent);
        v.retain(|m| m.hour >= since);
        Ok(v)
    }

    pub fn find(&mut self, key: u64) -> Result<Known, String> {
        if let Ok(i) = self.recent.binary_search_by_key(&key, Msg::key) {
            let m = self.recent[i];
            return Ok(if m.total() == 0 { Known::Counted(m.hour / 24 & 0xffff) } else { Known::With(m) });
        }
        let Some(b) = &mut self.base else { return Ok(Known::No) };
        let Some(id) = b.ids.find(&b.path, key)?.map(word) else { return Ok(Known::No) };
        Ok(b.msgs.find(&b.path, key)?.map_or(Known::Counted((id & 0xffff) as u32), |r| Known::With(Msg::from_bytes(r))))
    }

    /// 把 `recent` 并进新的一份 base 并落盘：清掉早于 `cutoff` 日的编号，只留 `since` 小时起的用量。
    pub fn rebase(&mut self, dir: &Path, cutoff: u32, since: u32, rows: &Rows) -> Result<(), String> {
        let Seen { recent, base } = std::mem::take(self);
        let mut msgs = match &base {
            Some(b) => b.all_msgs()?,
            None => Vec::new(),
        };
        msgs.retain(|m| m.hour >= since && recent.binary_search_by_key(&m.key(), Msg::key).is_err());
        msgs.extend(recent.iter().filter(|m| m.hour >= since && m.total() > 0));
        msgs.sort_unstable_by_key(Msg::key);
        let old = base.iter().flat_map(Base::all_ids).filter(|v| !matches!(v, Ok(v) if ((v & 0xffff) as u32) < cutoff));
        let ids = merge(old, recent.iter().map(Msg::dated));
        let gen = base.as_ref().map_or(0, |b| b.gen) + 1;
        self.base = Some(Base::create(dir, gen, ids, &msgs, rows)?);
        Ok(())
    }
}

/// 两个升序序列合成一个，同一条消息以右边为准；左边可能读失败
fn merge(a: impl Iterator<Item = Result<u64, String>>, b: impl Iterator<Item = u64>) -> impl Iterator<Item = Result<u64, String>> {
    let (mut a, mut b) = (a.peekable(), b.peekable());
    std::iter::from_fn(move || {
        let Some(y) = b.peek() else { return a.next() };
        match a.peek() {
            Some(Ok(x)) if x >> 16 == y >> 16 => a.next().and(b.next()).map(Ok),
            Some(Ok(x)) if x > y => b.next().map(Ok),
            None => b.next().map(Ok),
            _ => a.next(),
        }
    })
}

/// base 里的一张表：定长记录按编号升序排，每条的前 8 字节高 48 位是编号
#[derive(Debug)]
struct Table {
    at: usize,
    n: usize,
    /// 每条记录的字节数
    size: usize,
    /// 每块的第一个编号和整块的校验和
    index: Vec<(u64, u64)>,
    /// 已读过的块
    blocks: HashMap<usize, Vec<u8>>,
}

impl Table {
    fn new(at: usize, n: usize, size: usize) -> Table {
        Table { at, n, size, index: Vec::new(), blocks: HashMap::new() }
    }

    fn load(&self, path: &Path, i: usize) -> Result<Vec<u8>, String> {
        let len = BLOCK.min(self.n * self.size - i * BLOCK);
        read(path, self.at + i * BLOCK, len, self.index[i].1).ok_or_else(|| crate::trf!("存档损坏：{}", "History file is damaged: {}", path.display()))
    }

    fn find(&mut self, path: &Path, key: u64) -> Result<Option<&[u8]>, String> {
        let Some(i) = self.index.partition_point(|x| x.0 >> 16 <= key).checked_sub(1) else { return Ok(None) };
        if !self.blocks.contains_key(&i) {
            self.blocks.insert(i, self.load(path, i)?);
        }
        let b = &self.blocks[&i];
        let (mut lo, mut hi) = (0, b.len() / self.size);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let r = &b[mid * self.size..][..self.size];
            match (word(r) >> 16).cmp(&key) {
                std::cmp::Ordering::Equal => return Ok(Some(r)),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    fn write<const N: usize>(&mut self, f: &mut impl Write, records: impl Iterator<Item = Result<[u8; N], String>>) -> Result<(), String> {
        let mut block = Vec::with_capacity(BLOCK);
        let mut records = records.peekable();
        while let Some(r) = records.next() {
            block.extend_from_slice(&r?);
            self.n += 1;
            if block.len() == BLOCK || records.peek().is_none() {
                self.index.push((word(&block), checksum(&block)));
                f.write_all(&block).map_err(unwritable)?;
                block.clear();
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Base {
    path: PathBuf,
    /// 文件名里的 N
    pub gen: u64,
    ids: Table,
    msgs: Table,
    /// 每天合计的行数
    rows: usize,
    /// 两张表之后那部分（块目录和每天合计）的校验和
    sum: u64,
}

impl PartialEq for Base {
    fn eq(&self, o: &Base) -> bool {
        self.reference() == o.reference()
    }
}

/// 读一段并核对校验和，主文件不对就用副本
fn read(path: &Path, at: usize, len: usize, sum: u64) -> Option<Vec<u8>> {
    [path.to_path_buf(), twin(path)].iter().find_map(|p| {
        let mut b = vec![0; len];
        File::open(p).ok()?.read_exact_at(&mut b, at as u64).ok()?;
        (checksum(&b) == sum).then_some(b)
    })
}

fn twin(p: &Path) -> PathBuf {
    p.with_extension("base.bak")
}

impl Base {
    fn new(dir: &Path, gen: u64, ids: usize, msgs: usize) -> Base {
        let path = dir.join(format!("usage-{gen}.base"));
        Base { path, gen, ids: Table::new(0, ids, 8), msgs: Table::new(ids * 8, msgs, MSG), rows: 0, sum: 0 }
    }

    /// `usage.db` 里记的引用
    pub fn reference(&self) -> [u64; 5] {
        [self.gen, self.ids.n as u64, self.msgs.n as u64, self.rows as u64, self.sum]
    }

    /// 读块目录，并把每天合计加进 `rows`。引用来自已核对过校验和的 usage.db。
    pub fn open(dir: &Path, [gen, ids, msgs, n, sum]: [u64; 5], rows: &mut Rows) -> Option<Base> {
        let mut b = Base { rows: n as usize, sum, ..Base::new(dir, gen, ids as usize, msgs as usize) };
        let blocks = [&b.ids, &b.msgs].map(|t| (t.n * t.size).div_ceil(BLOCK));
        let tail = read(&b.path, b.msgs.at + b.msgs.n * MSG, (blocks[0] + blocks[1]) * 16 + b.rows * ROW, sum)?;
        let (index, days) = tail.split_at((blocks[0] + blocks[1]) * 16);
        let mut index = index.chunks_exact(16).map(|c| (word(c), word(&c[8..])));
        b.ids.index = index.by_ref().take(blocks[0]).collect();
        b.msgs.index = index.collect();
        rows.reserve(b.rows);
        rows.extend(days.chunks_exact(ROW).map(get_row));
        Some(b)
    }

    fn all_ids(&self) -> impl Iterator<Item = Result<u64, String>> + '_ {
        (0..self.ids.index.len()).flat_map(|i| {
            let (b, err) = self.ids.load(&self.path, i).map_or_else(|e| (Vec::new(), Some(Err(e))), |b| (b, None));
            (0..b.len() / 8).map(move |i| Ok(word(&b[i * 8..]))).chain(err)
        })
    }

    fn all_msgs(&self) -> Result<Vec<Msg>, String> {
        let mut v = Vec::with_capacity(self.msgs.n);
        for i in 0..self.msgs.index.len() {
            v.extend(self.msgs.load(&self.path, i)?.chunks_exact(MSG).map(Msg::from_bytes));
        }
        Ok(v)
    }

    /// 新写一份和它的副本，都落盘；`ids`、`msgs` 升序
    fn create(dir: &Path, gen: u64, ids: impl Iterator<Item = Result<u64, String>>, msgs: &[Msg], rows: &Rows) -> Result<Base, String> {
        let mut b = Base::new(dir, gen, 0, 0);
        let mut f = BufWriter::with_capacity(256 << 10, File::create(&b.path).map_err(unwritable)?);
        b.ids.write(&mut f, ids.map(|v| v.map(u64::to_le_bytes)))?;
        b.msgs.at = b.ids.n * 8;
        b.msgs.write(&mut f, msgs.iter().map(|m| Ok(m.bytes())))?;
        let mut tail = Vec::new();
        for (first, sum) in b.ids.index.iter().chain(&b.msgs.index) {
            tail.extend_from_slice(&first.to_le_bytes());
            tail.extend_from_slice(&sum.to_le_bytes());
        }
        for (k, t) in rows.iter().filter(|r| r.0.flags & DAY != 0) {
            put_row(&mut tail, k, t);
            b.rows += 1;
        }
        b.sum = checksum(&tail);
        let copy = twin(&b.path);
        f.write_all(&tail)
            .and_then(|_| f.into_inner()?.sync_all())
            .and_then(|_| fs::copy(&b.path, &copy))
            .and_then(|_| File::open(&copy)?.sync_all())
            .and_then(|_| File::open(dir)?.sync_all())
            .map_err(unwritable)?;
        Ok(b)
    }
}

pub fn unwritable(e: io::Error) -> String {
    crate::trf!("存档写不进去：{}", "Cannot write the history file: {}", e)
}

/// 删掉 usage.db 和 usage.bak 都不再引用的 base。先让改名落盘；删不掉也不要紧，下次再删。
pub fn remove_unused(dir: &Path, keep: [u64; 2]) {
    if File::open(dir).and_then(|d| d.sync_all()).is_err() {
        return;
    }
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let gen = name.to_str().and_then(|n| n.strip_prefix("usage-")).and_then(|n| {
            n.strip_suffix(".base").or(n.strip_suffix(".base.bak"))?.parse::<u64>().ok()
        });
        if gen.is_some_and(|g| !keep.contains(&g)) {
            let _ = fs::remove_file(e.path());
        }
    }
}

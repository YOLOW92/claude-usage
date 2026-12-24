//! 价格表：platform.claude.com/docs/en/about-claude/pricing，2026-12-24 核对。单位：美元 / 百万 token。

pub const AS_OF: &str = "2026-12-24";
pub const LONG: u8 = 1; // 提示超过 10 万 token（只有 Haiku 5.5 分档）
pub const FAST: u8 = 2; // 快速模式
pub const US: u8 = 4; // 限定美国推理

/// [输入, 输出, 5 分钟缓存写, 1 小时缓存写, 缓存读]
#[derive(Clone, Copy)]
pub struct Price {
    pub per_m: [f64; 5],
    /// false：官方表里没有这个型号（或它的快速模式），是估的
    pub exact: bool,
}

/// `us.anthropic.claude-opus-5-6-20261201-v1:0` → `opus-5-6`。相同即视为同一型号。
pub fn core(model: &str) -> &str {
    let m = model.rsplit(['/', '.']).next().unwrap_or(model);
    let m = m.strip_prefix("claude-").unwrap_or(m);
    let m = m.split(['[', '@']).next().unwrap_or(m);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let tail = |p: &str| p.len() == 8 && digits(p) || p.strip_prefix('v').is_some_and(|v| digits(v.split(':').next().unwrap_or("")));
    let mut at = 0;
    for p in m.split('-') {
        if at > 0 && tail(p) {
            return &m[..at - 1];
        }
        at += p.len() + 1;
    }
    m
}

pub const FAMILIES: [&str; 5] = ["opus", "sonnet", "haiku", "fable", "mythos"];

/// 系列（FAMILIES 的下标，其他名字是 5）和版本号，版本号可以直接比大小
pub fn version(core: &str) -> (u8, [u16; 3]) {
    let mut it = core.split('-');
    let fam = it.next().unwrap_or("");
    let mut v = [0; 3];
    for (a, n) in v.iter_mut().zip(it.filter_map(|p| p.parse().ok())) {
        *a = n;
    }
    (FAMILIES.iter().position(|f| *f == fam).unwrap_or(FAMILIES.len()) as u8, v)
}

/// `claude-opus-5-6` → `Opus 5.6`
pub fn display(model: &str) -> String {
    let c = core(model);
    let mut it = c.split('-');
    let fam = it.next().unwrap_or("");
    let rest: Vec<&str> = it.collect();
    let mut name: String = fam.chars().take(1).flat_map(|c| c.to_uppercase()).collect();
    name.push_str(fam.get(1..).unwrap_or(""));
    if !rest.is_empty() {
        name.push(' ');
        name.push_str(&rest.join("."));
    }
    name
}

pub fn price(model: &str, flags: u8) -> Option<Price> {
    let c = core(model);
    base(c).map(|p| p.with(c, flags))
}

/// 标志 0–7 各自的单价
pub fn prices(model: &str) -> [Option<Price>; 8] {
    let c = core(model);
    let b = base(c);
    std::array::from_fn(|f| b.map(|p| p.with(c, f as u8)))
}

fn base(core: &str) -> Option<Price> {
    let (i, o, cr, exact) = match core {
        "fable-5-2" | "mythos-5-2" => (8.0, 40.0, 0.20, true),
        "fable-5-1" | "mythos-5-1" => (10.0, 50.0, 0.25, true),
        "fable-5" | "mythos-5" => (10.0, 50.0, 1.0, true),
        "opus-5-6" | "opus-5-5" => (4.0, 20.0, 0.20, true),
        "opus-5" | "opus-4-8" | "opus-4-7" | "opus-4-6" | "opus-4-5" => (5.0, 25.0, 0.50, true),
        "opus-4-1" | "opus-4" => (15.0, 75.0, 1.50, true),
        "sonnet-5-6" | "sonnet-5-5" => (2.0, 10.0, 0.10, true),
        "sonnet-5" => (2.0, 10.0, 0.20, true),
        "sonnet-4-6" | "sonnet-4-5" | "sonnet-4" => (3.0, 15.0, 0.30, true),
        "haiku-5-5" => (0.10, 0.50, 0.01, true),
        "haiku-4-5" => (1.0, 5.0, 0.10, true),
        _ => match core.split('-').next().unwrap_or("") {
            "fable" | "mythos" => (8.0, 40.0, 0.20, false),
            "opus" => (4.0, 20.0, 0.20, false),
            "sonnet" => (2.0, 10.0, 0.10, false),
            "haiku" => (0.10, 0.50, 0.01, false),
            _ => return None,
        },
    };
    Some(Price { per_m: [i, o, i * 1.25, i * 2.0, cr], exact })
}

/// 定点写一个非负数，group：千位加逗号。标准库的浮点格式化要多花两三倍指令，而动画每帧都要写数字。
pub fn digits(out: &mut String, v: f64, places: i32, group: bool) {
    let mut n = (v * 10f64.powi(places) + 0.5) as u64;
    let mut buf = [0; 32];
    let (mut at, mut k) = (buf.len(), -places);
    // k：正要写的是整数部分从右数第几位，负数是小数
    while n > 0 || k <= 0 {
        if k == 0 && places > 0 || group && k > 0 && k % 3 == 0 {
            at -= 1;
            buf[at] = if k == 0 { b'.' } else { b',' };
        }
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        k += 1;
    }
    out.push_str(std::str::from_utf8(&buf[at..]).unwrap_or(""));
}

/// 单价：整数不带小数，否则至少两位、至多四位
pub fn unit(v: f64) -> String {
    let mut s = String::from("$");
    if v.fract() == 0.0 {
        digits(&mut s, v, 0, false);
        return s;
    }
    digits(&mut s, v, 4, false);
    let dot = s.len() - 5;
    s.truncate(s.trim_end_matches('0').len().max(dot + 3));
    s
}

/// 提示越长单价越高的型号，表里写的是起价
pub fn tiered(name: &str) -> bool {
    name == "Haiku 5.5"
}

impl Price {
    fn with(self, core: &str, flags: u8) -> Price {
        let (mut k, mut exact) = (1.0, self.exact);
        if flags & LONG != 0 && core == "haiku-5-5" {
            k *= 5.0;
        }
        if flags & FAST != 0 {
            k *= 2.0;
            exact &= matches!(core, "fable-5-2" | "mythos-5-2" | "opus-5-6" | "opus-5-5" | "opus-5");
        }
        if flags & US != 0 {
            k *= 1.1;
        }
        Price { per_m: self.per_m.map(|v| v * k), exact }
    }
    pub fn cost(&self, t: &[u64; 5]) -> f64 {
        self.per_m.iter().zip(t).map(|(p, &n)| p * n as f64 / 1e6).sum()
    }
}

pub fn cost(model: &str, flags: u8, t: &[u64; 5]) -> f64 {
    price(model, flags).map_or(0.0, |p| p.cost(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(display("claude-opus-5-6"), "Opus 5.6");
        assert_eq!(display("claude-haiku-4-5-20251001"), "Haiku 4.5");
        assert_eq!(display("claude-sonnet-5"), "Sonnet 5");
        assert_eq!(core("us.anthropic.claude-opus-4-5-20251101-v1:0"), "opus-4-5");
        assert_eq!((core("claude-opus-4-5@20251101"), core("claude-opus-5-6[1m]")), ("opus-4-5", "opus-5-6"));
        assert_eq!((version("opus-5-6"), version("gpt-7")), ((0, [5, 6, 0]), (5, [7, 0, 0])));
        assert!(version("opus-5-6") > version("opus-5") && version("opus-5") > version("opus-4-8"));
    }

    #[test]
    fn official_example() {
        // 定价页算例：Opus 5.6，1 万输入 + 4 万缓存读 + 1.5 万输出 = 0.04 + 0.008 + 0.30
        assert!((cost("claude-opus-5-6", 0, &[10_000, 15_000, 0, 0, 40_000]) - 0.348).abs() < 1e-9);
        assert!((cost("claude-haiku-5-5", LONG, &[1_000_000, 0, 0, 0, 0]) - 0.5).abs() < 1e-9);
        assert!((cost("claude-opus-5-6", FAST, &[0, 1_000_000, 0, 0, 0]) - 40.0).abs() < 1e-9);
    }

    /// 逐行抄自官方定价页：输入、5 分钟写、1 小时写、缓存读、输出
    #[test]
    fn official_table() {
        for (names, [i, w5, w1, r, o]) in [
            (&["fable-5-2", "mythos-5-2"][..], [8.0, 10.0, 16.0, 0.20, 40.0]),
            (&["fable-5-1", "mythos-5-1"], [10.0, 12.5, 20.0, 0.25, 50.0]),
            (&["fable-5", "mythos-5"], [10.0, 12.5, 20.0, 1.0, 50.0]),
            (&["opus-5-6", "opus-5-5"], [4.0, 5.0, 8.0, 0.20, 20.0]),
            (&["opus-5", "opus-4-8", "opus-4-7", "opus-4-6", "opus-4-5"], [5.0, 6.25, 10.0, 0.50, 25.0]),
            (&["opus-4-1", "opus-4"], [15.0, 18.75, 30.0, 1.50, 75.0]),
            (&["sonnet-5-6", "sonnet-5-5"], [2.0, 2.5, 4.0, 0.10, 10.0]),
            (&["sonnet-5"], [2.0, 2.5, 4.0, 0.20, 10.0]),
            (&["sonnet-4-6", "sonnet-4-5", "sonnet-4"], [3.0, 3.75, 6.0, 0.30, 15.0]),
            (&["haiku-5-5"], [0.10, 0.125, 0.20, 0.01, 0.50]),
            (&["haiku-4-5"], [1.0, 1.25, 2.0, 0.10, 5.0]),
        ] {
            for n in names {
                let p = price(&format!("claude-{n}"), 0).unwrap();
                assert!(p.exact);
                p.per_m.iter().zip([i, o, w5, w1, r]).for_each(|(a, b)| assert!((a - b).abs() < 1e-12, "{n}"));
            }
        }
        let long = price("claude-haiku-5-5", LONG | US).unwrap().per_m;
        long.iter().zip([0.5, 2.5, 0.625, 1.0, 0.05]).for_each(|(a, b)| assert!((a - b * 1.1).abs() < 1e-12));
        assert_eq!(price("claude-opus-5-6", LONG).unwrap().per_m[0], 4.0);
        assert!(price("claude-opus-5", FAST).unwrap().exact && !price("claude-opus-4-8", FAST).unwrap().exact);
    }

    #[test]
    fn unit_prices() {
        let all = [4.0, 0.2, 2.5, 0.125, 0.01].map(unit);
        assert_eq!(all, ["$4", "$0.20", "$2.50", "$0.125", "$0.01"]);
        assert!(tiered(&display("claude-haiku-5-5")));
        assert_eq!([0.0, 10.0, 0.0625].map(unit), ["$0", "$10", "$0.0625"]);
    }

    /// 和标准库的写法一致
    #[test]
    fn digits_match_std() {
        let mut x = 7u64;
        for i in 0..200_000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            // 避开正好一半的情况（标准库按二进制真值取舍）和超出双精度整数范围的
            let v = (x >> 11) as f64 / [1e4, 1e8, 1e12, 1e16][i % 4];
            for p in [0, 1, 2, 4] {
                let half = (v * 10f64.powi(p)).fract();
                if (half - 0.5).abs() > 1e-3 && v * 10f64.powi(p) < 1e12 {
                    let mut s = String::new();
                    digits(&mut s, v, p, false);
                    assert_eq!(s, format!("{v:.*}", p as usize));
                }
            }
        }
    }

    #[test]
    fn unknown_uses_family() {
        assert!(!price("claude-opus-6", 0).unwrap().exact);
        assert!(price("gpt-x", 0).is_none());
    }
}

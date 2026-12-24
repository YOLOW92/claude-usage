//! 只为一件事写的 JSON 走读器：逐个访问对象的顶层字段，其余原样跳过，不分配内存。

/// `i` 指向开头的引号，返回结尾引号之后的位置。
fn string_end(b: &[u8], i: usize) -> Option<usize> {
    let mut p = i + 1;
    loop {
        p += crate::scan::find_byte(&b[p.min(b.len())..], b'"')?;
        let mut q = p;
        while q > i + 1 && b[q - 1] == b'\\' {
            q -= 1;
        }
        p += 1;
        if (p - 1 - q) % 2 == 0 {
            return Some(p);
        }
    }
}

fn ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn value_end(b: &[u8], i: usize) -> Option<usize> {
    match *b.get(i)? {
        b'"' => string_end(b, i),
        b'{' | b'[' => {
            let (mut depth, mut p) = (0usize, i);
            loop {
                match *b.get(p)? {
                    b'"' => {
                        p = string_end(b, p)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(p + 1);
                        }
                    }
                    _ => {}
                }
                p += 1;
            }
        }
        _ => {
            let mut p = i;
            while p < b.len() && !matches!(b[p], b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t') {
                p += 1;
            }
            (p > i).then_some(p)
        }
    }
}

/// 读出 `*i` 处的值，把 `*i` 移到它后面。
pub fn value<'a>(b: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
    let v = *i;
    *i = value_end(b, v)?;
    Some(&b[v..*i])
}

/// 走一遍 `*i` 处的对象，把 `*i` 移到它后面。每个字段调用一次 `f(键, 位置)`，由它用 `value` 或 `object`
/// 把位置移过值；它返回 None 就提前结束。键不解转义（要找的键都是纯 ASCII）。残缺的 JSON 返回 None。
pub fn object<'a>(b: &'a [u8], i: &mut usize, mut f: impl FnMut(&'a [u8], &mut usize) -> Option<()>) -> Option<()> {
    let mut p = ws(b, *i);
    if *b.get(p)? != b'{' {
        return None;
    }
    p = ws(b, p + 1);
    if *b.get(p)? == b'}' {
        *i = p + 1;
        return Some(());
    }
    loop {
        if *b.get(p)? != b'"' {
            return None;
        }
        let end = string_end(b, p)?;
        let key = &b[p + 1..end - 1];
        p = ws(b, end);
        if *b.get(p)? != b':' {
            return None;
        }
        p = ws(b, p + 1);
        f(key, &mut p)?;
        p = ws(b, p);
        match *b.get(p)? {
            b',' => p = ws(b, p + 1),
            b'}' => {
                *i = p + 1;
                return Some(());
            }
            _ => return None,
        }
    }
}

/// 访问对象 `b` 的每个字段。
pub fn fields<'a>(b: &'a [u8], mut f: impl FnMut(&'a [u8], &'a [u8])) -> Option<()> {
    object(b, &mut 0, |k, i| {
        f(k, value(b, i)?);
        Some(())
    })
}

/// 字符串值去掉引号；不是字符串就返回空。
pub fn text(v: &[u8]) -> &[u8] {
    if v.len() >= 2 && v[0] == b'"' { &v[1..v.len() - 1] } else { b"" }
}

/// 字符串值，解掉转义；残缺的转义原样跳过
pub fn string(v: &[u8]) -> String {
    let s = String::from_utf8_lossy(text(v));
    if !s.contains('\\') {
        return s.into_owned();
    }
    let (mut units, mut it) = (Vec::<u16>::with_capacity(s.len()), s.chars());
    while let Some(mut c) = it.next() {
        if c == '\\' {
            c = match it.next() {
                Some('u') => {
                    if let Some(u) = it.as_str().get(..4).and_then(|h| u16::from_str_radix(h, 16).ok()) {
                        units.push(u); // 表情符号是连着的两个，最后一起拼
                        it = it.as_str()[4..].chars();
                    }
                    continue;
                }
                Some('n' | 't' | 'r') | None => ' ',
                Some(c) => c,
            };
        }
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16_lossy(&units)
}

/// 非负整数；null、小数部分等一律按能读到的整数部分算。
pub fn num(v: &[u8]) -> u64 {
    v.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a.saturating_mul(10).saturating_add((c - b'0') as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(src: &str, key: &str) -> Option<String> {
        let mut r = None;
        fields(src.as_bytes(), |k, v| {
            if k == key.as_bytes() {
                r = Some(String::from_utf8(v.to_vec()).unwrap());
            }
        })?;
        r
    }

    #[test]
    fn nested_quotes_do_not_leak() {
        let s = r#"{"content":"假的 \"usage\":{\"input_tokens\":9} \\","a":[{"usage":1},"}"], "usage" : {"input_tokens":5}}"#;
        assert_eq!(get(s, "usage").unwrap(), r#"{"input_tokens":5}"#);
        assert_eq!(get(s, "a").unwrap(), r#"[{"usage":1},"}"]"#);
    }

    #[test]
    fn truncated_is_rejected() {
        for s in ["{", r#"{"a"#, r#"{"a":"b"#, r#"{"a":{"b":1}"#, r#"{"a":1,"#, "", "[1]", r#"{"a":"\"#] {
            assert!(fields(s.as_bytes(), |_, _| {}).is_none(), "{s}");
        }
    }

    #[test]
    fn nested_object_is_walked_in_place() {
        let s = br#"{"a":1,"m":{"x":"}","y":[2]} ,"z":3}tail"#;
        let (mut i, mut seen) = (0, Vec::new());
        object(s, &mut i, |k, i| {
            if k == b"m" {
                return object(s, i, |k, i| {
                    seen.push((k, value(s, i)?));
                    Some(())
                });
            }
            seen.push((k, value(s, i)?));
            Some(())
        })
        .unwrap();
        assert_eq!(&s[i..], b"tail");
        assert_eq!(seen, [(&b"a"[..], &b"1"[..]), (b"x", b"\"}\""), (b"y", b"[2]"), (b"z", b"3")]);
        assert!(object(s, &mut 0, |_, _| None).is_none());
    }

    #[test]
    fn escapes() {
        let s = |v: &str| string(v.as_bytes());
        assert_eq!(s(r#""a\"b\\c\n\u4e2d\ud83d\ude00 文""#), "a\"b\\c 中😀 文");
        assert_eq!((s("null"), s(r#""\u12""#), s(r#""\u中文字""#)), (String::new(), "12".into(), "中文字".into()));
    }

    #[test]
    fn numbers() {
        assert_eq!((num(b"123"), num(b"null"), num(b"0")), (123, 0, 0));
    }
}

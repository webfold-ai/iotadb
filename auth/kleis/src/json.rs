//! Minimal JSON — zero-dep, just enough for the Unkey + Vault wire shapes. A small recursive-descent
//! parser + emitter; numbers as f64 (the APIs use integer TTLs/versions, emitted without a trailing
//! `.0`). Not a general JSON library — the masquerade's request/response envelopes only.

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fs) => fs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Num(n) => Some(*n as u64),
            _ => None,
        }
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    out.push_str(&(*n as i64).to_string());
                } else {
                    out.push_str(&n.to_string());
                }
            }
            Json::Str(s) => write_str(s, out),
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Obj(fs) => {
                out.push('{');
                for (i, (k, v)) in fs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_str(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

impl core::fmt::Display for Json {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut s = String::new();
        self.write(&mut s);
        f.write_str(&s)
    }
}

fn write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Deepest array/object nesting [`parse`] accepts. The parser is recursive and its input arrives off a
/// socket: without a bound a few KB of `[` overflow the stack and abort the process.
const MAX_DEPTH: usize = 64;

/// Parse a JSON document. Returns `None` on malformed input (or nesting deeper than 64).
pub fn parse(s: &str) -> Option<Json> {
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    let v = parse_value(&b, &mut i, 0)?;
    skip_ws(&b, &mut i);
    Some(v)
}

fn skip_ws(b: &[char], i: &mut usize) {
    while *i < b.len() && matches!(b[*i], ' ' | '\t' | '\n' | '\r') {
        *i += 1;
    }
}

fn parse_value(b: &[char], i: &mut usize, depth: usize) -> Option<Json> {
    skip_ws(b, i);
    if *i >= b.len() {
        return None;
    }
    match b[*i] {
        '{' | '[' if depth >= MAX_DEPTH => None,
        '{' => parse_obj(b, i, depth + 1),
        '[' => parse_arr(b, i, depth + 1),
        '"' => parse_str(b, i).map(Json::Str),
        't' => parse_lit(b, i, "true", Json::Bool(true)),
        'f' => parse_lit(b, i, "false", Json::Bool(false)),
        'n' => parse_lit(b, i, "null", Json::Null),
        _ => parse_num(b, i),
    }
}

fn parse_lit(b: &[char], i: &mut usize, lit: &str, v: Json) -> Option<Json> {
    for c in lit.chars() {
        if *i >= b.len() || b[*i] != c {
            return None;
        }
        *i += 1;
    }
    Some(v)
}

fn parse_str(b: &[char], i: &mut usize) -> Option<String> {
    *i += 1; // opening quote
    let mut s = String::new();
    while *i < b.len() {
        let c = b[*i];
        *i += 1;
        match c {
            '"' => return Some(s),
            '\\' => {
                if *i >= b.len() {
                    return None;
                }
                let e = b[*i];
                *i += 1;
                match e {
                    '"' => s.push('"'),
                    '\\' => s.push('\\'),
                    '/' => s.push('/'),
                    'n' => s.push('\n'),
                    'r' => s.push('\r'),
                    't' => s.push('\t'),
                    'b' => s.push('\u{8}'),
                    'f' => s.push('\u{c}'),
                    'u' => {
                        let mut code = 0u32;
                        for _ in 0..4 {
                            if *i >= b.len() {
                                return None;
                            }
                            code = code * 16 + b[*i].to_digit(16)?;
                            *i += 1;
                        }
                        s.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    _ => return None,
                }
            }
            c => s.push(c),
        }
    }
    None
}

fn parse_num(b: &[char], i: &mut usize) -> Option<Json> {
    let start = *i;
    while *i < b.len() && matches!(b[*i], '0'..='9' | '-' | '+' | '.' | 'e' | 'E') {
        *i += 1;
    }
    let s: String = b[start..*i].iter().collect();
    s.parse::<f64>().ok().map(Json::Num)
}

fn parse_arr(b: &[char], i: &mut usize, depth: usize) -> Option<Json> {
    *i += 1; // [
    let mut out = Vec::new();
    skip_ws(b, i);
    if *i < b.len() && b[*i] == ']' {
        *i += 1;
        return Some(Json::Arr(out));
    }
    loop {
        out.push(parse_value(b, i, depth)?);
        skip_ws(b, i);
        match b.get(*i) {
            Some(',') => *i += 1,
            Some(']') => {
                *i += 1;
                return Some(Json::Arr(out));
            }
            _ => return None,
        }
    }
}

fn parse_obj(b: &[char], i: &mut usize, depth: usize) -> Option<Json> {
    *i += 1; // {
    let mut out = Vec::new();
    skip_ws(b, i);
    if *i < b.len() && b[*i] == '}' {
        *i += 1;
        return Some(Json::Obj(out));
    }
    loop {
        skip_ws(b, i);
        if b.get(*i) != Some(&'"') {
            return None;
        }
        let k = parse_str(b, i)?;
        skip_ws(b, i);
        if b.get(*i) != Some(&':') {
            return None;
        }
        *i += 1;
        let v = parse_value(b, i, depth)?;
        out.push((k, v));
        skip_ws(b, i);
        match b.get(*i) {
            Some(',') => *i += 1,
            Some('}') => {
                *i += 1;
                return Some(Json::Obj(out));
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let src = r#"{"key":"tc_abc","ttl":3600,"data":{"pw":"hunter2"},"ok":true}"#;
        let v = parse(src).unwrap();
        assert_eq!(v.get("key").unwrap().as_str(), Some("tc_abc"));
        assert_eq!(v.get("ttl").unwrap().as_u64(), Some(3600));
        assert_eq!(
            v.get("data").unwrap().get("pw").unwrap().as_str(),
            Some("hunter2")
        );
        assert_eq!(v.get("ok"), Some(&Json::Bool(true)));
        // emit preserves integers without a trailing .0
        assert!(Json::Num(3600.0).to_string() == "3600");
    }

    #[test]
    fn nesting_is_bounded_instead_of_overflowing_the_stack() {
        let nest = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        assert!(parse(&nest(64)).is_some());
        assert!(parse(&nest(65)).is_none());
        assert!(parse(&"[".repeat(1_000_000)).is_none());
        let obj = |n: usize| format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n));
        assert!(parse(&obj(64)).is_some());
        assert!(parse(&obj(65)).is_none());
    }

    #[test]
    fn escapes_roundtrip() {
        let v = Json::Obj(vec![("m".into(), Json::Str("a\"b\\c\nd".into()))]);
        let s = v.to_string();
        let back = parse(&s).unwrap();
        assert_eq!(back.get("m").unwrap().as_str(), Some("a\"b\\c\nd"));
    }
}

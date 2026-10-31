//! Just enough JSON to read `cargo metadata`.
//!
//! Written here rather than taken from a crate: this binary runs in CI and in
//! a pre-push hook, and pulling a dependency tree in order to check a
//! dependency tree is its own joke. The shape needed is small — objects,
//! arrays, strings, numbers, booleans, null — and the one consumer wants three
//! string fields out of an array of objects.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }
}

pub fn parse(text: &str) -> Result<Value, String> {
    let bytes: Vec<char> = text.chars().collect();
    let mut at = 0usize;
    let value = parse_value(&bytes, &mut at)?;
    skip_space(&bytes, &mut at);
    if at != bytes.len() {
        return Err(format!("trailing data at {at}"));
    }
    Ok(value)
}

fn skip_space(c: &[char], at: &mut usize) {
    while *at < c.len() && c[*at].is_whitespace() {
        *at += 1;
    }
}

fn parse_value(c: &[char], at: &mut usize) -> Result<Value, String> {
    skip_space(c, at);
    match c.get(*at) {
        None => Err("unexpected end of input".into()),
        Some('{') => parse_object(c, at),
        Some('[') => parse_array(c, at),
        Some('"') => Ok(Value::String(parse_string(c, at)?)),
        Some('t') => expect(c, at, "true").map(|_| Value::Bool(true)),
        Some('f') => expect(c, at, "false").map(|_| Value::Bool(false)),
        Some('n') => expect(c, at, "null").map(|_| Value::Null),
        Some(_) => parse_number(c, at),
    }
}

fn expect(c: &[char], at: &mut usize, word: &str) -> Result<(), String> {
    for ch in word.chars() {
        if c.get(*at) != Some(&ch) {
            return Err(format!("expected {word} at {at}"));
        }
        *at += 1;
    }
    Ok(())
}

fn parse_object(c: &[char], at: &mut usize) -> Result<Value, String> {
    *at += 1; // '{'
    let mut pairs = Vec::new();
    loop {
        skip_space(c, at);
        match c.get(*at) {
            Some('}') => {
                *at += 1;
                return Ok(Value::Object(pairs));
            }
            Some(',') => {
                *at += 1;
                continue;
            }
            Some('"') => {
                let key = parse_string(c, at)?;
                skip_space(c, at);
                if c.get(*at) != Some(&':') {
                    return Err(format!("expected ':' at {at}"));
                }
                *at += 1;
                let value = parse_value(c, at)?;
                pairs.push((key, value));
            }
            _ => return Err(format!("bad object at {at}")),
        }
    }
}

fn parse_array(c: &[char], at: &mut usize) -> Result<Value, String> {
    *at += 1; // '['
    let mut items = Vec::new();
    loop {
        skip_space(c, at);
        match c.get(*at) {
            Some(']') => {
                *at += 1;
                return Ok(Value::Array(items));
            }
            Some(',') => {
                *at += 1;
                continue;
            }
            None => return Err("unterminated array".into()),
            _ => items.push(parse_value(c, at)?),
        }
    }
}

fn parse_string(c: &[char], at: &mut usize) -> Result<String, String> {
    *at += 1; // '"'
    let mut out = String::new();
    while let Some(&ch) = c.get(*at) {
        *at += 1;
        match ch {
            '"' => return Ok(out),
            '\\' => {
                let Some(&esc) = c.get(*at) else { return Err("bad escape".into()) };
                *at += 1;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = c.get(*at..*at + 4).ok_or("short \\u")?.iter().collect();
                        *at += 4;
                        let code = u32::from_str_radix(&hex, 16).map_err(|e| e.to_string())?;
                        // A surrogate half on its own cannot be a char; the
                        // replacement keeps parsing rather than failing a scan
                        // over somebody else's metadata.
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    other => return Err(format!("unknown escape \\{other}")),
                }
            }
            other => out.push(other),
        }
    }
    Err("unterminated string".into())
}

fn parse_number(c: &[char], at: &mut usize) -> Result<Value, String> {
    let start = *at;
    while let Some(&ch) = c.get(*at) {
        if ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | 'e' | 'E') {
            *at += 1;
        } else {
            break;
        }
    }
    let text: String = c[start..*at].iter().collect();
    text.parse::<f64>().map(Value::Number).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_shape_cargo_metadata_produces() {
        let text = r#"{"packages":[
            {"name":"serde","version":"1.0.0","license":"MIT OR Apache-2.0"},
            {"name":"ring","version":"0.17.0","license":null}
        ],"version":1}"#;
        let v = parse(text).expect("parses");
        let packages = v.get("packages").and_then(Value::as_array).expect("array");
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].get("name").and_then(Value::as_str), Some("serde"));
        assert_eq!(
            packages[0].get("license").and_then(Value::as_str),
            Some("MIT OR Apache-2.0")
        );
        assert_eq!(packages[1].get("license"), Some(&Value::Null));
        assert_eq!(packages[1].get("license").and_then(Value::as_str), None);
    }

    #[test]
    fn handles_escapes_and_nesting() {
        let v = parse(r#"{"a":"line\nbreak \"quoted\" A","b":[1,-2.5,1e3,true,null]}"#)
            .expect("parses");
        assert_eq!(v.get("a").and_then(Value::as_str), Some("line\nbreak \"quoted\" A"));
        let b = v.get("b").and_then(Value::as_array).expect("array");
        assert_eq!(b.len(), 5);
        assert_eq!(b[1], Value::Number(-2.5));
        assert_eq!(b[2], Value::Number(1000.0));
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(parse("{").is_err());
        assert!(parse(r#"{"a":}"#).is_err());
        assert!(parse(r#"{"a":1}trailing"#).is_err());
        assert!(parse(r#""unterminated"#).is_err());
    }

    /// A licence expression is the one field that matters here, and a crate
    /// without one must read as absent rather than as the string "null".
    #[test]
    fn a_missing_licence_is_absent_not_a_string() {
        let v = parse(r#"{"license":null}"#).expect("parses");
        assert!(v.get("license").and_then(Value::as_str).is_none());
    }
}

//! A small SPA-JSON reader and writer: the relaxed JSON PipeWire's config files use.
//!
//! SPA-JSON differs from JSON in that the top level may be a bare list of `key = value` pairs,
//! keys and values may be unquoted words, `=` or `:` separate keys from values, commas are
//! optional and `#` starts a comment that runs to the end of the line. The reader accepts that; the
//! writer always quotes strings and indents with four spaces, so its output is stable byte for
//! byte.

use std::fmt::Write as _;

/// A parsed value. Objects keep their order (PipeWire config is order-sensitive).
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, kept as written (`48000`, `0.707`).
    Number(String),
    /// A string, quoted or bare.
    String(String),
    /// `[ ... ]`.
    Array(Vec<Value>),
    /// `{ ... }`, in order.
    Object(Vec<(String, Value)>),
}

impl Value {
    /// A quoted string.
    pub fn str(s: impl Into<String>) -> Value {
        Value::String(s.into())
    }

    /// An integer.
    pub fn int(n: i64) -> Value {
        Value::Number(n.to_string())
    }

    /// A decimal number with three decimals (stable formatting).
    pub fn num(x: f32) -> Value {
        Value::Number(format!("{x:.3}"))
    }

    /// The value under `key` in an object (the first one).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string inside, if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// The items, if this is an array.
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }
}

/// A parse error with the byte offset where it happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Byte offset.
    pub at: usize,
    /// What went wrong.
    pub what: &'static str,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SPA-JSON error at byte {}: {}", self.at, self.what)
    }
}

impl std::error::Error for ParseError {}

/// Parses a whole config file: the top level is an object without braces (braces are allowed
/// too).
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.skip();
    let v = if p.peek() == Some(b'{') {
        p.value()?
    } else {
        p.members(None)?
    };
    p.skip();
    if p.i != p.s.len() {
        return Err(p.err("unexpected text after the end"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

const DELIMS: &[u8] = b"{}[]=:,\"#";

impl Parser<'_> {
    fn err(&self, what: &'static str) -> ParseError {
        ParseError { at: self.i, what }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// Skips white space, commas and comments.
    fn skip(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() || c == b',' {
                self.i += 1;
            } else if c == b'#' {
                while let Some(c) = self.peek() {
                    self.i += 1;
                    if c == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    /// Object members until `close` (or the end of input when `close` is `None`).
    fn members(&mut self, close: Option<u8>) -> Result<Value, ParseError> {
        let mut kv = Vec::new();
        loop {
            self.skip();
            match self.peek() {
                None if close.is_none() => return Ok(Value::Object(kv)),
                None => return Err(self.err("an object is not closed")),
                Some(c) if Some(c) == close => {
                    self.i += 1;
                    return Ok(Value::Object(kv));
                }
                _ => {}
            }
            let key = match self.peek() {
                Some(b'"') => self.quoted()?,
                Some(c) if !DELIMS.contains(&c) => self.bare(),
                _ => return Err(self.err("expected a key")),
            };
            self.skip();
            match self.peek() {
                Some(b'=') | Some(b':') => self.i += 1,
                _ => return Err(self.err("expected = or : after a key")),
            }
            self.skip();
            let v = self.value()?;
            kv.push((key, v));
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        self.skip();
        match self.peek() {
            None => Err(self.err("expected a value")),
            Some(b'{') => {
                self.i += 1;
                self.members(Some(b'}'))
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    self.skip();
                    match self.peek() {
                        None => return Err(self.err("an array is not closed")),
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Value::Array(items));
                        }
                        _ => items.push(self.value()?),
                    }
                }
            }
            Some(b'"') => Ok(Value::String(self.quoted()?)),
            Some(c) if DELIMS.contains(&c) => Err(self.err("unexpected character")),
            Some(_) => {
                let w = self.bare();
                Ok(match w.as_str() {
                    "null" => Value::Null,
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ if is_number(&w) => Value::Number(w),
                    _ => Value::String(w),
                })
            }
        }
    }

    fn bare(&mut self) -> String {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() || DELIMS.contains(&c) {
                break;
            }
            self.i += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.i]).into_owned()
    }

    fn quoted(&mut self) -> Result<String, ParseError> {
        self.i += 1; // opening quote
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None => return Err(self.err("a string is not closed")),
                Some(b'"') => {
                    self.i += 1;
                    return String::from_utf8(out).map_err(|_| self.err("a string is not UTF-8"));
                }
                Some(b'\\') => {
                    self.i += 1;
                    let c = self
                        .peek()
                        .ok_or_else(|| self.err("a string is not closed"))?;
                    self.i += 1;
                    match c {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'"' | b'\\' | b'/' => out.push(c),
                        _ => return Err(self.err("unknown escape in a string")),
                    }
                }
                Some(c) => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }
}

fn is_number(w: &str) -> bool {
    let w = w.strip_prefix('-').unwrap_or(w);
    !w.is_empty() && w.starts_with(|c: char| c.is_ascii_digit()) && w.parse::<f64>().is_ok()
}

/// Writes a top-level object as a config file body (no braces around the top level).
pub fn write_file(top: &[(String, Value)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in top.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{} = ", key(k));
        write_value(&mut out, v, 0);
        out.push('\n');
    }
    out
}

fn key(k: &str) -> String {
    let plain = !k.is_empty()
        && k.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    if plain { k.to_owned() } else { quote(k) }
}

/// Quotes a string, escaping `"`, `\` and control characters.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_scalar(v: &Value) -> bool {
    !matches!(v, Value::Array(_) | Value::Object(_))
}

fn write_value(out: &mut String, v: &Value, depth: usize) {
    let pad = "    ".repeat(depth + 1);
    let end = "    ".repeat(depth);
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(n),
        Value::String(s) => out.push_str(&quote(s)),
        Value::Array(items) if items.iter().all(is_scalar) => {
            out.push('[');
            for item in items {
                out.push(' ');
                write_value(out, item, depth);
            }
            out.push_str(" ]");
        }
        Value::Array(items) => {
            out.push_str("[\n");
            for item in items {
                out.push_str(&pad);
                write_value(out, item, depth + 1);
                out.push('\n');
            }
            out.push_str(&end);
            out.push(']');
        }
        Value::Object(kv) if kv.is_empty() => out.push_str("{ }"),
        Value::Object(kv) => {
            out.push_str("{\n");
            for (k, v) in kv {
                let _ = write!(out, "{pad}{} = ", key(k));
                write_value(out, v, depth + 1);
                out.push('\n');
            }
            out.push_str(&end);
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pipewire_style_config() {
        let text = r#"
# a comment
context.modules = [
    { name = libpipewire-module-loopback
        args = {
            node.description = "Two words"   # trailing comment
            audio.position = [ FL FR ]
            capture.props = { node.passive = true, audio.rate: 48000 }
            "quoted.key" = -1.5
        }
    }
]
"#;
        let v = parse(text).unwrap();
        let m = &v.get("context.modules").unwrap().as_array().unwrap()[0];
        assert_eq!(
            m.get("name").unwrap().as_str(),
            Some("libpipewire-module-loopback")
        );
        let args = m.get("args").unwrap();
        assert_eq!(
            args.get("node.description").unwrap().as_str(),
            Some("Two words")
        );
        assert_eq!(
            args.get("audio.position").unwrap(),
            &Value::Array(vec![Value::str("FL"), Value::str("FR")])
        );
        let cap = args.get("capture.props").unwrap();
        assert_eq!(cap.get("node.passive"), Some(&Value::Bool(true)));
        assert_eq!(cap.get("audio.rate"), Some(&Value::int(48000)));
        assert_eq!(args.get("quoted.key"), Some(&Value::Number("-1.5".into())));
    }

    #[test]
    fn rejects_broken_text() {
        assert!(parse("a = { b = 1").is_err());
        assert!(parse("a = [ 1 2").is_err());
        assert!(parse("a = \"open").is_err());
        assert!(parse("a 1").is_err());
        assert!(parse("a = }").is_err());
        assert!(parse("{ a = 1 } b").is_err());
    }

    #[test]
    fn writer_output_reads_back_the_same() {
        let tree = vec![(
            "x.y".to_string(),
            Value::Array(vec![Value::Object(vec![
                ("s".into(), Value::str("he said \"hi\" \\ bye")),
                ("n".into(), Value::num(0.5)),
                ("b".into(), Value::Bool(false)),
                (
                    "a".into(),
                    Value::Array(vec![Value::str("FL"), Value::int(2)]),
                ),
                ("o".into(), Value::Object(vec![])),
                ("odd key".into(), Value::Null),
            ])]),
        )];
        let text = write_file(&tree);
        assert_eq!(parse(&text).unwrap(), Value::Object(tree));
    }
}

//! The canonical JSON encoding of an attribute's value: the identity the
//! value index (AVET) and the attribute index (AEVT) give a value without
//! decoding it (ADR-006, decision 6).
//!
//! The encoding is computed from the raw JSON text by a small hand-written
//! parser and writer, never through [`serde_json::Value`]: a `Value` holds
//! an integer wider than 64 bits as the nearest `f64`, and its output
//! depends on serde_json features (`preserve_order`, `arbitrary_precision`)
//! that a downstream crate can enable through feature unification.
//!
//! The canonical form of a JSON value is JSON itself:
//!
//! - whitespace is removed;
//! - arrays keep their order;
//! - object members are sorted by the bytes of their decoded key, and an
//!   object with the same key twice has no canonical form
//!   ([`CanonError::DuplicateKey`]);
//! - strings are decoded and re-encoded by serde_json (`"` and `\` and
//!   control characters escaped, everything else as is, so `"\u00e9"` and
//!   `"é"`, or `"\/"` and `"/"`, are the same string);
//! - an integer (a number without `.`, `e` or `E`) keeps its exact digits,
//!   also when wider than 64 bits, and `-0` becomes `0`; one outside the
//!   range of `f64` has no canonical form ([`CanonError::OutOfRange`]), as
//!   serde_json does not read it either;
//! - any other number is read as the nearest `f64` and written with Rust's
//!   `Display` for `f64`, the shortest decimal that reads back as the same
//!   `f64`, never in exponent form; a zero (also `-0.0`) is written `0`. So
//!   `1.0`, `1e0` and `1` are all `1`, and `1e21` is the integer
//!   `1000000000000000000000`. A number outside the range of `f64` has no
//!   canonical form ([`CanonError::OutOfRange`]);
//! - `true`, `false` and `null` are themselves.
//!
//! The encoding is idempotent: the canonical form of a canonical form is
//! itself.
//!
//! The encoding is persisted in the value and attribute indexes' sidecars,
//! so it is a contract: [`CANON_VERSION`] names it.

use serde::de::IgnoredAny;
use std::fmt::{self, Write as _};

/// The version of the canonical encoding, recorded in the sidecar headers
/// of the value index and the attribute index: bump on any change to the encoding; the probe is only a
/// safety net.
pub(crate) const CANON_VERSION: u64 = 1;

/// Nesting deeper than this has no canonical form, as serde_json does not
/// parse it either.
const MAX_DEPTH: usize = 128;

/// Sample values whose canonical form the value index and the attribute
/// index record in their sidecars ([`probe`]), so that a binary that
/// canonicalises differently rebuilds the index instead of using it: floats, zeros, an exponent, an
/// integer wider than 64 bits, a string with escapes and non-ASCII, and an
/// object whose keys need sorting.
const PROBE: &str = concat!(
    r#"[1.0,-0.0,-0,1E2,15e-8,0.1,-2.5e+3,123456789012345678901234567890,1e21,"#,
    r#""\u00e9\"\\\n\u0001\ud83d\ude00\/","#,
    r#"{"b":[true,false,null],"a":{}," ":[]}]"#,
);

/// Why a JSON text has no canonical form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CanonError {
    /// The text is not valid JSON.
    Invalid,
    /// An object has the same key twice.
    DuplicateKey,
    /// A number is outside the range of `f64`.
    OutOfRange,
    /// Arrays and objects are nested more than 128 deep.
    TooDeep,
    /// For [`attribute`]: the text is JSON, but not an object with a string
    /// `t`, nor a pair `[tag, v]` with a string tag.
    NotAnAttribute,
}

impl fmt::Display for CanonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CanonError::Invalid => "not valid JSON",
            CanonError::DuplicateKey => "an object has the same key twice",
            CanonError::OutOfRange => "a number is outside the range of f64",
            CanonError::TooDeep => "nested more than 128 deep",
            CanonError::NotAnAttribute => {
                "not an attribute: an object with a string `t`, or a pair `[tag, v]` with a string tag"
            }
        })
    }
}

impl std::error::Error for CanonError {}

/// The canonical form of the JSON text `json`; see the [module
/// documentation](self).
pub(crate) fn canonical(json: &str) -> Result<String, CanonError> {
    let mut parser = Parser::new(json);
    let mut out = String::with_capacity(json.len());
    parser.ws();
    parser.value(&mut out, 0)?;
    parser.ws();
    parser.end()?;
    Ok(out)
}

/// The tag and the canonical form of the `v` of the attribute `json`: an
/// object with a string `t` and an optional `v` (`null` if missing, as for
/// [`UnknownAttribute`](crate::UnknownAttribute)), or a pair `[tag, v]` with
/// a string tag (the sequence form serde's adjacently tagged enums also
/// accept). `t` and `v` may be in either order, and `t` or `v` twice is a
/// [`CanonError::DuplicateKey`]. Other keys are ignored, as serde's
/// adjacently tagged enums ignore them: their values need only be JSON as
/// serde's [`IgnoredAny`] reads it (a key twice or a number out of range in
/// them is no error).
pub(crate) fn attribute(json: &str) -> Result<(String, String), CanonError> {
    let mut parser = Parser::new(json);
    parser.ws();
    let parsed = match parser.peek() {
        Some(b'{') => parser.attribute_object()?,
        Some(b'[') => parser.attribute_pair()?,
        Some(_) => {
            // Valid JSON of another shape is not an attribute; anything
            // else is invalid.
            parser.value(&mut String::new(), 0)?;
            parser.ws();
            parser.end()?;
            return Err(CanonError::NotAnAttribute);
        }
        None => return Err(CanonError::Invalid),
    };
    parser.ws();
    parser.end()?;
    Ok(parsed)
}

/// The canonical form of the fixed sample values [`PROBE`], which the value
/// index and the attribute index record in their sidecar headers.
pub(crate) fn probe() -> String {
    canonical(PROBE).expect("the probe is valid JSON")
}

/// Append the canonical encoding of the string `s`: serde_json's, which
/// escapes `"`, `\` and control characters and nothing else.
fn write_string(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).expect("a string always serializes"));
}

/// A cursor over JSON text.
struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, at: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn peek_digit(&self) -> bool {
        self.peek().is_some_and(|b| b.is_ascii_digit())
    }

    /// Skip JSON whitespace.
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Result<(), CanonError> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(CanonError::Invalid)
        }
    }

    fn end(&self) -> Result<(), CanonError> {
        if self.at == self.text.len() {
            Ok(())
        } else {
            Err(CanonError::Invalid)
        }
    }

    /// Append the canonical form of the value at the cursor, which is at
    /// nesting depth `depth`.
    fn value(&mut self, out: &mut String, depth: usize) -> Result<(), CanonError> {
        match self.peek() {
            Some(b'{') => self.object(out, depth),
            Some(b'[') => self.array(out, depth),
            Some(b'"') => {
                let s = self.string()?;
                write_string(out, &s);
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => self.number(out),
            Some(b't') => self.literal(out, "true"),
            Some(b'f') => self.literal(out, "false"),
            Some(b'n') => self.literal(out, "null"),
            _ => Err(CanonError::Invalid),
        }
    }

    fn literal(&mut self, out: &mut String, word: &str) -> Result<(), CanonError> {
        if self.text[self.at..].starts_with(word) {
            self.at += word.len();
            out.push_str(word);
            Ok(())
        } else {
            Err(CanonError::Invalid)
        }
    }

    /// The decoded string at the cursor.
    fn string(&mut self) -> Result<String, CanonError> {
        let start = self.at;
        self.eat(b'"')?;
        // Only ASCII bytes are compared, and those never occur inside a
        // multi-byte UTF-8 sequence, so the token ends on a char boundary.
        loop {
            match self.peek() {
                None => return Err(CanonError::Invalid),
                Some(b'"') => {
                    self.at += 1;
                    break;
                }
                Some(b'\\') => self.at += 2,
                Some(_) => self.at += 1,
            }
        }
        // serde_json checks the escapes, control characters and surrogates.
        serde_json::from_str(&self.text[start..self.at]).map_err(|_| CanonError::Invalid)
    }

    fn array(&mut self, out: &mut String, depth: usize) -> Result<(), CanonError> {
        self.eat(b'[')?;
        if depth >= MAX_DEPTH {
            return Err(CanonError::TooDeep);
        }
        out.push('[');
        self.ws();
        if self.peek() == Some(b']') {
            self.at += 1;
            out.push(']');
            return Ok(());
        }
        loop {
            self.value(out, depth + 1)?;
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.at += 1;
                    out.push(',');
                    self.ws();
                }
                Some(b']') => {
                    self.at += 1;
                    out.push(']');
                    return Ok(());
                }
                _ => return Err(CanonError::Invalid),
            }
        }
    }

    fn object(&mut self, out: &mut String, depth: usize) -> Result<(), CanonError> {
        self.eat(b'{')?;
        if depth >= MAX_DEPTH {
            return Err(CanonError::TooDeep);
        }
        let mut members: Vec<(String, String)> = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.at += 1;
        } else {
            loop {
                let key = self.member_key()?;
                let mut value = String::new();
                self.value(&mut value, depth + 1)?;
                members.push((key, value));
                self.ws();
                match self.peek() {
                    Some(b',') => {
                        self.at += 1;
                        self.ws();
                    }
                    Some(b'}') => {
                        self.at += 1;
                        break;
                    }
                    _ => return Err(CanonError::Invalid),
                }
            }
        }
        // `String`'s order is the order of its bytes.
        members.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if members.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(CanonError::DuplicateKey);
        }
        out.push('{');
        for (i, (key, value)) in members.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_string(out, key);
            out.push(':');
            out.push_str(value);
        }
        out.push('}');
        Ok(())
    }

    /// The decoded key of an object member and its `:`, leaving the cursor
    /// at the member's value.
    fn member_key(&mut self) -> Result<String, CanonError> {
        if self.peek() != Some(b'"') {
            return Err(CanonError::Invalid);
        }
        let key = self.string()?;
        self.ws();
        self.eat(b':')?;
        self.ws();
        Ok(key)
    }

    fn number(&mut self, out: &mut String) -> Result<(), CanonError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                while self.peek_digit() {
                    self.at += 1;
                }
            }
            _ => return Err(CanonError::Invalid),
        }
        let mut integer = true;
        if self.peek() == Some(b'.') {
            integer = false;
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            integer = false;
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        let token = &self.text[start..self.at];
        let float: f64 = token.parse().map_err(|_| CanonError::Invalid)?;
        if !float.is_finite() {
            return Err(CanonError::OutOfRange);
        }
        if integer {
            // JSON has no leading zeros, so the digits are already minimal.
            out.push_str(if token == "-0" { "0" } else { token });
            return Ok(());
        }
        if float == 0.0 {
            out.push('0');
        } else {
            write!(out, "{float}").expect("writing to a String does not fail");
        }
        Ok(())
    }

    /// One or more digits.
    fn digits(&mut self) -> Result<(), CanonError> {
        if !self.peek_digit() {
            return Err(CanonError::Invalid);
        }
        while self.peek_digit() {
            self.at += 1;
        }
        Ok(())
    }

    /// Skip the JSON value at the cursor as serde's [`IgnoredAny`] reads
    /// it: it must be valid JSON, but a key twice or a number out of range
    /// is no error, and nesting is not limited.
    fn skip_value(&mut self) -> Result<(), CanonError> {
        let mut values =
            serde_json::Deserializer::from_str(&self.text[self.at..]).into_iter::<IgnoredAny>();
        match values.next() {
            Some(Ok(_)) => {
                self.at += values.byte_offset();
                Ok(())
            }
            _ => Err(CanonError::Invalid),
        }
    }

    /// The attribute object at the cursor; see [`attribute`].
    fn attribute_object(&mut self) -> Result<(String, String), CanonError> {
        self.eat(b'{')?;
        // `tag` is `Some(None)` for a `t` that is not a string: a `t`
        // twice is found first.
        let (mut tag, mut value): (Option<Option<String>>, Option<String>) = (None, None);
        self.ws();
        if self.peek() == Some(b'}') {
            return Err(CanonError::NotAnAttribute);
        }
        loop {
            let key = self.member_key()?;
            match key.as_str() {
                "t" if tag.is_some() => return Err(CanonError::DuplicateKey),
                "v" if value.is_some() => return Err(CanonError::DuplicateKey),
                "t" if self.peek() == Some(b'"') => tag = Some(Some(self.string()?)),
                "t" => {
                    self.skip_value()?;
                    tag = Some(None);
                }
                "v" => {
                    let mut canonical = String::new();
                    self.value(&mut canonical, 1)?;
                    value = Some(canonical);
                }
                _ => self.skip_value()?,
            }
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.at += 1;
                    self.ws();
                }
                Some(b'}') => {
                    self.at += 1;
                    break;
                }
                _ => return Err(CanonError::Invalid),
            }
        }
        let tag = tag.flatten().ok_or(CanonError::NotAnAttribute)?;
        Ok((tag, value.unwrap_or_else(|| "null".to_owned())))
    }

    /// The attribute pair `[tag, v]` at the cursor; see [`attribute`].
    fn attribute_pair(&mut self) -> Result<(String, String), CanonError> {
        self.eat(b'[')?;
        self.ws();
        if self.peek() != Some(b'"') {
            return Err(CanonError::NotAnAttribute);
        }
        let tag = self.string()?;
        self.ws();
        if self.peek() != Some(b',') {
            return Err(CanonError::NotAnAttribute);
        }
        self.at += 1;
        self.ws();
        let mut value = String::new();
        self.value(&mut value, 1)?;
        self.ws();
        if self.peek() != Some(b']') {
            return Err(CanonError::NotAnAttribute);
        }
        self.at += 1;
        Ok((tag, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::Value as JsonValue;

    fn canon(json: &str) -> String {
        canonical(json).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    #[test]
    fn whitespace_is_removed_and_arrays_keep_their_order() {
        assert_eq!(canon(" [ 3 ,\t1,\r\n2 , [ ] , { } ] \n"), "[3,1,2,[],{}]");
        assert_eq!(canon("true"), "true");
        assert_eq!(canon(" false"), "false");
        assert_eq!(canon("null "), "null");
    }

    #[test]
    fn object_keys_are_sorted_by_the_bytes_of_the_decoded_key() {
        assert_eq!(canon(r#"{"b":1,"a":2,"B":3}"#), r#"{"B":3,"a":2,"b":1}"#);
        // `\u0062` is `b`, and `é` (0xC3 0xA9) sorts after ASCII.
        assert_eq!(
            canon(r#"{"é":1,"\u0062":2,"a":{"z":[],"y":null}}"#),
            r#"{"a":{"y":null,"z":[]},"b":2,"é":1}"#
        );
        assert_eq!(canon(r#"{"":0,"\u0000":1}"#), r#"{"":0,"\u0000":1}"#);
    }

    #[test]
    fn duplicate_keys_have_no_canonical_form() {
        for json in [
            r#"{"a":1,"a":1}"#,
            r#"{"a":1,"b":2,"a":3}"#,
            r#"{"a":1,"\u0061":2}"#,
            r#"[{"x":{"k":1,"k":2}}]"#,
        ] {
            assert_eq!(canonical(json), Err(CanonError::DuplicateKey), "{json}");
        }
    }

    #[test]
    fn strings_are_decoded_and_re_encoded() {
        assert_eq!(canon(r#""\u00e9""#), r#""é""#);
        assert_eq!(canon(r#""\/""#), r#""/""#);
        assert_eq!(canon(r#""\ud83d\ude00""#), r#""😀""#);
        assert_eq!(canon(r#""\u0001\t\n\"\\""#), r#""\u0001\t\n\"\\""#);
        assert_eq!(canon(r#""\u000A""#), r#""\n""#);
        assert_eq!(canon(r#""é😀""#), r#""é😀""#);
    }

    #[test]
    fn integers_keep_their_exact_digits() {
        for (json, want) in [
            ("0", "0"),
            ("-0", "0"),
            ("7", "7"),
            ("-12", "-12"),
            (
                "340282366920938463463374607431768211455",
                "340282366920938463463374607431768211455",
            ),
            (
                "-170141183460469231731687303715884105728",
                "-170141183460469231731687303715884105728",
            ),
            (
                "123456789012345678901234567890123",
                "123456789012345678901234567890123",
            ),
        ] {
            assert_eq!(canon(json), want, "{json}");
        }
    }

    #[test]
    fn other_numbers_are_the_display_of_the_nearest_f64() {
        for (json, want) in [
            ("1.0", "1"),
            ("1e0", "1"),
            ("1E2", "100"),
            ("1.5e+3", "1500"),
            ("-2.5E-1", "-0.25"),
            ("0.1", "0.1"),
            ("0.30000000000000004", "0.30000000000000004"),
            ("1e-7", "0.0000001"),
            ("1e21", "1000000000000000000000"),
            ("-0.0", "0"),
            ("0e10", "0"),
            ("-0E-3", "0"),
            ("1e-400", "0"),
            // Beyond f64's precision: the nearest f64, not the digits.
            ("12345678901234567890.0", "12345678901234567000"),
        ] {
            assert_eq!(canon(json), want, "{json}");
        }
        assert_eq!(canonical("1e400"), Err(CanonError::OutOfRange));
        assert_eq!(canonical("-1.5e309"), Err(CanonError::OutOfRange));
    }

    /// serde_json reads an integer too wide for 64 bits as an `f64`, so it
    /// rejects one beyond the range of `f64`, as it does `1e400`.
    #[test]
    fn serde_json_rejects_integers_beyond_the_range_of_f64() {
        let huge = format!("1{}", "0".repeat(400));
        assert!(serde_json::from_str::<JsonValue>(&huge).is_err());
        assert!(serde_json::from_str::<f64>(&huge).is_err());
        assert!(serde_json::from_str::<JsonValue>("1e400").is_err());
        let wide = format!("1{}", "0".repeat(300));
        assert!(serde_json::from_str::<JsonValue>(&wide).is_ok());
    }

    #[test]
    fn integers_beyond_the_range_of_f64_have_no_canonical_form() {
        let huge = format!("1{}", "0".repeat(400));
        assert_eq!(canonical(&huge), Err(CanonError::OutOfRange));
        assert_eq!(canonical(&format!("-{huge}")), Err(CanonError::OutOfRange));
        assert_eq!(canonical(&format!("[{huge}]")), Err(CanonError::OutOfRange));
        // Within range: still the exact digits, not the nearest f64.
        let wide = format!("1{}1", "0".repeat(300));
        assert_eq!(canon(&wide), wide);
        // `f64::MAX` written out is the widest integer in range.
        let max = f64::MAX.to_string();
        assert_eq!(max.len(), 309);
        assert_eq!(canon(&max), max);
        assert_eq!(canonical(&format!("{max}0")), Err(CanonError::OutOfRange));
    }

    #[test]
    fn invalid_json_has_no_canonical_form() {
        for json in [
            "",
            " ",
            "01",
            "-",
            "1.",
            ".5",
            "+1",
            "1e",
            "1e+",
            "--1",
            "1 2",
            "[1,]",
            "[,1]",
            "{\"a\"}",
            "{\"a\":1,}",
            "{a:1}",
            "{1:1}",
            "\"open",
            "\"bad \\x escape\"",
            "\"\\ud800\"",
            "\"tab\there\"",
            "tru",
            "nulll",
            "[",
            "]",
            "{",
            "NaN",
            "Infinity",
            "[1]x",
        ] {
            assert_eq!(canonical(json), Err(CanonError::Invalid), "{json:?}");
        }
    }

    #[test]
    fn nesting_is_limited_to_128() {
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert_eq!(canon(&deep(128)), deep(128));
        assert_eq!(canonical(&deep(129)), Err(CanonError::TooDeep));
        let objects = format!("{}1{}", r#"{"a":"#.repeat(129), "}".repeat(129));
        assert_eq!(canonical(&objects), Err(CanonError::TooDeep));
    }

    #[test]
    fn the_probe_has_the_documented_canonical_form() {
        assert_eq!(
            probe(),
            concat!(
                r#"[1,0,0,100,0.00000015,0.1,-2500,123456789012345678901234567890,"#,
                r#"1000000000000000000000,"é\"\\\n\u0001😀/","#,
                r#"{" ":[],"a":{},"b":[true,false,null]}]"#,
            )
        );
    }

    #[test]
    fn attribute_gives_the_tag_and_the_canonical_v() {
        let ok = |json: &str| attribute(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        let pair = |t: &str, v: &str| (t.to_owned(), v.to_owned());
        assert_eq!(ok(r#"{"t":"Isrc","v":"US1"}"#), pair("Isrc", r#""US1""#));
        assert_eq!(ok(r#" { "v" : 1.0 , "t" : "Score" } "#), pair("Score", "1"));
        assert_eq!(ok(r#"{"t":"Flag"}"#), pair("Flag", "null"));
        assert_eq!(ok(r#"{"t":"Flag","v":null}"#), pair("Flag", "null"));
        assert_eq!(
            ok(r#"{"t":"M\u00e9","v":{"b":1,"a":2}}"#),
            pair("Mé", r#"{"a":2,"b":1}"#)
        );
        assert_eq!(ok(r#"["Score", 7]"#), pair("Score", "7"));
        assert_eq!(ok(r#"["Pair",[1,2]]"#), pair("Pair", "[1,2]"));
    }

    /// As serde's adjacently tagged enums do, keys besides `t` and `v` are
    /// ignored: their values need only be JSON, as serde's `IgnoredAny`
    /// reads it (no duplicate key or number range check).
    #[test]
    fn attribute_ignores_keys_besides_t_and_v() {
        let ok = |json: &str| attribute(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        let pair = |t: &str, v: &str| (t.to_owned(), v.to_owned());
        assert_eq!(ok(r#"{"t":"X","v":1,"extra":2}"#), pair("X", "1"));
        assert_eq!(
            ok(r#"{"by":"tool","v":{"b":1,"a":2},"t":"X"}"#),
            pair("X", r#"{"a":2,"b":1}"#)
        );
        assert_eq!(ok(r#"{"t":"X","t2":"Y"}"#), pair("X", "null"));
        assert_eq!(
            ok(r#"{"t":"X","v":1,"x":{"a":1,"a":2},"n":1e999,"m":[[{}]],"x":0}"#),
            pair("X", "1")
        );
        let deep = format!(
            r#"{{"t":"X","v":1,"deep":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(ok(&deep), pair("X", "1"));
    }

    #[test]
    fn attribute_rejects_other_shapes() {
        for (json, error) in [
            (r#"{"t":"X","v":1,"extra":}"#, CanonError::Invalid),
            (r#"{"t":"X","v":1,"extra":[1,]}"#, CanonError::Invalid),
            (r#"{"t":"X","v":1,"extra":"\x"}"#, CanonError::Invalid),
            (r#"{"v":1,"w":2}"#, CanonError::NotAnAttribute),
            (r#"{"v":1}"#, CanonError::NotAnAttribute),
            (r#"{}"#, CanonError::NotAnAttribute),
            (r#"{"t":5,"v":1}"#, CanonError::NotAnAttribute),
            (r#"{"v":1,"t":null}"#, CanonError::NotAnAttribute),
            // `t` twice is found before its type is looked at.
            (r#"{"t":5,"t":"X"}"#, CanonError::DuplicateKey),
            (r#"{"t":"X","t":5}"#, CanonError::DuplicateKey),
            (r#"{"t":"X","t":"Y"}"#, CanonError::DuplicateKey),
            (r#"{"t":"X","v":1,"v":2}"#, CanonError::DuplicateKey),
            (r#"{"t":"X","v":{"a":1,"a":2}}"#, CanonError::DuplicateKey),
            (r#"{"t":"X","v":1e999}"#, CanonError::OutOfRange),
            (r#"["X"]"#, CanonError::NotAnAttribute),
            (r#"["X",1,2]"#, CanonError::NotAnAttribute),
            (r#"[1,2]"#, CanonError::NotAnAttribute),
            (r#"[]"#, CanonError::NotAnAttribute),
            (r#""X""#, CanonError::NotAnAttribute),
            ("5", CanonError::NotAnAttribute),
            (r#"{"t":"X","v":1"#, CanonError::Invalid),
            (r#"{"t":"X"} x"#, CanonError::Invalid),
            ("", CanonError::Invalid),
            ("junk", CanonError::Invalid),
        ] {
            assert_eq!(attribute(json), Err(error), "{json}");
        }
    }

    // ------------------------------------------------------------------
    // Property tests
    // ------------------------------------------------------------------

    /// A JSON value to render in several ways.
    #[derive(Debug, Clone)]
    enum Json {
        Null,
        Bool(bool),
        Int(i64),
        Big(u128),
        Float(f64),
        Str(String),
        Arr(Vec<Json>),
        /// Keys are distinct.
        Obj(Vec<(String, Json)>),
    }

    /// `s` with every character but ASCII letters, digits and spaces as
    /// `\u` escapes, and `/` as `\/`.
    fn escape_all(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            if c.is_ascii_alphanumeric() || c == ' ' {
                out.push(c);
            } else if c == '/' {
                out.push_str("\\/");
            } else {
                let mut units = [0; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
        out.push('"');
        out
    }

    impl Json {
        /// As serde_json would write it: compact, keys in their order.
        fn compact(&self) -> String {
            match self {
                Json::Null => "null".to_owned(),
                Json::Bool(b) => b.to_string(),
                Json::Int(n) => n.to_string(),
                Json::Big(n) => n.to_string(),
                Json::Float(f) => format!("{f:?}"),
                Json::Str(s) => serde_json::to_string(s).unwrap(),
                Json::Arr(items) => {
                    let items: Vec<String> = items.iter().map(Json::compact).collect();
                    format!("[{}]", items.join(","))
                }
                Json::Obj(members) => {
                    let members: Vec<String> = members
                        .iter()
                        .map(|(k, v)| {
                            format!("{}:{}", serde_json::to_string(k).unwrap(), v.compact())
                        })
                        .collect();
                    format!("{{{}}}", members.join(","))
                }
            }
        }

        /// The same value written differently: whitespace everywhere, keys
        /// reversed, strings fully escaped, small integers as `n.0e0` and
        /// floats in exponent form.
        fn restyled(&self) -> String {
            const WS: &str = " \n\t\r ";
            match self {
                Json::Int(n) if n.unsigned_abs() < 1 << 53 => format!("{n}.0e0"),
                Json::Float(f) => format!("{f:e}"),
                Json::Str(s) => escape_all(s),
                Json::Arr(items) => {
                    let items: Vec<String> = items.iter().map(Json::restyled).collect();
                    format!("[{WS}{}{WS}]", items.join(&format!("{WS},{WS}")))
                }
                Json::Obj(members) => {
                    let members: Vec<String> = members
                        .iter()
                        .rev()
                        .map(|(k, v)| format!("{}{WS}:{WS}{}", escape_all(k), v.restyled()))
                        .collect();
                    format!("{{{WS}{}{WS}}}", members.join(&format!("{WS},{WS}")))
                }
                other => other.compact(),
            }
        }
    }

    fn key() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "a", "b", "aa", "A", "", "é", "\"", "\n", "😀", "a/b", "\u{1}",
        ])
        .prop_map(str::to_owned)
    }

    fn tree(leaf: BoxedStrategy<Json>) -> impl Strategy<Value = Json> {
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Json::Arr),
                prop::collection::btree_map(key(), inner, 0..4)
                    .prop_map(|m| Json::Obj(m.into_iter().collect())),
            ]
        })
    }

    fn any_json() -> impl Strategy<Value = Json> {
        let leaf = prop_oneof![
            Just(Json::Null),
            any::<bool>().prop_map(Json::Bool),
            any::<i64>().prop_map(Json::Int),
            any::<u128>().prop_map(Json::Big),
            any::<f64>()
                .prop_filter("finite", |f| f.is_finite())
                .prop_map(Json::Float),
            "[a-zé\"\\\\/\n\u{1}😀 ]{0,6}".prop_map(Json::Str),
        ];
        tree(leaf.boxed())
    }

    /// Small integers, strings, booleans and null, nested.
    fn small_json() -> impl Strategy<Value = Json> {
        let leaf = prop_oneof![
            Just(Json::Null),
            any::<bool>().prop_map(Json::Bool),
            (-2..3i64).prop_map(Json::Int),
            prop::sample::select(vec!["", "x", "é", "\"", "\n"])
                .prop_map(|s| Json::Str(s.to_owned())),
        ];
        tree(leaf.boxed())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn canonical_output_is_json_and_idempotent(json in any_json()) {
            for text in [json.compact(), json.restyled()] {
                let once = canon(&text);
                prop_assert!(serde_json::from_str::<JsonValue>(&once).is_ok(), "{}", once);
                prop_assert_eq!(canon(&once), once.clone(), "{}", text);
            }
        }

        #[test]
        fn canonical_output_ignores_key_order_whitespace_and_escapes(json in any_json()) {
            prop_assert_eq!(canon(&json.compact()), canon(&json.restyled()));
        }

        #[test]
        fn integers_wider_than_64_bits_that_collide_as_f64_stay_distinct(
            n in (u128::from(u64::MAX) + 1)..u128::MAX,
        ) {
            let (a, b) = (n.to_string(), (n + 1).to_string());
            prop_assert_eq!(canon(&a), a.clone());
            prop_assert_ne!(canon(&a), canon(&b));
            // serde_json::Value cannot tell most of them apart.
            if n as f64 == (n + 1) as f64 {
                prop_assert_eq!(
                    serde_json::from_str::<JsonValue>(&a).unwrap(),
                    serde_json::from_str::<JsonValue>(&b).unwrap()
                );
            }
        }

        /// For small integers, strings and objects, canonical equality is
        /// `serde_json::Value` equality, and the canonical form is what
        /// serde_json writes for the `Value` (whose map sorts its keys).
        #[test]
        fn canonical_equality_agrees_with_value_equality_on_small_payloads(
            a in small_json(),
            b in small_json(),
            restyle in any::<bool>(),
        ) {
            let value = |json: &Json| serde_json::from_str::<JsonValue>(&json.compact()).unwrap();
            let (va, vb) = (value(&a), value(&b));
            prop_assert_eq!(canon(&a.compact()), serde_json::to_string(&va).unwrap());
            let b_text = if restyle { b.restyled() } else { b.compact() };
            prop_assert_eq!(canon(&a.compact()) == canon(&b_text), va == vb);
            prop_assert_eq!(canon(&a.compact()), canon(&a.restyled()));
        }
    }
}

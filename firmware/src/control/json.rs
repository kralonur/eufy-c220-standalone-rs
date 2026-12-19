//! The strict flat-object JSON reader the control bodies are parsed with.

/// A top-level value of a flat JSON control body. Numbers keep their source text so
/// each field decides what it accepts; nested objects and arrays are not used by any
/// control route and are rejected.
#[derive(Debug, PartialEq)]
enum JsonValue {
    String(String),
    Number(String),
    Literal,
}

/// Parse a flat JSON object strictly: every key is matched as a key, never as text
/// inside a value, and trailing data or duplicate keys are rejected.
fn parse_json_object(body: &[u8]) -> Result<Vec<(String, JsonValue)>, String> {
    let text = std::str::from_utf8(body).map_err(|_| "JSON body is not UTF-8".to_string())?;
    let mut reader = JsonReader {
        bytes: text.as_bytes(),
        index: 0,
    };
    let invalid = || "JSON body must be a flat object".to_string();
    let mut fields: Vec<(String, JsonValue)> = Vec::new();
    reader.skip_whitespace();
    if !reader.eat(b'{') {
        return Err(invalid());
    }
    reader.skip_whitespace();
    if !reader.eat(b'}') {
        loop {
            reader.skip_whitespace();
            let key = reader.string().ok_or_else(invalid)?;
            reader.skip_whitespace();
            if !reader.eat(b':') {
                return Err(invalid());
            }
            reader.skip_whitespace();
            let value = reader.value().ok_or_else(invalid)?;
            if fields.iter().any(|(existing, _)| *existing == key) {
                return Err(format!("JSON field {key} is repeated"));
            }
            fields.push((key, value));
            reader.skip_whitespace();
            if reader.eat(b'}') {
                break;
            }
            if !reader.eat(b',') {
                return Err(invalid());
            }
        }
    }
    reader.skip_whitespace();
    if reader.index != reader.bytes.len() {
        return Err(invalid());
    }
    Ok(fields)
}

struct JsonReader<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl JsonReader<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.index += 1;
        }
    }

    fn value(&mut self) -> Option<JsonValue> {
        match self.peek()? {
            b'"' => self.string().map(JsonValue::String),
            b'-' | b'0'..=b'9' => self.number().map(JsonValue::Number),
            _ => {
                for literal in [&b"true"[..], b"false", b"null"] {
                    if self.bytes[self.index..].starts_with(literal) {
                        self.index += literal.len();
                        return Some(JsonValue::Literal);
                    }
                }
                None
            }
        }
    }

    /// RFC 8259 number grammar; the text is returned unchanged.
    fn number(&mut self) -> Option<String> {
        let start = self.index;
        self.eat(b'-');
        if !self.eat(b'0') {
            if !matches!(self.peek(), Some(b'1'..=b'9')) {
                return None;
            }
            self.digits();
        }
        if self.eat(b'.') && self.digits() == 0 {
            return None;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.index += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if self.digits() == 0 {
                return None;
            }
        }
        // Only ASCII was consumed, so this slice is on character boundaries.
        Some(String::from_utf8_lossy(&self.bytes[start..self.index]).into_owned())
    }

    fn digits(&mut self) -> usize {
        let start = self.index;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.index += 1;
        }
        self.index - start
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat(b'"') {
            return None;
        }
        let mut decoded = Vec::new();
        loop {
            let byte = self.peek()?;
            self.index += 1;
            match byte {
                b'"' => return String::from_utf8(decoded).ok(),
                b'\\' => {
                    let escaped = self.peek()?;
                    self.index += 1;
                    let character = match escaped {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode_escape()?,
                        _ => return None,
                    };
                    let mut buffer = [0; 4];
                    decoded.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                }
                0x00..=0x1f => return None,
                _ => decoded.push(byte),
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.bytes.get(self.index..self.index + 4)?;
        let digits = std::str::from_utf8(digits).ok()?;
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        self.index += 4;
        u32::from_str_radix(digits, 16).ok()
    }

    /// Decode `XXXX` after `\u`, joining a surrogate pair when one follows.
    fn unicode_escape(&mut self) -> Option<char> {
        let first = self.hex4()?;
        let code = match first {
            0xD800..=0xDBFF => {
                if !(self.eat(b'\\') && self.eat(b'u')) {
                    return None;
                }
                let second = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    return None;
                }
                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
            }
            0xDC00..=0xDFFF => return None,
            code => code,
        };
        char::from_u32(code)
    }
}

fn find_json_field(body: &[u8], field: &str) -> Result<Option<JsonValue>, String> {
    Ok(parse_json_object(body)?
        .into_iter()
        .find(|(key, _)| key == field)
        .map(|(_, value)| value))
}

fn json_u32_value(field: &str, value: JsonValue) -> Result<u32, String> {
    match value {
        JsonValue::Number(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => text
            .parse::<u32>()
            .map_err(|_| format!("JSON field {field} is out of range")),
        _ => Err(format!("JSON field {field} must be an unsigned integer")),
    }
}

pub(super) fn parse_optional_json_u32_field(
    body: &[u8],
    field: &str,
    default: u32,
) -> Result<u32, String> {
    match find_json_field(body, field)? {
        Some(value) => json_u32_value(field, value),
        None => Ok(default),
    }
}

pub(super) fn parse_json_string_field(body: &[u8], field: &str) -> Result<String, String> {
    match find_json_field(body, field)? {
        Some(JsonValue::String(value)) if value.is_empty() => {
            Err(format!("JSON field {field} must not be empty"))
        }
        Some(JsonValue::String(value)) => Ok(value),
        Some(_) => Err(format!("JSON field {field} must be a string")),
        None => Err(format!("JSON field {field} is missing")),
    }
}

pub(super) fn parse_json_u32_field(body: &[u8], field: &str) -> Result<u32, String> {
    match find_json_field(body, field)? {
        Some(value) => json_u32_value(field, value),
        None => Err(format!("JSON field {field} is missing")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bounded_numeric_control_fields() {
        assert_eq!(parse_json_u32_field(br#"{"volume":42}"#, "volume"), Ok(42));
        assert!(parse_json_u32_field(br#"{"volume":101}"#, "volume").is_ok());
        assert!(parse_json_u32_field(br#"{"volume":-1}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{"volume":4294967296}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{"volume":42.5}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{"volume":1e2}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{"volume":"42"}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{"volume":042}"#, "volume").is_err());
        assert!(parse_json_u32_field(br#"{}"#, "volume").is_err());
    }

    #[test]
    fn every_prefix_of_a_json_body_parses_without_panicking() {
        let body = r#"{ "direction" : "l\u00e9ft\ud83d\ude00\"", "speed": -12.5e+3, "x": [true] }"#
            .as_bytes();
        for end in 0..=body.len() {
            let _ = parse_json_string_field(&body[..end], "direction");
            let _ = parse_optional_json_u32_field(&body[..end], "speed", 5);
        }
    }

    #[test]
    fn json_fields_are_matched_as_keys_not_text() {
        let body = br#"{"direction":"speed","speed":3}"#;
        assert_eq!(
            parse_json_string_field(body, "direction").as_deref(),
            Ok("speed")
        );
        assert_eq!(parse_optional_json_u32_field(body, "speed", 5), Ok(3));
        // A key name inside another value must not count as the key.
        let body = br#"{"direction":"left","note":"\"speed\":9"}"#;
        assert_eq!(parse_optional_json_u32_field(body, "speed", 5), Ok(5));
        assert_eq!(
            parse_json_string_field(br#"{"x":"direction"}"#, "direction"),
            Err("JSON field direction is missing".to_string())
        );
    }

    #[test]
    fn json_strings_decode_escapes() {
        let body = br#"{ "direction" : "l\u0065ft\"\\\ud83d\ude00" }"#;
        assert_eq!(
            parse_json_string_field(body, "direction").as_deref(),
            Ok("left\"\\\u{1F600}")
        );
        assert!(parse_json_string_field(br#"{"direction":""}"#, "direction").is_err());
        assert!(parse_json_string_field(br#"{"direction":3}"#, "direction").is_err());
        assert!(parse_json_string_field(br#"{"direction":"\x"}"#, "direction").is_err());
        assert!(parse_json_string_field(br#"{"direction":"\ud83d"}"#, "direction").is_err());
        assert!(parse_json_string_field(b"{\"direction\":\"a\nb\"}", "direction").is_err());
    }

    #[test]
    fn malformed_json_bodies_are_rejected() {
        for body in [
            &b""[..],
            b"   ",
            b"[]",
            br#"{"speed":3"#,
            br#"{"speed":3,}"#,
            br#"{"speed" 3}"#,
            br#"{"speed":3} x"#,
            br#"{"speed":3,"speed":4}"#,
            br#"{"speed":{"a":1}}"#,
            br#"{"speed":[1]}"#,
            br#"{speed:3}"#,
            b"{\"speed\":\xff}",
        ] {
            assert!(
                parse_optional_json_u32_field(body, "speed", 5).is_err(),
                "accepted {:?}",
                String::from_utf8_lossy(body)
            );
        }
        assert_eq!(
            parse_optional_json_u32_field(br#"{"on":true,"x":null,"y":-1.5e3}"#, "speed", 5),
            Ok(5)
        );
    }
}

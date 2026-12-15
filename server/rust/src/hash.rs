//! Compositional hashing and normalization for patch-based sync, plus chat
//! delta-sync fingerprints. Ports utils.cjs calculateHash / normalizeJSON and
//! chatFingerprint.cjs. Numbers and UTF-16 code units follow JS semantics.

use serde_json::Value;

const PRIME_MULTIPLIER: u32 = 31;
const SEED_OBJECT: u32 = 17;
const SEED_ARRAY: u32 = 19;
const SEED_STRING: u32 = 23;
const SEED_NUMBER: u32 = 29;
const SEED_BOOLEAN: u32 = 31;
const SEED_NULL: u32 = 37;

pub fn calculate_hash(node: &Value) -> u32 {
    match node {
        Value::Null => SEED_NULL,
        Value::Bool(b) => SEED_BOOLEAN.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if (-2_147_483_648..=2_147_483_647).contains(&i) {
                    return SEED_NUMBER.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(i as u32);
                }
            } else if let Some(u) = n.as_u64() {
                if u <= 2_147_483_647 {
                    return SEED_NUMBER.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(u as u32);
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && (-2_147_483_648.0..=2_147_483_647.0).contains(&f)
                {
                    return SEED_NUMBER.wrapping_mul(PRIME_MULTIPLIER).wrapping_add((f as i32) as u32);
                }
            }
            let s = js_number_to_string(n.as_f64().unwrap_or(0.0));
            let num_hash = fnv1a_u16(&s);
            SEED_NUMBER.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(num_hash)
        }
        Value::String(s) => {
            let str_hash = fnv1a_u16(s);
            SEED_STRING.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(str_hash)
        }
        Value::Array(items) => {
            let mut h = SEED_ARRAY;
            for item in items {
                h = h.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(calculate_hash(item));
            }
            h
        }
        node if as_bin_array(node).is_some() => {
            let arr = as_bin_array(node).unwrap();
            // A Buffer is an object whose enumerable keys are its indices.
            let mut h = SEED_OBJECT;
            for (i, item) in arr.iter().enumerate() {
                let byte_val = item.as_u64().unwrap_or(0) as u8;
                h = h.wrapping_add(
                    calculate_hash_key(&i.to_string())
                        .wrapping_mul(PRIME_MULTIPLIER)
                        .wrapping_add(SEED_NUMBER.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(byte_val as u32)),
                );
            }
            h
        }
        Value::Object(map) => {
            let mut h = SEED_OBJECT;
            for (k, v) in map {
                h = h.wrapping_add(
                    calculate_hash_key(k).wrapping_mul(PRIME_MULTIPLIER).wrapping_add(calculate_hash(v)),
                );
            }
            h
        }
    }
}

// calculateHash(key) — keys arrive as JS strings.
fn calculate_hash_key(k: &str) -> u32 {
    SEED_STRING.wrapping_mul(PRIME_MULTIPLIER).wrapping_add(fnv1a_u16(k))
}

// FNV-1a over UTF-16 code units (JS charCodeAt).
fn fnv1a_u16(s: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for unit in s.encode_utf16() {
        h = (h ^ u32::from(unit)).wrapping_mul(16777619);
    }
    h
}

/// JS `String(number)`: integers plain, else shortest round-trip with
/// exponential notation outside [1e-6, 1e21).
pub fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if n.fract() == 0.0 && n.abs() < 9.007199254740992e15 {
        return format!("{}", n as i64);
    }
    // Shortest mantissa digits + decimal exponent (Ryu-style, via Debug).
    let buf = format!("{n:e}"); // e.g. "1.5e7", "1e-7", "-2.5e21"
    // Normalize into JS form: mantissa (with optional .frac) e<exp>.
    let (mantissa, exp) = if let Some((m, e)) = buf.split_once('e') {
        let exp: i32 = e.parse().unwrap();
        let mantissa = m.trim_end_matches(".0").to_string();
        (mantissa, exp)
    } else {
        (buf.trim_end_matches(".0").to_string(), 0)
    };
    let digits: String = mantissa.chars().filter(|c| *c != '-' && *c != '.').collect();
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    let neg_exp = exp < 0;
    if neg_exp && exp >= -6 {
        // 0.000ddd
        let zeros = "0".repeat((-exp - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    } else if !neg_exp && exp < 21 {
        // dddddd.ddd or dddddd
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            format!("{sign}{digits}{}", "0".repeat(int_len - digits.len()))
        } else {
            format!("{sign}{}.{}", &digits[..int_len], &digits[int_len..])
        }
    } else {
        let dot = if digits.len() > 1 { "." } else { "" };
        format!(
            "{sign}{d0}{dot}{rest}e{esign}{abs_exp}",
            d0 = &digits[..1],
            rest = &digits[1..],
            esign = if exp < 0 { '-' } else { '+' },
            abs_exp = exp.abs()
        )
    }
}

/// JSON.stringify-equivalent rendering used by the chat fingerprints.
pub fn canon(v: &Value) -> String {
    let mut out = String::new();
    canon_into(v, &mut out);
    out
}

fn canon_into(v: &Value, out: &mut String) {
    use std::fmt::Write;
    match v {
        Value::Null => out.push_str("null"),
        Value::String(s) => out.push_str(&quote_json_string(s)),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.is_finite() {
                out.push_str(&json_number_to_string(n));
            } else {
                out.push_str("null");
            }
        }
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canon_into(item, out);
            }
            out.push(']');
        }
        node if as_bin_array(node).is_some() => {
            let arr = as_bin_array(node).unwrap();
            out.push_str("\"b:");
            for item in arr {
                let b = item.as_u64().unwrap_or(0) as u8;
                let _ = write!(out, "{b:02x}");
            }
            out.push('"');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            let mut first = true;
            for k in keys {
                let val = &map[k];
                if val.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&quote_json_string(k));
                out.push(':');
                canon_into(val, out);
            }
            out.push('}');
        }
    }
}

pub fn json_number_to_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    js_number_to_string(n.as_f64().unwrap())
}

fn quote_json_string(s: &str) -> String {
    // serde_json escapes the same set JSON.stringify uses (plus nothing more).
    serde_json::Value::String(s.to_string()).to_string()
}

pub fn hash64(str: &str) -> String {
    let len = str.encode_utf16().count();
    let h1_0: u32 = 0xdeadbeef ^ (len as u32);
    let h2_0: u32 = 0x41c6ce57 ^ (len as u32);
    let _ = h1_0;
    let _ = h2_0;
    let mut h1 = 0xdeadbeef ^ (len as u32);
    let mut h2 = 0x41c6ce57 ^ (len as u32);
    for ch in str.encode_utf16() {
        h1 = (h1 ^ u32::from(ch)).wrapping_mul(2654435761);
        h2 = (h2 ^ u32::from(ch)).wrapping_mul(1597334677);
    }
    let h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    let h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    format!("{:08x}{:08x}", h2, h1)
}

pub fn message_fingerprint(message: &Value) -> String {
    hash64(&canon(message))
}

pub fn prefix_fingerprint(fingerprints: &[String], count: usize) -> String {
    let joined: String = fingerprints.iter().take(count).map(|s| s.as_str()).collect();
    hash64(&format!("{count}|{joined}"))
}

/// JSON.stringify(value).length — JS uses the UTF-16 length.
pub fn bin_value(b: &[u8]) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("__bin".into(), Value::Array(b.iter().map(|x| Value::Number(serde_json::Number::from(*x as u64))).collect()));
    Value::Object(m)
}

pub fn as_bin_array(v: &Value) -> Option<&Vec<Value>> {
    let obj = v.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let arr = obj.get("__bin")?.as_array()?;
    arr.iter().all(|x| x.as_u64().is_some()).then_some(arr)
}

pub fn as_bin(v: &Value) -> Option<Vec<u8>> {
    let arr = as_bin_array(v)?;
    Some(arr.iter().map(|x| x.as_u64().unwrap_or(0) as u8).collect())
}

/// Integer read that accepts integral doubles: msgpackr writes big integers
/// as float64, and every archivedAt in the wild is one of those.
pub fn as_i64(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    let f = n.as_f64()?;
    if f.fract() == 0.0 && f.abs() < 9.007199254740992e15 {
        return Some(f as i64);
    }
    None
}

pub fn json_length(value: &Value) -> usize {
    value.to_string().encode_utf16().count()
}

/// normalizeJSON: drop undefined/null-valued object members and non-finite
/// numbers (serde_json carries nulls; the strip happens on write paths).
pub fn normalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), normalize_json(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize_json).collect()),
        Value::Number(n) if !n.as_f64().unwrap().is_finite() => Value::Null,
        other => other.clone(),
    }
}

/// Per-root-key hashes of a client-view database (server.cjs
/// databaseHashDiagnostics). Characters keyed by chaId or `#index`.
pub fn database_hash_diagnostics(database: &Value) -> (serde_json::Map<String, Value>, Value, Vec<String>) {
    let mut key_hashes = serde_json::Map::new();
    if let Value::Object(map) = database {
        for (k, v) in map {
            key_hashes.insert(k.clone(), Value::String(format!("{:x}", calculate_hash(v))));
        }
    }
    let mut character_hashes = serde_json::Map::new();
    let mut duplicate_char_ids = Vec::new();
    let characters = database.get("characters").and_then(|c| c.as_array());
    if let Some(chars) = characters {
        for (index, character) in chars.iter().enumerate() {
            let id = character
                .get("chaId")
                .and_then(|c| c.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("#{index}"));
            if character_hashes.contains_key(&id) {
                duplicate_char_ids.push(id);
                continue;
            }
            character_hashes.insert(id, Value::String(format!("{:x}", calculate_hash(character))));
        }
    }
    (key_hashes, Value::Object(character_hashes), duplicate_char_ids)
}

/// decodePointerSegment: ~1 → /, ~0 → ~ (left-to-right, single pass, UTF-8 safe).
pub fn decode_pointer_segment(segment: &str) -> String {
    if !segment.contains('~') {
        return segment.to_string();
    }
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.peek().copied() {
                Some('1') => {
                    chars.next();
                    out.push('/');
                    continue;
                }
                Some('0') => {
                    chars.next();
                    out.push('~');
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

/// collectTouchedTopLevelKeys of a patch array (path/from pointers).
pub fn collect_touched_top_level_keys(patch: &Value) -> (Vec<String>, bool) {
    let mut keys: Vec<String> = Vec::new();
    let mut touches_root = false;
    if let Some(ops) = patch.as_array() {
        for op in ops {
            for field in ["path", "from"] {
                let Some(pointer) = op.get(field).and_then(|p| p.as_str()) else { continue };
                if pointer.is_empty() || !pointer.starts_with('/') {
                    touches_root = true;
                    continue;
                }
                let rest = &pointer[1..];
                let raw_segment = match rest.find('/') {
                    Some(next) => &rest[..next],
                    None => rest,
                };
                let decoded = decode_pointer_segment(raw_segment);
                if !keys.contains(&decoded) {
                    keys.push(decoded);
                }
            }
        }
    }
    (keys, touches_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_matches_js_shapes() {
        // null/bool/number seeds.
        assert_eq!(calculate_hash(&Value::Null), 37);
        assert_eq!(calculate_hash(&Value::Bool(true)), 31 * 31 + 1);
        // Integer numbers.
        assert_eq!(calculate_hash(&serde_json::json!(5)), 29 * 31 + 5);
        // Strings: FNV-1a over utf16.
        let h = calculate_hash(&Value::String("a".into()));
        assert_eq!(h, 23 * 31 + (2166136261u32 ^ 97).wrapping_mul(16777619));
    }

    #[test]
    fn canon_sorts_and_drops() {
        let v = serde_json::json!({ "b": 1, "a": null, "c": [true] });
        assert_eq!(canon(&v), "{\"b\":1,\"c\":[true]}");
    }

    #[test]
    fn hash64_stable() {
        // xkcd reference: same algorithm shape as chatFingerprint.cjs.
        assert_eq!(hash64("").len(), 16);
    }

    #[test]
    fn js_numbers() {
        assert_eq!(js_number_to_string(0.5), "0.5");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(1.5e25), "1.5e+25");
        assert_eq!(js_number_to_string(1e-7), "1e-7");
        assert_eq!(js_number_to_string(1234.5), "1234.5");
        assert_eq!(js_number_to_string(-3.0), "-3");
        // Integral floats hash identically to integer JSON values.
        assert_eq!(calculate_hash(&serde_json::json!(42.0)), calculate_hash(&serde_json::json!(42)));
        assert_eq!(decode_pointer_segment("한글~1키~0값"), "한글/키~값");
    }
}
//! msgpackr-compatible encode/decode over serde_json::Value.
//!
//! The Node backend uses msgpackr with `useRecords: false`, so every map is a
//! plain map with string keys and buffers are standard `bin` types. Numbers
//! are encoded with the smallest integer form and floats as float64; the
//! client's Unpackr (`int64AsType: 'number'`) reads any of these.

use serde_json::Value;

const MAX_MSGPACK_DEPTH: usize = 128;

pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(estimate(v));
    write_value(&mut out, v);
    out
}

fn estimate(v: &Value) -> usize {
    estimate_inner(v, 0)
}

fn estimate_inner(v: &Value, depth: usize) -> usize {
    if depth > 64 {
        return 8;
    }
    match v {
        Value::Null | Value::Bool(_) => 1,
        Value::Number(_) => 9,
        Value::String(s) => 5 + s.len(),
        Value::Array(a) => 5 + a.iter().map(|x| estimate_inner(x, depth + 1)).sum::<usize>(),
        node if crate::hash::as_bin_array(node).is_some() => {
            5 + crate::hash::as_bin_array(node).map(|a| a.len()).unwrap_or(0)
        }
        Value::Object(m) => {
            5 + m
                .iter()
                .map(|(k, val)| 5 + k.len() + estimate_inner(val, depth + 1))
                .sum::<usize>()
        }
    }
}

fn write_uint(out: &mut Vec<u8>, n: u64) {
    if n < 0x80 {
        out.push(n as u8);
    } else if n <= u8::MAX as u64 {
        out.push(0xcc);
        out.push(n as u8);
    } else if n <= u16::MAX as u64 {
        out.push(0xcd);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= u32::MAX as u64 {
        out.push(0xce);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn write_int(out: &mut Vec<u8>, n: i64) {
    if n >= 0 {
        write_uint(out, n as u64);
    } else if n >= -32 {
        out.push((n as i16 + 0x100) as u8);
    } else if n >= i8::MIN as i64 {
        out.push(0xd0);
        out.push(n as i8 as u8);
    } else if n >= i16::MIN as i64 {
        out.push(0xd1);
        out.extend_from_slice(&(n as i16).to_be_bytes());
    } else if n >= i32::MIN as i64 {
        out.push(0xd2);
        out.extend_from_slice(&(n as i32).to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn write_f64(out: &mut Vec<u8>, n: f64) {
    out.push(0xcb);
    out.extend_from_slice(&n.to_be_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    let len = s.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if len <= u8::MAX as usize {
        out.push(0xd9);
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(s.as_bytes());
}

fn write_bin(out: &mut Vec<u8>, b: &[u8]) {
    let len = b.len();
    if len <= u8::MAX as usize {
        out.push(0xc4);
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0xc5);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xc6);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(b);
}

fn write_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(0xc0),
        Value::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                write_int(out, i);
            } else if let Some(u) = n.as_u64() {
                write_uint(out, u);
            } else {
                let f = n.as_f64().unwrap();
                // Integral doubles ride as integers (same as msgpackr).
                if f.fract() == 0.0 && f.abs() < 9.007199254740992e15 {
                    write_int(out, f as i64);
                } else {
                    write_f64(out, f);
                }
            }
        }
        Value::String(s) => write_str(out, s),
        Value::Array(a) => {
            if a.len() < 16 {
                out.push(0x90 | a.len() as u8);
            } else if a.len() <= u16::MAX as usize {
                out.push(0xdc);
                out.extend_from_slice(&(a.len() as u16).to_be_bytes());
            } else {
                out.push(0xdd);
                out.extend_from_slice(&(a.len() as u32).to_be_bytes());
            }
            for item in a {
                write_value(out, item);
            }
        }
        node if crate::hash::as_bin_array(node).is_some() => {
            let arr = crate::hash::as_bin_array(node).unwrap();
            let b: Vec<u8> = arr.iter().map(|x| x.as_u64().unwrap_or(0) as u8).collect();
            write_bin(out, &b)
        }
        Value::Object(m) => {
            let len = m.len();
            if len < 16 {
                out.push(0x80 | len as u8);
            } else if len <= u16::MAX as usize {
                out.push(0xde);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xdf);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            for (k, val) in m {
                write_str(out, k);
                write_value(out, val);
            }
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
    fn u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
    fn bytes(&mut self, n: usize) -> Option<u64> {
        let s = self.take(n)?;
        let mut v = 0u64;
        for b in s {
            v = (v << 8) | *b as u64;
        }
        Some(v)
    }
}

fn read_str(r: &mut Reader, len: usize) -> Option<Value> {
    let s = r.take(len)?;
    let text = match std::str::from_utf8(s) {
        Ok(valid) => valid.to_string(),
        Err(_) => String::from_utf8_lossy(s).into_owned(),
    };
    Some(Value::String(text))
}

fn float_to_value(f: f64) -> Value {
    if !f.is_finite() {
        return Value::Null;
    }
    if f.fract() == 0.0 && f > -9_007_199_254_740_992.0 && f < 9_007_199_254_740_992.0 {
        return Value::Number(serde_json::Number::from(f as i64));
    }
    serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
}

fn read_value(r: &mut Reader, depth: usize) -> Option<Value> {
    if depth >= MAX_MSGPACK_DEPTH {
        return None;
    }
    let t = r.u8()?;
    match t {
        0xc0 => Some(Value::Null),
        0xc2 => Some(Value::Bool(false)),
        0xc3 => Some(Value::Bool(true)),
        0xc4..=0xc6 => {
            let len = match t {
                0xc4 => r.u8()? as usize,
                0xc5 => r.bytes(2)? as usize,
                _ => usize::try_from(r.bytes(4)?).ok()?,
            };
            let s = r.take(len)?;
            Some(crate::hash::bin_value(s))
        }
        0xca => Some(float_to_value(f32::from_be_bytes(read_arr::<4>(r)?) as f64)),
        0xcb => Some(float_to_value(f64::from_be_bytes(read_arr::<8>(r)?))),
        0xcc => Some(Value::Number(u64::from(r.u8()?).into())),
        0xcd => Some(Value::Number(r.bytes(2)?.into())),
        0xce => Some(Value::Number(r.bytes(4)?.into())),
        0xcf => Some(Value::Number(r.bytes(8)?.into())),
        0xd0 => Some(Value::Number(serde_json::Number::from(r.u8()? as i8 as i64))),
        0xd1 => {
            let b = read_arr::<2>(r)?;
            Some(Value::Number(serde_json::Number::from(i16::from_be_bytes([b[0], b[1]]) as i64)))
        }
        0xd2 => {
            let b = read_arr::<4>(r)?;
            Some(Value::Number(serde_json::Number::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64)))
        }
        0xd3 => {
            let b = read_arr::<8>(r)?;
            Some(Value::Number(serde_json::Number::from(i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))))
        }
        0xd4..=0xd8 => {
            // msgpackr fixext1/2/4/8/16 — opaque payloads: keep as binary.
            let n = match t { 0xd4 => 1, 0xd5 => 2, 0xd6 => 4, 0xd7 => 8, _ => 16 };
            r.u8()?; // ext type
            let s = r.take(n)?;
            Some(crate::hash::bin_value(s))
        }
        0xc7..=0xc9 => {
            let len = match t {
                0xc7 => r.u8()? as usize,
                0xc8 => r.bytes(2)? as usize,
                _ => usize::try_from(r.bytes(4)?).ok()?,
            };
            r.u8()?; // ext type
            let s = r.take(len)?;
            Some(crate::hash::bin_value(s))
        }
        0xd9 => {
            let len = r.u8()? as usize;
            read_str(r, len)
        }
        0xda => {
            let len = r.bytes(2)? as usize;
            read_str(r, len)
        }
        0xdb => {
            let len = usize::try_from(r.bytes(4)?).ok()?;
            read_str(r, len)
        }
        0xdc => {
            let len = r.bytes(2)? as usize;
            read_array(r, len, depth + 1)
        }
        0xdd => {
            let len = usize::try_from(r.bytes(4)?).ok()?;
            read_array(r, len, depth + 1)
        }
        0xde => {
            let len = r.bytes(2)? as usize;
            read_map(r, len, depth + 1)
        }
        0xdf => {
            let len = usize::try_from(r.bytes(4)?).ok()?;
            read_map(r, len, depth + 1)
        }
        t if (0xa0..=0xbf).contains(&t) => {
            let len = (t & 0x1f) as usize;
            read_str(r, len)
        }
        t if (0x90..=0x9f).contains(&t) => read_array(r, (t & 0x0f) as usize, depth + 1),
        t if (0x80..=0x8f).contains(&t) => read_map(r, (t & 0x0f) as usize, depth + 1),
        t if t <= 0x7f => Some(Value::Number(u64::from(t).into())),
        t if t >= 0xe0 => Some(Value::Number(i64::from(t as i8).into())),
        _ => None,
    }
}

fn read_array(r: &mut Reader, len: usize, depth: usize) -> Option<Value> {
    if len > r.remaining() {
        return None;
    }
    let mut out = Vec::with_capacity(len.min(4096));
    for _ in 0..len {
        out.push(read_value(r, depth)?);
    }
    Some(Value::Array(out))
}

fn read_map(r: &mut Reader, len: usize, depth: usize) -> Option<Value> {
    if len.saturating_mul(2) > r.remaining() {
        return None;
    }
    let mut out = serde_json::Map::with_capacity(len.min(4096));
    for _ in 0..len {
        let key = read_value(r, depth)?;
        let key = match key {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        let val = read_value(r, depth)?;
        out.insert(key, val);
    }
    Some(Value::Object(out))
}

fn read_arr<const N: usize>(r: &mut Reader) -> Option<[u8; N]> {
    let s = r.take(N)?;
    let mut arr = [0u8; N];
    arr.copy_from_slice(s);
    Some(arr)
}

pub fn decode(data: &[u8]) -> Option<Value> {
    let mut r = Reader { data, pos: 0 };
    let v = read_value(&mut r, 0)?;
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let v = serde_json::json!({
            "s": "hello",
            "n": 42,
            "neg": -7,
            "f": 0.5,
            "b": true,
            "nil": null,
            "arr": [1, 2, "three"],
            "big": 3000000000u64,
            "nested": { "a": [{ "b": [null, "x"] }] },
        });
        let enc = encode(&v);
        let dec = decode(&enc).unwrap();
        assert_eq!(dec, v);
    }

    #[test]
    fn binary_roundtrip() {
        let _v = serde_json::json!({ "x": [0u8, 255, 128] });
        // Build binary manually
        let enc = {
            let mut out = Vec::new();
            out.push(0x81);
            write_str(&mut out, "x");
            write_bin(&mut out, &[0, 255, 128]);
            out
        };
        let dec = decode(&enc).unwrap();
        assert_eq!(dec["x"], crate::hash::bin_value(&[0, 255, 128]));
        let enc2 = encode(&dec);
        assert_eq!(decode(&enc2).unwrap(), dec);
    }

    #[test]
    fn guards_non_finite_and_oversized_headers_and_depth() {
        // Non-finite float64 (NaN) decodes as Value::Null.
        let mut nan_bytes = vec![0xcb];
        nan_bytes.extend_from_slice(&f64::NAN.to_be_bytes());
        assert_eq!(decode(&nan_bytes), Some(Value::Null));

        // Malformed array header claiming 2^32 elements is rejected without OOM.
        assert_eq!(decode(&[0xdd, 0xff, 0xff, 0xff, 0xff]), None);

        // Excessively nested arrays stop cleanly at MAX_MSGPACK_DEPTH.
        let deep = vec![0x91; 200];
        assert_eq!(decode(&deep), None);
    }
}

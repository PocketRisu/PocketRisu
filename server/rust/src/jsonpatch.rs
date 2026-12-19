//! fast-json-patch `applyPatch` over serde_json::Value (RFC 6902).
//! Returns the new document plus the number of applied operations.

use serde_json::Value;

#[derive(Debug)]
pub struct PatchError {
    pub message: String,
    pub path: String,
}

impl PatchError {
    fn new(message: impl Into<String>, path: impl Into<String>) -> Self {
        Self { message: message.into(), path: path.into() }
    }
}

impl std::fmt::Display for PatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

pub fn apply_patch(document: Value, patch: &Value) -> Result<(Value, usize), PatchError> {
    let ops = patch.as_array().ok_or_else(|| PatchError::new("patch is not an array", ""))?;
    let mut doc = document;
    for (i, op) in ops.iter().enumerate() {
        apply_op(&mut doc, op, i).map_err(|e| PatchError::new(e.0, e.1))?;
    }
    Ok((doc, ops.len()))
}

fn op_str<'a>(op: &'a Value, field: &str) -> Option<&'a str> {
    op.get(field).and_then(|v| v.as_str())
}

fn validate_pointer(path: &str) -> Result<(), String> {
    if !path.is_empty() && !path.starts_with('/') {
        return Err("path must be empty or start with '/'".to_string());
    }
    Ok(())
}

fn parse_array_index(token: &str) -> Result<usize, String> {
    if token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_digit())
        || (token.len() > 1 && token.starts_with('0'))
    {
        return Err(format!("invalid array index: {token}"));
    }
    token.parse::<usize>().map_err(|_| format!("invalid array index: {token}"))
}

fn apply_op(doc: &mut Value, op: &Value, _index: usize) -> Result<(), (String, String)> {
    let kind = op_str(op, "op").ok_or_else(|| ("missing op".to_string(), String::new()))?;
    let path = op_str(op, "path").ok_or_else(|| ("missing path".to_string(), String::new()))?;
    validate_pointer(path).map_err(|m| (m, path.to_string()))?;
    match kind {
        "add" => {
            let value = op.get("value").cloned().ok_or_else(|| ("missing value".to_string(), path.to_string()))?;
            add_at(doc, path, value).map_err(|m| (m, path.to_string()))
        }
        "replace" => {
            let value = op.get("value").cloned().ok_or_else(|| ("missing value".to_string(), path.to_string()))?;
            replace_at(doc, path, value).map_err(|m| (m, path.to_string()))
        }
        "remove" => {
            remove_at(doc, path).map_err(|m| (m, path.to_string()))
        }
        "move" => {
            let from = op_str(op, "from").ok_or_else(|| ("missing from".to_string(), path.to_string()))?;
            validate_pointer(from).map_err(|m| (m, from.to_string()))?;
            let value = get_at(doc, from).cloned().ok_or_else(|| ("missing from path".to_string(), path.to_string()))?;
            remove_at(doc, from).map_err(|m| (m, path.to_string()))?;
            add_at(doc, path, value).map_err(|m| (m, path.to_string()))
        }
        "copy" => {
            let from = op_str(op, "from").ok_or_else(|| ("missing from".to_string(), path.to_string()))?;
            validate_pointer(from).map_err(|m| (m, from.to_string()))?;
            let value = get_at(doc, from).cloned().ok_or_else(|| ("missing from path".to_string(), path.to_string()))?;
            add_at(doc, path, value).map_err(|m| (m, path.to_string()))
        }
        "test" => {
            let value = op.get("value");
            let actual = get_at(doc, path);
            if actual != value {
                return Err((format!("test failed: {} != {}", actual.map_or("null".to_string(), |v| v.to_string()), value.map_or("null".to_string(), |v| v.to_string())), path.to_string()));
            }
            Ok(())
        }
        other => Err((format!("unknown op: {other}"), path.to_string())),
    }
}

fn split_tokens(path: &str) -> Vec<String> {
    if path.is_empty() {
        return Vec::new();
    }
    path.strip_prefix('/')
        .unwrap_or(path)
        .split('/')
        .map(crate::hash::decode_pointer_segment)
        .collect()
}

fn get_at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let tokens = split_tokens(path);
    let mut cur = doc;
    for token in &tokens {
        cur = match cur {
            Value::Array(items) => {
                let idx = parse_array_index(token).ok()?;
                items.get(idx)?
            }
            Value::Object(map) => map.get(token)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn add_at(doc: &mut Value, path: &str, value: Value) -> Result<(), String> {
    let tokens = split_tokens(path);
    if tokens.is_empty() {
        *doc = value;
        return Ok(());
    }
    add_in_parent(doc, &tokens, value)
}

fn add_in_parent(doc: &mut Value, tokens: &[String], value: Value) -> Result<(), String> {
    let (token, rest) = tokens.split_first().unwrap();
    if rest.is_empty() {
        // Insert into `doc` itself, at `token`.
        return match doc {
            Value::Array(items) if token == "-" => {
                items.push(value);
                Ok(())
            }
            Value::Array(items) => {
                let idx = parse_array_index(token)?;
                if idx > items.len() {
                    return Err(format!("array index out of range: {idx}"));
                }
                items.insert(idx, value);
                Ok(())
            }
            Value::Object(map) => {
                map.insert(token.clone(), value);
                Ok(())
            }
            _ => Err("cannot add into scalar".into()),
        };
    }
    // Descend one level (strict fast-json-patch `validateOperation = true`:
    // missing intermediate parents and out-of-range array indices are rejected).
    match doc {
        Value::Object(map) => {
            let Some(child) = map.get_mut(token) else {
                return Err(format!("object member does not exist: {token}"));
            };
            add_in_parent(child, rest, value)
        }
        Value::Array(items) => {
            let idx = parse_array_index(token)?;
            let Some(child) = items.get_mut(idx) else {
                return Err(format!("array index out of range: {idx}"));
            };
            add_in_parent(child, rest, value)
        }
        _ => Err(format!("cannot descend into {token}")),
    }
}

fn replace_at(doc: &mut Value, path: &str, value: Value) -> Result<(), String> {
    let tokens = split_tokens(path);
    if tokens.is_empty() {
        *doc = value;
        return Ok(());
    }
    // fast-json-patch: replace requires the target to exist.
    let (token, rest) = tokens.split_first().unwrap();
    let parent = child_mut(doc, token)?;
    if rest.is_empty() {
        *parent = value;
    } else {
        replace_in_parent(parent, rest, value)?;
    }
    Ok(())
}

fn replace_in_parent(parent: &mut Value, tokens: &[String], value: Value) -> Result<(), String> {
    let (token, rest) = tokens.split_first().unwrap();
    let child = child_mut(parent, token)?;
    if rest.is_empty() {
        *child = value;
    } else {
        replace_in_parent(child, rest, value)?;
    }
    Ok(())
}

fn remove_at(doc: &mut Value, path: &str) -> Result<(), String> {
    let tokens = split_tokens(path);
    let (token, rest) = tokens.split_first().ok_or_else(|| "cannot remove root".to_string())?;
    let taken = std::mem::replace(doc, Value::Null);
    *doc = remove_in(taken, token, rest)?;
    Ok(())
}

fn remove_in(node: Value, token: &str, rest: &[String]) -> Result<Value, String> {
    let mut node = node;
    if rest.is_empty() {
        match &mut node {
            Value::Array(items) => {
                if token == "-" {
                    return Err("invalid array index -".into());
                }
                let idx = parse_array_index(token)?;
                if idx >= items.len() {
                    return Err(format!("array index out of range: {idx}"));
                }
                items.remove(idx);
            }
            Value::Object(map) => {
                if map.remove(token).is_none() {
                    return Err(format!("object member does not exist: {token}"));
                }
            }
            _ => return Err("cannot remove from scalar".into()),
        }
    } else {
        let child = child_mut(&mut node, token)?;
        let taken = std::mem::replace(child, Value::Null);
        *child = remove_in(taken, &rest[0], &rest[1..])?;
    }
    Ok(node)
}

fn child_mut<'a>(node: &'a mut Value, token: &str) -> Result<&'a mut Value, String> {
    match node {
        Value::Array(items) => {
            if token == "-" {
                return Err("invalid array index -".into());
            }
            let idx = parse_array_index(token)?;
            items
                .get_mut(idx)
                .ok_or_else(|| format!("array index out of range: {idx}"))
        }
        Value::Object(map) => map
            .get_mut(token)
            .ok_or_else(|| format!("object member does not exist: {token}")),
        _ => Err("cannot descend into scalar".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_ops() {
        let doc = serde_json::json!({ "a": 1, "arr": [1, 2, 3] });
        let patch = serde_json::json!([
            { "op": "replace", "path": "/a", "value": 2 },
            { "op": "add", "path": "/arr/-", "value": 4 },
            { "op": "remove", "path": "/arr/0" },
            { "op": "move", "from": "/a", "path": "/b" },
            { "op": "copy", "from": "/b", "path": "/c" },
            { "op": "test", "path": "/c", "value": 2 },
        ]);
        let (out, count) = apply_patch(doc, &patch).unwrap();
        assert_eq!(count, 6);
        assert_eq!(out["arr"], serde_json::json!([2, 3, 4]));
        assert_eq!(out["b"], serde_json::json!(2));
        assert_eq!(out["c"], serde_json::json!(2));
        assert!(out.get("a").is_none());
    }

    #[test]
    fn nested_add_descends() {
        let doc = serde_json::json!({ "characters": [{ "chaId": "a", "chats": [{ "id": "c0" }] }] });
        let patch = serde_json::json!([
            { "op": "add", "path": "/characters/0/chats/1", "value": { "id": "c1" } },
            { "op": "add", "path": "/characters/0/chats/-", "value": { "id": "c2" } },
        ]);
        let (out, _) = apply_patch(doc.clone(), &patch).unwrap();
        assert_eq!(out["characters"][0]["chats"][1]["id"], serde_json::json!("c1"));
        assert_eq!(out["characters"][0]["chats"][2]["id"], serde_json::json!("c2"));
        assert_eq!(out["characters"].as_array().unwrap().len(), 1);

        // Reject out-of-range array indices, missing parents, leading zeros, and malformed paths.
        for bad in [
            serde_json::json!([{ "op": "add", "path": "/characters/0/chats/9", "value": 1 }]),
            serde_json::json!([{ "op": "add", "path": "/missing/1000000/x", "value": 1 }]),
            serde_json::json!([{ "op": "add", "path": "/characters/01", "value": {} }]),
            serde_json::json!([{ "op": "add", "path": "no-leading-slash", "value": 1 }]),
            serde_json::json!([{ "op": "add", "value": 1 }]),
        ] {
            assert!(apply_patch(doc.clone(), &bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn replace_missing_errors() {
        let doc = serde_json::json!({ "a": 1 });
        let patch = serde_json::json!([{ "op": "replace", "path": "/zz", "value": 2 }]);
        assert!(apply_patch(doc, &patch).is_err());
    }
}
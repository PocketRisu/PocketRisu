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

fn apply_op(doc: &mut Value, op: &Value, _index: usize) -> Result<(), (String, String)> {
    let kind = op_str(op, "op").ok_or_else(|| ("missing op".to_string(), String::new()))?;
    let path = op_str(op, "path").unwrap_or("");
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
            let value = get_at(doc, from).cloned().ok_or_else(|| ("missing from path".to_string(), path.to_string()))?;
            remove_at(doc, from).map_err(|m| (m, path.to_string()))?;
            add_at(doc, path, value).map_err(|m| (m, path.to_string()))
        }
        "copy" => {
            let from = op_str(op, "from").ok_or_else(|| ("missing from".to_string(), path.to_string()))?;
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
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect()
}

fn get_at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let tokens = split_tokens(path);
    let mut cur = doc;
    for token in &tokens {
        cur = match cur {
            Value::Array(items) => {
                let idx = token.parse::<usize>().ok()?;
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
                // splice() clamps: an index past the end appends.
                let idx: usize = token.parse().map_err(|_| format!("invalid array index: {token}"))?;
                items.insert(idx.min(items.len()), value);
                Ok(())
            }
            Value::Object(map) => {
                map.insert(token.clone(), value);
                Ok(())
            }
            _ => Err("cannot add into scalar".into()),
        };
    }
    // Descend one level, then add inside the child.
    match doc {
        Value::Object(map) => {
            let child = match map.get_mut(token) {
                Some(child) => child,
                // add on a missing intermediate member: fast-json-patch errors
                // unless the next token is "-" or an index.
                None => {
                    if rest.len() != 1 {
                        return Err(format!("object member does not exist: {token}/{}", rest[0]));
                    }
                    let created = if rest[0] == "-" {
                        Value::Array(vec![value])
                    } else if let Ok(idx) = rest[0].parse::<usize>() {
                        if idx > 0 {
                            return Err(format!("array index out of range: {idx}"));
                        }
                        Value::Array(vec![value])
                    } else {
                        return Err(format!("object member does not exist: {token}/{}", rest[0]));
                    };
                    map.insert(token.clone(), created);
                    return Ok(());
                }
            };
            add_in_parent(child, rest, value)
        }
        Value::Array(items) => {
            let idx: usize = token.parse().map_err(|_| format!("invalid array index: {token}"))?;
            let item = items
                .get_mut(idx)
                .ok_or_else(|| format!("array index out of range: {idx}"))?;
            add_in_parent(item, rest, value)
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
                let idx: usize = token
                    .parse()
                    .map_err(|_| format!("invalid array index: {token}"))?;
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
            let idx: usize = token
                .parse()
                .map_err(|_| format!("invalid array index: {token}"))?;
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
            { "op": "add", "path": "/characters/0/chats/9", "value": { "id": "c9" } },
        ]);
        let (out, _) = apply_patch(doc, &patch).unwrap();
        assert_eq!(out["characters"][0]["chats"][1]["id"], serde_json::json!("c1"));
        assert_eq!(out["characters"][0]["chats"][2]["id"], serde_json::json!("c2"));
        assert_eq!(out["characters"][0]["chats"][3]["id"], serde_json::json!("c9"));
        assert_eq!(out["characters"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn replace_missing_errors() {
        let doc = serde_json::json!({ "a": 1 });
        let patch = serde_json::json!([{ "op": "replace", "path": "/zz", "value": 2 }]);
        assert!(apply_patch(doc, &patch).is_err());
    }

    #[test]
    fn add_out_of_range_array_descend_and_deep_missing_error() {
        let doc = serde_json::json!({ "arr": [{ "a": 1 }] });
        let oob = serde_json::json!([{ "op": "add", "path": "/arr/5/b", "value": 2 }]);
        assert!(apply_patch(doc.clone(), &oob).is_err());

        let one_past = serde_json::json!([{ "op": "add", "path": "/arr/1/b", "value": 2 }]);
        assert!(apply_patch(doc, &one_past).is_err());

        let deep_missing = serde_json::json!([{ "op": "add", "path": "/missing/0/sub", "value": 1 }]);
        assert!(apply_patch(serde_json::json!({}), &deep_missing).is_err());
    }
}
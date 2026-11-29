//! Lossless resume cursors when an item cap stops inside a provider page.
//!
//! A partial-page cursor is `"nexura-page-v1:" + urlsafe_b64(json{cursor, offset, size, binding})`
//! (offset 1..=1000, bound to the resource and filters); any other cursor is the provider's
//! native cursor and passes through unchanged.

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use serde_json::{json, Value};

use crate::error::{ConnectorError, Result};

const PREFIX: &str = "nexura-page-v1:";

/// Decoded resume position: (native cursor, offset inside the page, page size).
pub type Resume = (Option<String>, usize, i64);

/// Decode a partial-page cursor or pass a native cursor through (`offset = 0`).
pub fn resume(cursor: Option<&str>, page_size: i64, maximum: i64, binding: Option<&Value>) -> Result<Resume> {
    let Some(c) = cursor.filter(|c| !c.is_empty()) else { return Ok((None, 0, page_size)) };
    let Some(rest) = c.strip_prefix(PREFIX) else { return Ok((Some(c.to_string()), 0, page_size)) };
    let bad = || ConnectorError::invalid_params("invalid pagination cursor; use the returned next_cursor unchanged");
    let raw = URL_SAFE.decode(rest).map_err(|_| bad())?;
    let data: Value = serde_json::from_slice(&raw).map_err(|_| bad())?;
    if let Some(b) = binding {
        if data.get("binding") != Some(b) {
            return Err(ConnectorError::invalid_params("pagination cursor resource or filters changed; restart the listing"));
        }
    }
    let native = match data.get("cursor") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(bad()),
    };
    let offset = data.get("offset").and_then(Value::as_i64).filter(|o| *o > 0 && *o <= 1000).ok_or_else(bad)?;
    let size = data.get("size").and_then(Value::as_i64).filter(|s| *s >= 1 && *s <= maximum).ok_or_else(bad)?;
    Ok((native, offset as usize, size))
}

/// The resume cursor from `cursor` or its legacy alias; when both are given they must agree.
pub fn pick_cursor(cursor: Option<&str>, alias: Option<&str>, alias_name: &str) -> Result<Option<String>> {
    if let (Some(c), Some(a)) = (cursor, alias) {
        if c != a {
            return Err(ConnectorError::invalid_params(format!("cursor and {alias_name} disagree; pass only cursor")));
        }
    }
    Ok(cursor.or(alias).map(str::to_string))
}

/// Build a partial-page cursor.
pub fn partial(cursor: Option<&str>, offset: usize, size: i64, binding: Option<&Value>) -> String {
    let raw = json!({"cursor": cursor, "offset": offset, "size": size, "binding": binding});
    format!("{PREFIX}{}", URL_SAFE.encode(serde_json::to_vec(&raw).expect("json")))
}

/// The items of a page; malformed payloads are errors rather than silent partial success.
pub fn page_items(data: &Value, key: Option<&str>, offset: usize) -> Result<Vec<Value>> {
    let items = match key {
        Some(k) => {
            let Value::Object(m) = data else { return Err(ConnectorError::upstream("upstream pagination response must be an object")) };
            m.get(k).cloned().unwrap_or_else(|| json!([]))
        }
        None => data.clone(),
    };
    let Value::Array(a) = items else { return Err(ConnectorError::upstream("upstream pagination items must be an array")) };
    if offset > a.len() {
        return Err(ConnectorError::upstream("upstream page changed since the cursor was issued; restart the listing"));
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_passthrough() {
        let b = json!({"path": "/x"});
        let c = partial(Some("native"), 7, 50, Some(&b));
        assert!(c.starts_with("nexura-page-v1:"));
        assert_eq!(resume(Some(&c), 10, 100, Some(&b)).unwrap(), (Some("native".to_string()), 7, 50));
        assert_eq!(resume(Some("abc"), 10, 100, None).unwrap(), (Some("abc".to_string()), 0, 10));
        assert_eq!(resume(None, 10, 100, None).unwrap(), (None, 0, 10));
        let first = partial(None, 3, 5, None);
        assert_eq!(resume(Some(&first), 10, 100, None).unwrap(), (None, 3, 5));
    }

    #[test]
    fn binding_mismatch_and_garbage_are_invalid_params() {
        let c = partial(Some("n"), 2, 10, Some(&json!({"a": 1})));
        let e = resume(Some(&c), 10, 100, Some(&json!({"a": 2}))).unwrap_err();
        assert!(e.message.contains("restart the listing"));
        for bad in ["nexura-page-v1:!!!", &partial(Some("n"), 0, 10, None), &partial(Some("n"), 1001, 10, None), &partial(Some("n"), 1, 101, None)] {
            assert_eq!(resume(Some(bad), 10, 100, None).unwrap_err().code, crate::ErrorCode::InvalidParams, "{bad}");
        }
    }

    #[test]
    fn page_items_validates_shape() {
        assert_eq!(page_items(&json!({"k": [1, 2]}), Some("k"), 2).unwrap().len(), 2);
        assert!(page_items(&json!({"k": [1]}), Some("k"), 2).is_err());
        assert!(page_items(&json!([1]), Some("k"), 0).is_err());
        assert!(page_items(&json!({"k": 5}), Some("k"), 0).is_err());
        assert_eq!(page_items(&json!({}), Some("k"), 0).unwrap().len(), 0);
        assert!(page_items(&json!({"a": 1}), None, 0).is_err());
    }
}

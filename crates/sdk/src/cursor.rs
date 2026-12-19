//! Persisted sync position for one source instance.
//!
//! A cursor is a structured map — never a bare opaque string — so plugins
//! can keep several independent markers in one cursor (Slack keeps a
//! per-channel `latest` timestamp; Graph keeps per-folder `delta_link`s;
//! GitHub keeps an `etag`). The host stores it as JSON, opaque to the host
//! except for size.
//!
//! Documented per-plugin shapes:
//!
//! - `github`: `{ "etag": string? }` — conditional request tag for
//!   notification polling.
//! - `gitlab`: `{ "last_event_id": string? }` — for `after` filtering on
//!   events/todo pagination.
//! - `slack`: `{ "channels": { "<id>": { "latest": string } },
//!   "threads": { "<thread_ts>": { "latest": string } } }` — persisted
//!   read position per channel and per thread.
//! - `graph-mail`: `{ "folders": { "<folder>": { "delta_link": string? } },
//!   "legacy_folder": string? }` — OData delta link per mail folder, plus
//!   the folder that owned a legacy single-folder cursor's top-level
//!   `"delta_link"` (recorded once when the owner is resolved, then kept).
//!   Legacy single-folder cursors may still carry a top-level
//!   `"delta_link"`; the plugin migrates it into
//!   `folders.<folder>.delta_link` on the next write. Folder keys for
//!   folders no longer in the config are pruned on write (a stale legacy
//!   top-level `"delta_link"` too, once its owner folder is unconfigured)
//!   while the rows previously synced for them are intentionally retained
//!   — still visible under Mail / All folders / the folder rail, just no
//!   longer updated or deleted. The `legacy_folder` marker survives
//!   pruning as historic metadata for the host.

use serde_json::Value;

/// The maximum serialized cursor the host will persist.
pub const MAX_CURSOR_JSON_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cursor {
    map: serde_json::Map<String, Value>,
}

impl Cursor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_json(value: Value) -> Result<Self, CursorError> {
        match value {
            Value::Object(map) => Ok(Self { map }),
            other => Err(CursorError::NotAnObject(other)),
        }
    }

    pub fn to_json(&self) -> Value {
        Value::Object(self.map.clone())
    }

    /// Bytes as persisted by the host. Cursors are not allowed to grow
    /// unboundedly.
    pub fn encoded_len(&self) -> usize {
        serde_json::to_vec(&self.to_json()).map_or(0, |v| v.len())
    }

    /// Look up a dotted path (`"channels.C123.latest"`).
    pub fn get(&self, path: &str) -> Option<&Value> {
        let mut segments = path.split('.');
        let first = segments.next()?;
        let mut current = self.map.get(first)?;
        for segment in segments {
            current = current.get(segment)?;
        }
        Some(current)
    }

    // Look up a dotted path (`"channels.C123.latest"`).
    pub fn get_f64(&self, path: &str) -> Option<f64> {
        self.get(path).and_then(Value::as_f64)
    }

    pub fn get_str(&self, path: &str) -> Option<&str> {
        self.get(path).and_then(Value::as_str)
    }

    pub fn get_i64(&self, path: &str) -> Option<i64> {
        self.get(path).and_then(Value::as_i64)
    }

    /// Set a dotted path, creating intermediate objects as needed.
    /// Arrays cannot be addressed (no numeric segments).
    pub fn set(&mut self, path: &str, value: impl Into<Value>) {
        let segments: Vec<&str> = path.split('.').collect();
        let mut current = &mut self.map;
        for (i, segment) in segments.iter().enumerate() {
            if i + 1 == segments.len() {
                current.insert((*segment).to_owned(), value.into());
                return;
            }
            let entry = current
                .entry((*segment).to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            match entry {
                Value::Object(map) => current = map,
                other => {
                    // A scalar sat where we need a map; replace it.
                    *other = Value::Object(serde_json::Map::new());
                    let Value::Object(map) = other else {
                        unreachable!("just replaced with an object");
                    };
                    current = map;
                }
            }
        }
    }

    /// Remove a dotted path; a missing path is a no-op. Parent maps left
    /// empty are pruned.
    pub fn remove(&mut self, path: &str) {
        let segments: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
        if !segments.is_empty() {
            remove_path(&mut self.map, &segments);
        }
    }

    /// Replace one top-level key with another cursor's value for it
    /// (merge-in of a single provider marker).
    pub fn merge_key(&mut self, key: &str, other: &Cursor) {
        if let Some(value) = other.map.get(key) {
            self.map.insert(key.to_owned(), value.clone());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

fn remove_path(map: &mut serde_json::Map<String, Value>, segments: &[&str]) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return map.remove(*first).is_some();
    }
    let Some(child) = map.get_mut(*first).and_then(Value::as_object_mut) else {
        return false;
    };
    let removed = remove_path(child, rest);
    if child.is_empty() {
        map.remove(*first);
    }
    removed
}

#[derive(Debug, thiserror::Error)]
pub enum CursorError {
    #[error("cursor must be a JSON object, got {0}")]
    NotAnObject(Value),
    #[error("cursor serializes to {0} bytes; the max is {1}")]
    TooLarge(usize, usize),
}

impl Cursor {
    /// Validate for persistence: object shape and bounded size.
    pub fn validate(&self) -> Result<(), CursorError> {
        let len = self.encoded_len();
        if len > MAX_CURSOR_JSON_BYTES {
            return Err(CursorError::TooLarge(len, MAX_CURSOR_JSON_BYTES));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_get_set_roundtrip() {
        let mut cursor = Cursor::new();
        cursor.set("channels.C123.latest", "1734567890.001200");
        cursor.set("threads.1700000000.123.latest", "1734567999.5");

        assert_eq!(
            cursor.get_str("channels.C123.latest"),
            Some("1734567890.001200")
        );
        assert_eq!(
            cursor.get_str("threads.1700000000.123.latest"),
            Some("1734567999.5")
        );
        assert_eq!(cursor.get_str("channels.C999.latest"), None);
    }

    #[test]
    fn set_replaces_scalar_in_the_way_with_a_map() {
        let mut cursor = Cursor::new();
        cursor.set("channels", "oops-a-scalar");
        cursor.set("channels.C1.latest", "ts");
        assert_eq!(cursor.get_str("channels.C1.latest"), Some("ts"));
    }

    #[test]
    fn json_roundtrip_and_shape_rejection() {
        let mut cursor = Cursor::new();
        cursor.set("etag", "\"abc123\"");
        let json = cursor.to_json();
        let back = Cursor::from_json(json).unwrap();
        assert_eq!(back, cursor);
        assert!(Cursor::from_json(Value::String("opaque".into())).is_err());
    }

    #[test]
    fn merge_key_pulls_from_other_cursor() {
        let mut base = Cursor::new();
        base.set("etag", "old");
        base.set("marker", "keep");
        let mut incoming = Cursor::new();
        incoming.set("etag", "new");
        incoming.set("unrelated", "drop");
        base.merge_key("etag", &incoming);
        assert_eq!(base.get_str("etag"), Some("new"));
        assert!(base.get("unrelated").is_none());
        assert_eq!(base.get_str("marker"), Some("keep"));
    }

    #[test]
    fn remove_deletes_nested_paths_and_prunes_empty_parents() {
        let mut cursor = Cursor::new();
        cursor.set("delta_link", "legacy");
        cursor.set("folders.inbox.delta_link", "inbox-link");
        cursor.set("folders.sentitems.delta_link", "sent-link");

        cursor.remove("delta_link");
        assert!(cursor.get("delta_link").is_none());

        cursor.remove("folders.inbox.delta_link");
        assert!(cursor.get("folders.inbox").is_none(), "empty parent pruned");
        assert_eq!(
            cursor.get_str("folders.sentitems.delta_link"),
            Some("sent-link"),
            "sibling folder kept"
        );

        cursor.remove("folders.sentitems.delta_link");
        assert!(cursor.get("folders").is_none(), "empty top parent pruned");

        cursor.remove("missing.path");
        assert!(cursor.is_empty());
    }

    #[test]
    fn over_large_cursors_fail_validation() {
        let mut cursor = Cursor::new();
        cursor.set("blob", "x".repeat(MAX_CURSOR_JSON_BYTES));
        assert!(matches!(
            cursor.validate(),
            Err(CursorError::TooLarge(_, _))
        ));
    }
}

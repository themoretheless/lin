//! Bounded LRU session scratchpad shared across Code Mode executions within one MCP or CLI session
//! so large query result sets, catalog snapshots, or intermediate tables stay off the LLM prompt.

use crate::mcp::types::content_digest_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const STASH_MAX_ENTRIES: usize = 64;
pub const STASH_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
pub const STASH_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub const STASH_MAX_KEY_CHARS: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StashEntrySummary {
    pub key: String,
    pub digest: String,
    pub byte_length: usize,
    pub updated_at_unix_ms: u64,
}

#[derive(Clone, Debug)]
struct StoredRecord {
    key: String,
    value: Arc<Value>,
    digest: String,
    byte_length: usize,
    updated_at_unix_ms: u64,
}

#[derive(Debug)]
struct InnerStash {
    records: VecDeque<StoredRecord>,
    total_bytes: usize,
}

#[derive(Debug)]
pub struct SessionStash {
    max_entries: usize,
    max_entry_bytes: usize,
    max_total_bytes: usize,
    inner: Mutex<InnerStash>,
}

impl Default for SessionStash {
    fn default() -> Self {
        Self::new(
            STASH_MAX_ENTRIES,
            STASH_MAX_ENTRY_BYTES,
            STASH_MAX_TOTAL_BYTES,
        )
    }
}

impl SessionStash {
    #[must_use]
    pub const fn new(max_entries: usize, max_entry_bytes: usize, max_total_bytes: usize) -> Self {
        Self {
            max_entries,
            max_entry_bytes,
            max_total_bytes,
            inner: Mutex::new(InnerStash {
                records: VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    pub fn put(&self, raw_key: &str, value: &Value) -> Result<StashEntrySummary, String> {
        let key = validate_key(raw_key)?;
        let json = serde_json::to_string(value).map_err(|e| format!("stash serialize: {e}"))?;
        let byte_length = json.len();
        if byte_length > self.max_entry_bytes {
            return Err(format!(
                "stash entry `{key}` ({byte_length} bytes) exceeds limit {}",
                self.max_entry_bytes
            ));
        }
        let digest = content_digest_hex(json.as_bytes());
        let updated_at_unix_ms = now_unix_ms();

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        if let Some(pos) = guard.records.iter().position(|r| r.key == key)
            && let Some(removed) = guard.records.remove(pos)
        {
            guard.total_bytes = guard.total_bytes.saturating_sub(removed.byte_length);
        }
        while guard.records.len() >= self.max_entries
            || (!guard.records.is_empty() && guard.total_bytes + byte_length > self.max_total_bytes)
        {
            if let Some(evicted) = guard.records.pop_front() {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted.byte_length);
            } else {
                break;
            }
        }
        guard.total_bytes += byte_length;
        guard.records.push_back(StoredRecord {
            key: key.clone(),
            value: Arc::new(value.clone()),
            digest: digest.clone(),
            byte_length,
            updated_at_unix_ms,
        });
        Ok(StashEntrySummary {
            key,
            digest,
            byte_length,
            updated_at_unix_ms,
        })
    }

    pub fn get(&self, raw_key: &str) -> Result<Value, String> {
        let key = validate_key(raw_key)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        let Some(pos) = guard.records.iter().position(|r| r.key == key) else {
            return Ok(Value::Null);
        };
        let record = guard.records.remove(pos).expect("position checked");
        let cloned = (*record.value).clone();
        guard.records.push_back(record);
        Ok(cloned)
    }

    pub fn get_arc(&self, raw_key: &str) -> Result<Option<Arc<Value>>, String> {
        let key = validate_key(raw_key)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        let Some(pos) = guard.records.iter().position(|r| r.key == key) else {
            return Ok(None);
        };
        let record = guard.records.remove(pos).expect("position checked");
        let out = Arc::clone(&record.value);
        guard.records.push_back(record);
        Ok(Some(out))
    }

    pub fn list(&self) -> Result<Vec<StashEntrySummary>, String> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        Ok(guard
            .records
            .iter()
            .map(|r| StashEntrySummary {
                key: r.key.clone(),
                digest: r.digest.clone(),
                byte_length: r.byte_length,
                updated_at_unix_ms: r.updated_at_unix_ms,
            })
            .collect())
    }

    pub fn delete(&self, raw_key: &str) -> Result<bool, String> {
        let key = validate_key(raw_key)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        let Some(pos) = guard.records.iter().position(|r| r.key == key) else {
            return Ok(false);
        };
        if let Some(removed) = guard.records.remove(pos) {
            guard.total_bytes = guard.total_bytes.saturating_sub(removed.byte_length);
        }
        Ok(true)
    }

    pub fn clear(&self) -> Result<usize, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session stash poisoned".to_owned())?;
        let count = guard.records.len();
        guard.records.clear();
        guard.total_bytes = 0;
        Ok(count)
    }
}

fn validate_key(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > STASH_MAX_KEY_CHARS {
        return Err(format!(
            "stash key must be 1..={STASH_MAX_KEY_CHARS} ASCII characters"
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(
            "stash key may contain only ASCII letters, digits, '.', '_', ':', '/', and '-'"
                .to_owned(),
        );
    }
    Ok(raw.to_owned())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

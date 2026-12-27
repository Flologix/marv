//! What the model list last said about the models used here (marv-rs, not in Marv), so a session's first turn doesn't wait
//! for it. OpenRouter's list is about 0.8 MB, and each `marv -p` run downloaded it before its first request.
//!
//! - **Only a head start.** The session still reads the list, and what it says replaces what was kept, in the same
//!   session: a window or a price that changed is wrong for one turn at most, not for as long as the entry lives.
//! - One entry per model used, not the list: `~/.marv/model-info.json`, 0600, `{version, models: {key: {at, info}}}`, the
//!   key from `ProviderFactory::cache_key` (base URL and model; never a key or a conversation).
//! - An entry older than [`MAX_AGE_MS`], another version's file, or one that can't be read is no entry.

use std::collections::BTreeMap;
use std::path::PathBuf;

use marv_provider::models::ModelInfo;
use serde::{Deserialize, Serialize};

pub const MODEL_INFO_FILE: &str = "model-info.json";

/// How long an entry is used when the list can't be read meanwhile.
pub const MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// The most models kept (the newest).
const MAX_MODELS: usize = 50;

/// Raised when the file's shape or a field's meaning changes.
const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    models: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// When the list said it (ms since the epoch).
    at: u64,
    info: ModelInfo,
}

#[derive(Debug, Clone)]
pub struct ModelCache {
    path: PathBuf,
}

impl ModelCache {
    /// The cache in Marv's config folder.
    pub fn new(config_dir: &std::path::Path) -> Self {
        Self { path: config_dir.join(MODEL_INFO_FILE) }
    }

    fn read(&self) -> File {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        serde_json::from_str::<File>(&text).ok().filter(|f| f.version == VERSION).unwrap_or_default()
    }

    /// What the list said about `key`'s model, unless that's too long ago (or in the future: the clock was changed).
    pub fn get(&self, key: &str) -> Option<ModelInfo> {
        let entry = self.read().models.remove(key)?;
        crate::time::now_ms().checked_sub(entry.at).filter(|age| *age <= MAX_AGE_MS).map(|_| entry.info)
    }

    /// Keeps what the list just said. A failed write only means the next session waits. Two Marvs at once may lose one
    /// of two entries, with the same result.
    pub async fn put(&self, key: String, info: ModelInfo) {
        let mut file = File { version: VERSION, models: self.read().models };
        file.models.insert(key, Entry { at: crate::time::now_ms(), info });
        while file.models.len() > MAX_MODELS {
            let Some(oldest) = file.models.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) else { break };
            file.models.remove(&oldest);
        }
        if let Ok(text) = serde_json::to_string(&file) {
            let _ = marv_fs::write_private(&self.path, &text).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(context: u64) -> ModelInfo {
        ModelInfo { id: "a/b".into(), context: Some(context), price_in: Some(0.5), ..Default::default() }
    }

    #[tokio::test]
    async fn an_entry_is_kept_privately_and_a_bad_old_or_foreign_file_is_none() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("marv-model-cache-{}", marv_fs::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = ModelCache::new(&dir);
        let path = dir.join(MODEL_INFO_FILE);
        assert_eq!(cache.get("k"), None);
        cache.put("k".into(), info(1000)).await;
        cache.put("other".into(), info(5)).await;
        assert_eq!((cache.get("k"), cache.get("other"), cache.get("new")), (Some(info(1000)), Some(info(5)), None));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let saved = std::fs::read_to_string(&path).unwrap();
        let mut old: serde_json::Value = serde_json::from_str(&saved).unwrap();
        for (at, found) in [(0, false), (crate::time::now_ms() - MAX_AGE_MS + 60_000, true), (u64::MAX, false)] {
            old["models"]["k"]["at"] = at.into();
            std::fs::write(&path, old.to_string()).unwrap();
            assert_eq!(cache.get("k").is_some(), found, "{at}");
        }
        std::fs::write(&path, saved.replace("\"version\":1", "\"version\":2")).unwrap();
        assert_eq!(cache.get("k"), None);
        std::fs::write(&path, &saved[..saved.len() / 2]).unwrap();
        assert_eq!(cache.get("k"), None);
        // A broken file is written over.
        cache.put("k".into(), info(7)).await;
        assert_eq!(cache.get("k"), Some(info(7)));
        for n in 0..60 {
            cache.put(format!("m{n}"), info(n)).await;
        }
        assert!(cache.read().models.len() <= MAX_MODELS && cache.get("m59").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

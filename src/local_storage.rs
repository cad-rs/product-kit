//! Browser `localStorage` helpers with a binary-safe base64 fallback.
//!
//! The workbench `StateStore` is synchronous, but localStorage only stores
//! strings. Text values (settings, layout, metadata) are stored verbatim;
//! binary values (autosaved containers, caches) are base64-encoded behind a
//! `b64:` prefix so they round-trip without breaking existing text keys.

#![cfg(target_arch = "wasm32")]

use base64::Engine as _;

const B64_PREFIX: &str = "b64:";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn full_key(prefix: &str, key: &str) -> String {
    format!("{prefix}{key}")
}

/// Read a value, decoding the base64 fallback when present.
pub fn read(prefix: &str, key: &str) -> Option<Vec<u8>> {
    let item = storage()?.get_item(&full_key(prefix, key)).ok()??;
    if let Some(encoded) = item.strip_prefix(B64_PREFIX) {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok();
    }
    Some(item.into_bytes())
}

/// Write a value, base64-encoding non-UTF-8 bytes.
pub fn write(prefix: &str, key: &str, bytes: &[u8]) -> Result<(), String> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => format!(
            "{B64_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ),
    };
    let storage =
        storage().ok_or_else(|| format!("Failed to write {key}: browser storage is unavailable"))?;
    storage
        .set_item(&full_key(prefix, key), &text)
        .map_err(|e| format!("Failed to write {key}: {e:?}"))
}

/// Remove a value.
pub fn remove(prefix: &str, key: &str) {
    if let Some(storage) = storage() {
        let _ = storage.remove_item(&full_key(prefix, key));
    }
}

/// List the keys under `dir` (the prefix after the product prefix).
pub fn keys(prefix: &str, dir: &str) -> Vec<String> {
    let Some(storage) = storage() else {
        return Vec::new();
    };
    let count = storage.length().unwrap_or(0);
    let mut keys: Vec<String> = (0..count)
        .filter_map(|i| storage.key(i).ok().flatten())
        .filter_map(|key| key.strip_prefix(prefix).map(str::to_string))
        .filter(|key| key.starts_with(dir))
        .collect();
    keys.sort();
    keys
}

//! Diagnostics report reads for lib and integration tests

use serde_json::Value;

/// Count of a word, none when the word is not listed
pub fn count(report: &Value, word: &str) -> Option<u64> {
    report["not_collected"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["word"] == word)
        .map(|entry| entry["count"].as_u64().unwrap())
}

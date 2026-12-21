use anyhow::{Result, ensure};
use serde_json::Value;
pub fn id(v: &Value) -> Result<String> {
    let key = v["Id"].as_str().unwrap_or_default();
    ensure!(full_id(key), "Invalid container ID");
    Ok(key.into())
}

pub fn full_id(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit())
}

#[test]
fn validate_full_id() {
    assert!(full_id(&"0".repeat(64)));
    for bad in [
        "a".repeat(63),
        "a".repeat(65),
        "g".repeat(64),
        format!("-{}", "a".repeat(63)),
    ] {
        assert!(!full_id(&bad));
    }
}

use anyhow::{Result, ensure};
use serde_json::Value;
pub fn id(v: &Value) -> Result<String> {
    let key = v["Id"].as_str().unwrap_or_default();
    ensure!(
        key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()),
        "Invalid container ID"
    );
    Ok(key.into())
}

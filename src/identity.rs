#[cfg(feature = "docker-compat")]
use anyhow::{Result, ensure};
#[cfg(feature = "docker-compat")]
use serde_json::Value;
#[cfg(feature = "docker-compat")]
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

// Resolve ambiguous ID prefixes and oversized commands in the worker.
pub fn routable_name(value: &str) -> bool {
    value.len() <= 78
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !value.bytes().all(|c| c.is_ascii_hexdigit())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}
#[test]
fn names_are_unambiguous() {
    assert!(routable_name("stack_db-1.local"));
    assert!(routable_name(&"w".repeat(78)));
    for bad in [
        "",
        "abc",
        "--help",
        "../web",
        "a\nb",
        "web 2",
        &"w".repeat(79),
    ] {
        assert!(!routable_name(bad))
    }
}

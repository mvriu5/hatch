//! Direct task creation for detached containers with plain JSON logs.
//! Keep the stored OCI spec, runtime hooks and snapshot mounts intact.
use crate::{CTR, grpc::Grpc, identity};
use anyhow::{Context, Result, ensure};
use prost::Message;
use serde_json::Value;
use std::collections::HashMap;
use tokio::net::UnixStream;

#[derive(Message)]
struct Key {
    #[prost(string, tag = "1")]
    id: String,
}
#[derive(Message)]
struct Record {
    #[prost(message, optional, tag = "1")]
    container: Option<Container>,
}
#[derive(Message)]
struct Container {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(map = "string, string", tag = "2")]
    labels: HashMap<String, String>,
    #[prost(message, optional, tag = "4")]
    runtime: Option<Key>,
    #[prost(message, optional, tag = "5")]
    spec: Option<Spec>,
    #[prost(string, tag = "6")]
    snapshotter: String,
    #[prost(string, tag = "7")]
    snapshot: String,
    #[prost(string, tag = "11")]
    sandbox: String,
}
#[derive(Message)]
struct Spec {
    #[prost(bytes, tag = "2")]
    value: Vec<u8>,
}
#[derive(Message)]
struct Snapshot {
    #[prost(string, tag = "1")]
    driver: String,
    #[prost(string, tag = "2")]
    key: String,
}
// Preserve mount protobufs including unknown fields verbatim.
#[derive(Message)]
struct Mounts {
    #[prost(bytes, repeated, tag = "1")]
    roots: Vec<Vec<u8>>,
}
#[derive(Message)]
struct Create {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(bytes, repeated, tag = "3")]
    roots: Vec<Vec<u8>>,
    #[prost(string, tag = "5")]
    stdout: String,
    #[prost(string, tag = "6")]
    stderr: String,
}
#[derive(Message)]
struct Update {
    #[prost(message, required, tag = "1")]
    container: Container,
    #[prost(message, required, tag = "2")]
    mask: Key,
}
const STOPPED: &str = "containerd.io/restart.explicitly-stopped";
pub const ROOT: &str = "/var/lib/hatch/nerdctl/1935db59/containers/hatch";
const LOGGER: &str = "binary:///opt/hatch/hatch-linux";
fn eligible(c: &Container) -> bool {
    let label = |name: &str| c.labels.get(name).map(String::as_str).unwrap_or("");
    if !identity::full_id(&c.id)
        || c.snapshotter != "overlayfs"
        || c.snapshot != c.id
        || !c.sandbox.is_empty()
        || c.runtime
            .as_ref()
            .is_none_or(|r| r.id != "io.containerd.runc.v2")
        || label("nerdctl/namespace") != "hatch"
        || label("nerdctl/state-dir") != format!("{ROOT}/{}", c.id)
        || label("nerdctl/auto-remove") != "false"
        || label("nerdctl/log-config")
            != r#"{"driver":"json-file","address":"/run/containerd/containerd.sock"}"#
        || c.labels.keys().any(|k| {
            (k.starts_with("containerd.io/restart") && k != STOPPED)
                || k.contains("healthcheck")
                || k.contains("checkpoint")
                || k == "nerdctl/error"
        })
    {
        return false;
    }
    let Some(spec) = c
        .spec
        .as_ref()
        .and_then(|s| serde_json::from_slice::<Value>(&s.value).ok())
    else {
        return false;
    };
    spec["process"].is_object()
        && spec["process"]["terminal"] != true
        && spec["linux"]["mountLabel"].is_null()
        && spec["linux"]["namespaces"]
            .as_array()
            .is_some_and(|ns| ns.iter().all(|x| x["path"].is_null()))
}

// A false result is only possible before the first mutation. Never retry
// creation after a disconnect, including when the start reply was lost.
pub async fn start(id: &str) -> Result<bool> {
    let mut rpc = Grpc::connect(UnixStream::connect(CTR).await?).await?;
    let key = Key { id: id.into() };
    let entry = Record::decode(rpc.hatch("containers.v1.Containers/Get", &key).await?)?
        .container
        .context("No container")?;
    if entry.id != id || !eligible(&entry) {
        return Ok(false);
    }
    let old = rpc
        .list("hatch")
        .await?
        .tasks
        .into_iter()
        .find(|t| t.id == id);
    if old.as_ref().is_some_and(|t| t.state != 3) {
        return Ok(false);
    }
    let snapshot = Snapshot {
        driver: entry.snapshotter,
        key: entry.snapshot,
    };
    let mounts = Mounts::decode(
        rpc.hatch("snapshots.v1.Snapshots/Mounts", &snapshot)
            .await?,
    )?;
    ensure!(!mounts.roots.is_empty(), "Missing rootfs");
    if old.is_some() {
        rpc.hatch("tasks.v1.Tasks/Delete", &key).await?;
    }
    let create = Create {
        id: id.into(),
        roots: mounts.roots,
        stdout: LOGGER.into(),
        stderr: LOGGER.into(),
    };
    rpc.hatch("tasks.v1.Tasks/Create", &create)
        .await
        .context("Creating task")?;
    rpc.hatch("tasks.v1.Tasks/Start", &key)
        .await
        .context("Starting task")?;
    let patch = Update {
        container: Container {
            id: id.into(),
            labels: HashMap::from([(STOPPED.into(), "false".into())]),
            ..Default::default()
        },
        mask: Key {
            id: format!("labels.{STOPPED}"),
        },
    };
    rpc.hatch("containers.v1.Containers/Update", &patch)
        .await
        .context("Task started but status update failed")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_special_lifecycle_and_custom_logging() {
        let id = "1".repeat(64);
        let mut c = Container {
            id: id.clone(),
            snapshot: id.clone(),
            snapshotter: "overlayfs".into(),
            runtime: Some(Key {
                id: "io.containerd.runc.v2".into(),
            }),
            labels: HashMap::from([
                ("nerdctl/namespace".into(), "hatch".into()),
                ("nerdctl/state-dir".into(), format!("{ROOT}/{id}")),
                ("nerdctl/auto-remove".into(), "false".into()),
                (
                    "nerdctl/log-config".into(),
                    r#"{"driver":"json-file","address":"/run/containerd/containerd.sock"}"#.into(),
                ),
            ]),
            spec: Some(Spec {
                value: br#"{"process":{},"linux":{"namespaces":[]}}"#.to_vec(),
            }),
            ..Default::default()
        };
        assert!(eligible(&c));
        for k in [
            "nerdctl/healthcheck",
            "containerd.io/restart.policy",
            "nerdctl/checkpoint",
        ] {
            c.labels.insert(k.into(), "1".into());
            assert!(!eligible(&c));
            c.labels.remove(k);
        }
        c.labels.insert("nerdctl/log-config".into(), "{}".into());
        assert!(!eligible(&c));
    }
}

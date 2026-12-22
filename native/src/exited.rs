//! Release the stopped shim while retaining the last exit in the container's
//! private state directory. No new task is created until an explicit start.
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
};

pub const FILE: &str = "hatch-exit.json";
pub fn lock(id: &str) -> Result<Option<File>> {
    ensure!(identity::full_id(id), "Invalid container ID");
    let dir = Path::new(fast::ROOT).join(id);
    if !dir.is_dir() {
        return Ok(None);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("hatch.lock"))?;
    file.try_lock()
        .context("Another Hatch operation is in progress")?;
    Ok(Some(file))
}

fn get(id: &str) -> Option<Value> {
    if !identity::full_id(id) {
        return None;
    }
    let bytes = fs::read(Path::new(fast::ROOT).join(id).join(FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}
pub fn resolve(input: &str) -> Option<String> {
    if identity::full_id(input) {
        return Some(input.to_owned());
    }
    if input.len() >= 12 && input.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut ids = fs::read_dir(fast::ROOT)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|id| id.starts_with(input));
        if let Some(id) = ids.next()
            && ids.next().is_none()
        {
            return Some(id);
        }
    }
    if !isolated::valid_name(input) {
        return None;
    }
    fs::read_to_string(Path::new(isolated::NAMES).join(input))
        .ok()
        .filter(|id| identity::full_id(id))
}

pub fn status(id: &str) -> Option<String> {
    let value = get(id)?;
    Some(format!(
        "Exited ({}) {}",
        value["ExitCode"].as_u64()?,
        value["FinishedAt"].as_str()?
    ))
}

pub async fn reap(id: &str, connection: Option<grpc::Grpc>) -> Result<()> {
    let dir = Path::new(fast::ROOT).join(id);
    let task = Path::new("/run/containerd/io.containerd.runtime.v2.task/hatch").join(id);
    // kill may return before the shim writes its exit record.
    for _ in 0..50 {
        if task.join("exit.json").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    if !dir.join("hatch-isolated").exists() || !task.join("exit.json").exists() {
        return Ok(());
    }
    let exit: Value = serde_json::from_slice(&fs::read(task.join("exit.json"))?)?;
    let lifecycle: Value = serde_json::from_slice(&fs::read(dir.join("lifecycle.json"))?)?;
    let record = json!({"Status":"exited","Running":false,"Paused":false,"Restarting":false,"Pid":0,
        "ExitCode":exit["Status"].as_u64().context("Missing exit code")?,
        "Error":"","StartedAt":lifecycle["started_at"].as_str().context("Missing start time")?,
        "FinishedAt":exit["Timestamp"].as_str().context("Missing exit time")?});
    let tmp = dir.join("hatch-exit.tmp");
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    serde_json::to_writer(file, &record)?;
    fs::rename(tmp, dir.join(FILE))?;
    fast::release(id, connection).await
}

pub fn target(input: &str) -> Option<String> {
    let id = resolve(input)?;
    Path::new(fast::ROOT)
        .join(&id)
        .join("hatch-isolated")
        .exists()
        .then_some(id)
}
pub fn code(input: &str) -> Option<u64> {
    get(&resolve(input)?)?["ExitCode"].as_u64()
}

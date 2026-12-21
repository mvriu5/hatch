//! Release the stopped shim while retaining the last exit in the container's
//! private state directory. No new task is created until an explicit start.
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::Stdio,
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
fn resolve(input: &str) -> Option<String> {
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

pub async fn reap(id: &str) -> Result<()> {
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
    fast::release(id).await
}

pub async fn stop(args: &[String], id: &str) -> Result<()> {
    let _guard = lock(id)?;
    let result = nerd().args(args).status()?;
    ensure!(result.success(), "Stop failed: {result}");
    if let Err(e) = reap(id).await {
        eprintln!("Hatch cleanup deferred: {e:#}");
    }
    Ok(())
}

pub fn display(args: &[String], op: &[String]) -> Result<()> {
    let ps = matches!(op[0].as_str(), "ps" | "ls" | "list");
    let mut command = nerd();
    let mut updated = args.to_vec();
    let fmt = updated
        .iter()
        .position(|v| v == "--format" || v == "-f" && !ps)
        .map(|i| i + 1)
        .filter(|i| *i < updated.len());
    let targets: Vec<_> = args
        .iter()
        .enumerate()
        .filter(|(pos, v)| *pos > args.len() - op.len() && Some(*pos) != fmt && !v.starts_with('-'))
        .map(|(_, v)| v)
        .collect();
    if let Some(i) = fmt
        && !ps
        && targets.len() == 1
        && let Some(id) = resolve(targets[0])
        && let Some(state) = get(&id)
    {
        for (field, value) in state.as_object().context("Invalid exit record")? {
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            updated[i] = updated[i]
                .replace(&format!("{{{{.State.{field}}}}}"), &text)
                .replace(&format!("{{{{json .State.{field}}}}}"), &value.to_string());
        }
        updated[i] = updated[i].replace("{{json .State}}", &state.to_string());
    }
    let result = command.args(&updated).stderr(Stdio::inherit()).output()?;
    ensure!(result.status.success(), "Query failed: {}", result.status);
    let raw = String::from_utf8(result.stdout)?;
    if !ps
        && fmt.is_none()
        && let Ok(mut list) = serde_json::from_str::<Vec<Value>>(&raw)
    {
        for item in &mut list {
            if item["State"]["Status"] == ""
                && let Some(s) = item["Id"].as_str().and_then(get)
            {
                item["State"] = s;
            }
        }
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if !ps && fmt.is_some_and(|i| updated[i] == "{{json .}}") {
        for line in raw.lines() {
            if let Ok(mut item) = serde_json::from_str::<Value>(line)
                && item["State"]["Status"] == ""
                && let Some(state) = item["Id"].as_str().and_then(get)
            {
                item["State"] = state;
                println!("{item}");
            } else {
                println!("{line}")
            }
        }
    } else if ps {
        for line in raw.lines() {
            let mut parts = line.splitn(2, '\t');
            let first = parts.next().unwrap_or_default();
            if let Ok(mut row) = serde_json::from_str::<Value>(first)
                && row["Status"] == "Created"
                && let Some(s) = row["ID"]
                    .as_str()
                    .and_then(resolve)
                    .and_then(|id| status(&id))
            {
                row["Status"] = json!(s);
                println!("{}{}", row, &line[first.len()..]);
            } else if let Some(id) = line.split_whitespace().next().and_then(resolve)
                && let Some(s) = status(&id)
            {
                println!("{}", line.replacen("Created", &s, 1));
            } else {
                println!("{line}")
            }
        }
    } else {
        std::io::stdout().write_all(raw.as_bytes())?;
    }
    Ok(())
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

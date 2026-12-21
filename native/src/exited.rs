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

pub async fn stop(args: &[String], id: &str) -> Result<()> {
    let _guard = lock(id)?;
    let result = nerd().args(args).status()?;
    ensure!(result.success(), "Stop failed: {result}");
    if let Err(e) = reap(id, None).await {
        eprintln!("Hatch cleanup deferred: {e:#}");
    }
    Ok(())
}

// Keep all other filters in nerdctl. A reaped task looks "Created" there,
// so include both candidate sets and apply the final state test per row.
#[derive(Default)]
struct Filter {
    created: bool,
    exited: bool,
}
impl Filter {
    fn parse(args: &[String]) -> Self {
        let mut f = Self::default();
        for (idx, arg) in args.iter().enumerate() {
            let v = match arg.as_str() {
                "--filter" | "-f" => args.get(idx + 1).map(String::as_str),
                other => other
                    .strip_prefix("--filter=")
                    .or_else(|| other.strip_prefix("-f=")),
            };
            for item in v.unwrap_or_default().split(',') {
                match item {
                    "status=created" => f.created = true,
                    "status=exited" => f.exited = true,
                    _ => {}
                }
            }
        }
        f
    }
    fn keep(&self, created: bool, saved: bool) -> bool {
        if !created || self.created == self.exited {
            return true;
        }
        if saved { self.exited } else { self.created }
    }
}
fn normalize(args: &[String], ps: bool) -> (Vec<String>, Option<usize>) {
    let mut updated = Vec::new();
    let mut fmt = None;
    let mut tokens = args.iter();
    while let Some(arg) = tokens.next() {
        if let Some(inline) = arg
            .strip_prefix("--format=")
            .or_else(|| if ps { None } else { arg.strip_prefix("-f=") })
        {
            updated.push("--format".into());
            fmt = Some(updated.len());
            updated.push(inline.into());
        } else {
            updated.push(arg.clone());
            if (arg == "--format" || !ps && arg == "-f")
                && let Some(value) = tokens.next()
            {
                fmt = Some(updated.len());
                updated.push(value.clone());
            }
        }
    }
    (updated, fmt)
}

fn ps_output(mut args: Vec<String>, fmt: Option<usize>) -> Result<()> {
    let filter = Filter::parse(&args);
    let quiet = args
        .iter()
        .any(|a| matches!(a.as_str(), "-q" | "-aq" | "-qa" | "--quiet"));
    let custom = fmt.is_some_and(|i| args[i].contains("{{")) && !quiet;
    if filter.exited && !filter.created {
        if quiet {
            let mut ids = args.clone();
            ids.retain(|v| !matches!(v.as_str(), "-q" | "-aq" | "-qa" | "--quiet"));
            ids.extend(["--format".into(), "{{.ID}}".into()]);
            let pos = ids.len() - 1;
            return ps_output(ids, Some(pos));
        }
        args.extend(["--filter".into(), "status=created".into()]);
    }
    if let Some(i) = fmt
        && custom
    {
        // Prefix the original output with its identity even for status-only templates.
        let template = args[i]
            .replace(
                "{{.Status}}",
                "{{if eq .Status \"Created\"}}\x1eHATCH\x1e{{else}}{{.Status}}{{end}}",
            )
            .replace(
                "{{json .Status}}",
                "{{if eq .Status \"Created\"}}\"\x1eHATCH\x1e\"{{else}}{{json .Status}}{{end}}",
            );
        args[i] = format!("{{{{.ID}}}}\t{{{{.Status}}}}\t{template}");
    }
    // Only read the state directory once, even for hundreds of short IDs.
    let mut index = std::collections::HashMap::new();
    if let Ok(entries) = fs::read_dir(fast::ROOT) {
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if identity::full_id(&id) {
                index
                    .entry(id[..12].to_owned())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(id));
            }
        }
    }
    let output = nerd().args(&args).stderr(Stdio::inherit()).output()?;
    ensure!(output.status.success(), "Query failed: {}", output.status);
    let raw = String::from_utf8(output.stdout)?;
    let mut out = std::io::stdout().lock();
    let mut column = None;
    for line in raw.lines() {
        if line.starts_with("CONTAINER ID") {
            column = line.find("STATUS");
            writeln!(out, "{line}")?;
            continue;
        }
        // nerdctl aligns by character count. Its truncated commands often
        // contain a multibyte ellipsis, so the byte offset varies per row.
        let offset = column.and_then(|i| line.char_indices().nth(i).map(|v| v.0));
        let (key, created, body) = if custom {
            let mut fields = line.splitn(3, '\t');
            let id = fields.next().unwrap_or_default();
            let state = fields.next();
            let Some(body) = fields.next() else {
                writeln!(out, "{line}")?;
                continue;
            };
            (id, state == Some("Created"), body)
        } else if line.starts_with('{')
            && let Ok(mut row) = serde_json::from_str::<Value>(line)
        {
            let key = row["ID"].as_str().unwrap_or_default();
            let saved = lookup(&index, key);
            if !filter.keep(row["Status"] == "Created", saved.is_some()) {
                continue;
            }
            if row["Status"] == "Created"
                && let Some(text) = saved
            {
                row["Status"] = json!(text);
            }
            writeln!(out, "{row}")?;
            continue;
        } else {
            let key = line.split_whitespace().next().unwrap_or_default();
            let pos = offset.and_then(|i| line.get(i..));
            (key, pos.is_some_and(|s| s.starts_with("Created")), line)
        };
        let saved = if created || quiet {
            lookup(&index, key)
        } else {
            None
        };
        if !filter.keep(created || quiet && saved.is_some(), saved.is_some()) {
            continue;
        }
        if custom {
            let label = saved.as_deref().unwrap_or("Created");
            let text = body.replace("\x1eHATCH\x1e", label);
            let first = text.split('\t').next().unwrap_or_default();
            if saved.is_some()
                && let Ok(mut obj) = serde_json::from_str::<Value>(first)
                && obj["Status"] == "Created"
            {
                obj["Status"] = json!(label);
                writeln!(out, "{}{}", obj, &text[first.len()..])?;
            } else {
                writeln!(out, "{text}")?
            }
        } else if let (Some(label), Some(i)) = (saved, offset)
            && created
        {
            writeln!(out, "{}{}{}", &line[..i], label, &line[i + 7..])?;
        } else {
            writeln!(out, "{line}")?
        }
    }
    Ok(())
}
fn lookup(index: &std::collections::HashMap<String, Option<String>>, key: &str) -> Option<String> {
    if key.len() == 12 {
        status(index.get(key)?.as_ref()?)
    } else {
        status(key)
    }
}

pub fn display(args: &[String], op: &[String]) -> Result<()> {
    let ps = matches!(op[0].as_str(), "ps" | "ls" | "list");
    let mut command = nerd();
    let (mut updated, fmt) = normalize(args, ps);
    if ps {
        return ps_output(updated, fmt);
    }
    // Match records per output row. Never interpolate file contents into a Go template.
    let mut markers = Vec::new();
    if let Some(i) = fmt
        && updated[i].contains(".State")
        && !updated[i].contains('\n')
    {
        for field in [
            "Status",
            "ExitCode",
            "StartedAt",
            "FinishedAt",
            "Error",
            "Running",
            "Paused",
            "Pid",
            "Restarting",
            "",
        ] {
            for json in [true, false] {
                if field.is_empty() && !json {
                    continue;
                }
                let key = if field.is_empty() {
                    ".State".to_string()
                } else {
                    format!(".State.{field}")
                };
                let prefix = if json { "json " } else { "" };
                let token = format!("{{{{{prefix}{key}}}}}");
                if !updated[i].contains(&token) {
                    continue;
                }
                let marker = format!("\x1eH{}\x1e", markers.len());
                updated[i] = updated[i].replace(&token, &format!("{marker}{token}{marker}"));
                markers.push((marker, field, json));
            }
        }
        if !markers.is_empty() {
            updated[i] = format!("{{{{.Id}}}}\t{{{{.State.Status}}}}\t{}", updated[i]);
        }
    }
    let result = command.args(&updated).stderr(Stdio::inherit()).output()?;
    ensure!(result.status.success(), "Query failed: {}", result.status);
    let raw = String::from_utf8(result.stdout)?;
    if !markers.is_empty() {
        for line in raw.lines() {
            let mut columns = line.splitn(3, '\t');
            let id = columns.next().unwrap_or_default();
            let status = columns.next();
            let Some(body) = columns.next() else {
                println!("{line}");
                continue;
            };
            let saved = if status == Some("") { get(id) } else { None };
            let mut text = body.to_owned();
            for (marker, key, json) in &markers {
                let replacement = saved.as_ref().map(|v| {
                    let value = if key.is_empty() { v } else { &v[*key] };
                    if !json && let Some(s) = value.as_str() {
                        s.to_string()
                    } else {
                        value.to_string()
                    }
                });
                text = text
                    .split(marker.as_str())
                    .enumerate()
                    .map(|(i, s)| {
                        if i % 2 == 1 {
                            replacement.as_deref().unwrap_or(s)
                        } else {
                            s
                        }
                    })
                    .collect();
            }
            println!("{text}");
        }
    } else if fmt.is_none()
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
    } else if fmt.is_some_and(|i| updated[i] == "{{json .}}") {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selectors() {
        let f = Filter::parse(&["-f".into(), "status=exited".into()]);
        assert!(f.keep(true, true));
        assert!(!f.keep(true, false));
        let f = Filter::parse(&["--filter=status=created".into()]);
        assert!(!f.keep(true, true));
        assert!(f.keep(true, false));
        let f = Filter::parse(&[
            "--filter=status=created".into(),
            "-f".into(),
            "status=exited".into(),
        ]);
        assert!(f.keep(true, true) && f.keep(true, false));
    }
    #[test]
    fn format_values() {
        for flag in ["-f={{.State.Status}}", "--format={{.State.Status}}"] {
            let (args, i) = normalize(&["inspect".into(), flag.into(), "test".into()], false);
            assert_eq!(args[i.unwrap()], "{{.State.Status}}");
        }
        assert!(
            normalize(&["ps".into(), "-f".into(), "name=web".into()], true)
                .1
                .is_none()
        );
    }
}

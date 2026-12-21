//! Fast OCI hooks only for isolated, network-less Hatch containers.
//! Preserve the original nerdctl arguments for hosts that later enable AppArmor
//! or containers whose network configuration changes.
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
};

const BIN: &str = "/opt/hatch/hatch-linux";
pub const CRUN: &str = "/opt/hatch/crun-1.32";
const NERD: &str = "/opt/hatch/tools-2.4.4/bin/nerdctl";

fn no_apparmor() -> bool {
    fs::read_to_string("/sys/module/apparmor/parameters/enabled").is_ok_and(|s| s.trim() == "N")
}
pub fn candidate(args: &[String]) -> bool {
    let Some((cmd, flags)) = args.split_first() else {
        return false;
    };
    if cmd != "create" {
        return false;
    }
    let mut args = flags.iter();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--net" | "--network" => return args.next().is_some_and(|v| v == "none"),
            "--net=none" | "--network=none" => return true,
            "--name" | "--pull" | "--memory" | "--cpus" | "-e" | "--env" | "--label" | "-l"
            | "-v" | "--volume" | "--cap-drop" | "--security-opt" => {
                args.next();
            }
            "--read-only" | "--init" => {}
            other if other.starts_with("--") && other.contains('=') => {}
            _ => return false,
        }
    }
    false
}

pub async fn create(args: &[String]) -> Result<()> {
    supported(args)?;
    let result = nerd()
        .args(["--cgroup-manager=cgroupfs", "create", "--runtime", CRUN])
        .args(&args[1..])
        .stderr(std::process::Stdio::inherit())
        .output()?;
    ensure!(result.status.success(), "Create failed: {}", result.status);
    let id = std::str::from_utf8(&result.stdout)?.trim();
    if identity::full_id(id)
        && let Err(err) = fast::configure(id).await
    {
        eprintln!("Hatch could not configure native hooks for {id}: {err:#}");
    }
    std::io::stdout().write_all(&result.stdout)?;
    Ok(())
}
pub fn crun_available() -> bool {
    Path::new(CRUN).is_file() && no_apparmor()
}
pub fn available(args: &[String]) -> bool {
    candidate(args) && !args.iter().any(|arg| arg.starts_with("--runtime")) && crun_available()
}

pub fn replace(spec: &mut Value) -> bool {
    if spec["annotations"]["nerdctl/networks"] != r#"["none"]"#
        || !spec["process"]["apparmorProfile"].is_null()
    {
        return false;
    }
    for (stage, event) in [("createRuntime", "createRuntime"), ("poststop", "postStop")] {
        let hooks = &spec["hooks"][stage];
        let hook = &hooks[0];
        if hooks.as_array().is_none_or(|h| h.len() != 1)
            || hook["path"] != NERD
            || hook["args"].as_array().is_none_or(|a| {
                a.len() != 10
                    || a[0] != NERD
                    || a[7] != "internal"
                    || a[8] != "oci-hook"
                    || a[9] != event
            })
        {
            return false;
        }
    }
    for stage in ["createRuntime", "poststop"] {
        let hook = &mut spec["hooks"][stage][0];
        hook["path"] = json!(BIN);
        let args = hook["args"].as_array_mut().unwrap();
        args[0] = json!(BIN);
        args.insert(1, json!("isolated-hook"));
    }
    true
}

pub const NAMES: &str = "/var/lib/hatch/nerdctl/1935db59/names/hatch";
pub fn valid_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
pub fn run(args: &[String]) -> Result<()> {
    let state: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let id = state["id"].as_str().context("Missing ID")?;
    ensure!(identity::full_id(id), "Invalid OCI ID");
    let dir = Path::new(fast::ROOT).join(id);
    let name = state["annotations"]["nerdctl/name"]
        .as_str()
        .unwrap_or_default();
    if !no_apparmor()
        || !valid_name(name)
        || state["annotations"]["nerdctl/networks"] != r#"["none"]"#
        || fs::read_to_string(dir.join("network-config.json")).is_ok_and(|s| s.trim() != "{}")
    {
        let mut child = Command::new(NERD)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        serde_json::to_writer(child.stdin.take().unwrap(), &state)?;
        ensure!(child.wait()?.success(), "nerdctl hook failed");
        if args.last().is_some_and(|v| v == "createRuntime") {
            for name in [exited::FILE, "hatch-isolated"] {
                if dir.join(name).exists() {
                    fs::remove_file(dir.join(name))?;
                }
            }
        }
        return Ok(());
    }
    let names = Path::new(NAMES);
    let guard = File::open(names)?;
    guard.lock()?;
    let path = names.join(name);
    let owner = match fs::read_to_string(&path) {
        Ok(v) => Some(v),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if args.last().is_some_and(|a| a == "postStop") {
        if owner.as_deref() == Some(id) && !dir.join(exited::FILE).exists() {
            fs::remove_file(path)?;
        }
        return Ok(());
    }
    ensure!(
        args.last().is_some_and(|a| a == "createRuntime"),
        "Unknown hook stage"
    );
    if let Some(previous) = owner {
        ensure!(previous == id, "Name already reserved")
    } else {
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)?
            .write_all(id.as_bytes())?;
    }
    drop(guard);
    fs::write(dir.join("hatch-isolated"), [])?;
    let record = dir.join(exited::FILE);
    if record.exists() {
        fs::remove_file(record)?;
    }
    let lock = File::open(&dir)?;
    lock.lock()?;
    let tmp = dir.join(format!("lifecycle.{}.tmp", std::process::id()));
    let f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    serde_json::to_writer(
        f,
        &json!({"started_at":logger::timestamp()?,"create_error":false}),
    )?;
    fs::rename(tmp, dir.join("lifecycle.json"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn select_only_explicit_isolation() {
        let select =
            |s: &str| candidate(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>());
        assert!(select("create --name demo --network none image"));
        assert!(select("create --net=none image"));
        for arg in [
            "create --network bridge image",
            "create image --net none",
            "run --net none image",
            "create --env --net=none image",
            "create --net host image",
        ] {
            assert!(!select(arg))
        }
    }
    #[test]
    fn reserve_only_safe_names() {
        assert!(valid_name("demo-123_a.b"));
        for input in ["..", "a/b", "/etc", "", "-name", "a\\b"] {
            assert!(!valid_name(input))
        }
    }
    #[test]
    fn preserve_unrecognized_hooks() {
        let mut spec = json!({"annotations":{"nerdctl/networks":"[\"none\"]"},"hooks":{"createRuntime":[{"path":"/custom"}]}});
        let old = spec.clone();
        assert!(!replace(&mut spec));
        assert_eq!(spec, old);
    }
}

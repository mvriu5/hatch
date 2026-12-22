//! Structured diagnostics. Checks only read. Repairs run with --fix, touch only
//! Hatch's own state, keep a backup and can be rolled back.
use super::{
    config::{self, Paths},
    runtime::Native,
    tls,
};
use crate::{BUILDKIT, CTR, TOOLS, isolated::CRUN, nerd};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    /// Stable. Codes are never reused for a different problem.
    pub code: &'static str,
    pub area: &'static str,
    /// ok, info, warning or error
    pub severity: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    pub fixable: bool,
}
#[derive(Clone, Debug)]
enum Fix {
    Mode(PathBuf, u32),
    /// Move into the backup folder. Nothing is deleted.
    Quarantine(PathBuf),
}
#[derive(Default)]
struct Report {
    checks: Vec<Check>,
    fixes: Vec<(&'static str, Fix)>,
}
impl Report {
    fn add(
        &mut self,
        code: &'static str,
        area: &'static str,
        severity: &'static str,
        message: impl Into<String>,
        help: &str,
    ) {
        self.checks.push(Check {
            code,
            area,
            severity,
            message: message.into(),
            help: (severity != "ok" && !help.is_empty()).then(|| help.to_owned()),
            fixable: false,
        });
    }
    fn test(
        &mut self,
        code: &'static str,
        area: &'static str,
        good: bool,
        bad: &'static str,
        message: impl Into<String>,
        help: &str,
    ) {
        self.add(code, area, if good { "ok" } else { bad }, message, help);
    }
    fn fix(&mut self, fix: Fix) {
        let last = self.checks.last_mut().expect("check before fix");
        last.fixable = true;
        self.fixes.push((last.code, fix));
    }
}
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
fn free(path: &str) -> Option<u64> {
    let path = std::ffi::CString::new(path).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: valid path pointer, and info is read only after success.
    unsafe {
        (libc::statvfs(path.as_ptr(), info.as_mut_ptr()) == 0).then(|| {
            let i = info.assume_init();
            i.f_bavail * i.f_frsize
        })
    }
}
async fn inspect(paths: &Paths) -> Report {
    let mut r = Report::default();
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let kernel = kernel.trim();
    r.test(
        "HATCH-L001",
        "wsl",
        kernel.contains("WSL2") || kernel.contains("microsoft"),
        "info",
        format!("Kernel {kernel}"),
        "Hatch is tested on WSL 2.",
    );
    r.test(
        "HATCH-L002",
        "wsl",
        Path::new("/run/systemd/system").is_dir(),
        "error",
        "systemd manages services",
        "Set systemd=true below [boot] in /etc/wsl.conf and restart WSL.",
    );
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    r.test(
        "HATCH-L003",
        "permissions",
        root,
        "error",
        "Worker runs as root",
        "Run native commands through hatch.exe or as WSL root.",
    );
    let controllers = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    let missing = ["cpu", "memory", "io"]
        .into_iter()
        .filter(|c| !controllers.split_whitespace().any(|x| x == *c))
        .collect::<Vec<_>>();
    r.test("HATCH-L004", "cgroup", missing.is_empty(), "warning",
        if missing.is_empty() { "cgroup v2 provides CPU, memory and I/O data".into() } else { format!("cgroup v2 controllers are missing: {}", missing.join(", ")) },
        "Insights shows the affected counters as unknown. Remove cgroup_no_v1 or v1 overrides from .wslconfig.");

    for (code, area, path) in [
        ("HATCH-T001", "versions", format!("{TOOLS}/bin/nerdctl")),
        ("HATCH-T002", "cni", format!("{TOOLS}/libexec/cni/bridge")),
        ("HATCH-T003", "buildkit", format!("{TOOLS}/bin/buildkitd")),
        ("HATCH-T004", "versions", "/usr/bin/runc".into()),
    ] {
        let present = Path::new(&path).exists();
        r.test(code, area, present, "error", format!("{} {path}", if present { "Found" } else { "Missing" }), "Run scripts/build.ps1 -InstallUbuntu from the Hatch repository. Install runc with the containerd package.");
    }
    r.test(
        "HATCH-T005",
        "versions",
        Path::new(CRUN).exists(),
        "info",
        format!("crun at {CRUN}"),
        "Isolated containers fall back to runc.",
    );
    match output(&format!("{TOOLS}/bin/nerdctl"), &["--version"]) {
        Some(v) => r.test(
            "HATCH-T006",
            "versions",
            v.contains(TOOLS.rsplit('-').next().unwrap()),
            "warning",
            v,
            "This Hatch version expects the pinned nerdctl build.",
        ),
        None => r.add(
            "HATCH-T006",
            "versions",
            "warning",
            "nerdctl does not report a version",
            "Reinstall the pinned tools.",
        ),
    }

    let native = Native::new();
    let listed = native.containers().await;
    r.test(
        "HATCH-C001",
        "containerd",
        listed.is_ok(),
        "error",
        match &listed {
            Ok(l) => format!(
                "containerd answers on {CTR}, {} Compose containers",
                l.len()
            ),
            Err(e) => format!("containerd does not answer: {e:#}"),
        },
        "Start it with: wsl -d Ubuntu -u root systemctl start containerd",
    );
    if let Some(v) = output("/usr/bin/containerd", &["--version"]) {
        let major = v.split_whitespace().find_map(|w| {
            w.trim_start_matches('v')
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        });
        r.test(
            "HATCH-C002",
            "containerd",
            major.is_some_and(|m| m >= 2),
            "warning",
            v.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
            "Hatch is tested with containerd 2.x.",
        );
    }
    let broken = fs::read_dir("/var/lib/hatch/cni/hatch")
        .into_iter()
        .flatten()
        .chain(fs::read_dir("/var/lib/hatch/cni").into_iter().flatten())
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "conflist"))
        .filter(|e| {
            fs::read(e.path())
                .ok()
                .and_then(|d| serde_json::from_slice::<Value>(&d).ok())
                .is_none_or(|v| !v["plugins"].is_array())
        })
        .map(|e| e.path().display().to_string())
        .collect::<Vec<_>>();
    r.test(
        "HATCH-N001",
        "cni",
        broken.is_empty(),
        "error",
        if broken.is_empty() {
            "CNI network files are readable".into()
        } else {
            format!("Unreadable CNI networks: {}", broken.join(", "))
        },
        "Recreate the affected network with hatch network create.",
    );
    let filter = output("/usr/sbin/iptables", &["--version"])
        .or_else(|| output("/sbin/iptables", &["--version"]));
    r.test(
        "HATCH-N002",
        "cni",
        filter.is_some(),
        "error",
        filter.unwrap_or_else(|| "iptables is missing".into()),
        "Install it with apt install iptables. Port mappings need it.",
    );
    let build = Path::new(BUILDKIT.trim_start_matches("unix://"));
    r.test(
        "HATCH-B001",
        "buildkit",
        build.exists(),
        "info",
        if build.exists() {
            "BuildKit is running"
        } else {
            "BuildKit is stopped"
        },
        "Start it only for builds with hatch builder start.",
    );

    match free("/var/lib") {
        Some(b) => {
            let gib = b >> 30;
            let severity = match gib {
                0..2 => "error",
                2..10 => "warning",
                _ => "ok",
            };
            r.add(
                "HATCH-S001",
                "storage",
                severity,
                format!("{gib} GiB free for images and volumes"),
                "Remove images you no longer need with hatch native rmi IMAGE.",
            );
        }
        None => r.add(
            "HATCH-S001",
            "storage",
            "warning",
            "Free space is unknown",
            "Check that /var/lib is mounted.",
        ),
    }
    for (code, dir) in [("HATCH-P001", &paths.state), ("HATCH-P002", &paths.run)] {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            r.add(
                code,
                "permissions",
                "ok",
                format!("{} is not in use yet", dir.display()),
                "",
            );
            continue;
        };
        let private = meta.is_dir() && meta.mode() & 0o077 == 0;
        r.test(
            code,
            "permissions",
            private,
            "error",
            format!("{} has mode {:o}", dir.display(), meta.mode() & 0o7777),
            "Other WSL users could read gateway state. Run hatch doctor --fix.",
        );
        if !private && meta.is_dir() {
            r.fix(Fix::Mode(dir.clone(), 0o700));
        }
    }

    let mut bad = false;
    for name in config::stored_projects(paths).unwrap_or_default() {
        if let Err(e) = config::load(paths, &name) {
            bad = true;
            r.add("HATCH-G001", "gateway", "error", format!("Settings of {name} are unusable: {e:#}"), "Sleep and custom domains are off for this project. --fix moves the file to a backup. Then apply the configuration again.");
            r.fix(Fix::Quarantine(
                paths.projects().join(format!("{name}.json")),
            ));
        }
    }
    for entry in fs::read_dir(paths.sleeping())
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "json")
            && config::read_json::<Value>(&path).is_err()
        {
            bad = true;
            r.add("HATCH-G002", "gateway", "error", format!("Sleep state {} is unreadable", path.display()), "The policy is paused for this project. After --fix, start sleeping services with hatch native start.");
            r.fix(Fix::Quarantine(path));
        }
    }
    if !bad {
        r.add(
            "HATCH-G001",
            "gateway",
            "ok",
            "Project settings and sleep state are readable",
            "",
        );
    }
    let status = super::request(paths, "status").await;
    match &status {
        Ok(s) => {
            r.add(
                "HATCH-G003",
                "proxy",
                "ok",
                format!(
                    "Gateway serves {} domains on port {}",
                    s["domains"].as_array().map_or(0, Vec::len),
                    s["http_port"]
                ),
                "",
            );
            let preferred = s["preferred_port"] == s["http_port"];
            r.test(
                "HATCH-G004",
                "ports",
                preferred,
                "warning",
                if preferred {
                    "The preferred gateway port is in use by Hatch".into()
                } else {
                    format!(
                        "Port {} was taken, the gateway uses {}",
                        s["preferred_port"], s["http_port"]
                    )
                },
                "Free the preferred port and restart the gateway, or keep the printed address.",
            );
            let problems = s["problems"].as_array().cloned().unwrap_or_default();
            r.test(
                "HATCH-D001",
                "domains",
                problems.is_empty(),
                "warning",
                if problems.is_empty() {
                    "Domains have no conflicts".into()
                } else {
                    problems
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                "Set unique aliases in hatch.json and run hatch domains apply PROJECT.",
            );
        }
        Err(_) => {
            r.add(
                "HATCH-G003",
                "proxy",
                "info",
                "The gateway is stopped",
                "Domains, automatic sleep and insights need it. Run hatch gateway start.",
            );
            if paths.socket().exists() {
                r.add(
                    "HATCH-G005",
                    "proxy",
                    "warning",
                    "A gateway socket remains from an earlier process",
                    "The next gateway start replaces it. --fix moves it away.",
                );
                r.fix(Fix::Quarantine(paths.socket()));
            }
            let taken = std::net::TcpListener::bind(("127.0.0.1", super::HTTP_PORT)).is_err();
            r.test(
                "HATCH-G004",
                "ports",
                !taken,
                "warning",
                if taken {
                    format!("Port {} is in use by another program", super::HTTP_PORT)
                } else {
                    format!("Port {} is free in WSL", super::HTTP_PORT)
                },
                "The gateway falls back to the next free port.",
            );
        }
    }
    let resolves = std::net::ToSocketAddrs::to_socket_addrs(&("check.hatch.localhost", 80))
        .is_ok_and(|mut a| a.all(|a| a.ip().is_loopback()));
    r.test("HATCH-D002", "domains", resolves, "warning", if resolves { "WSL resolves .localhost to loopback" } else { "WSL does not resolve .localhost names" }, "Browsers on Windows are not affected. In WSL use curl --resolve or enable systemd-resolved.");

    if !paths.tls().join("ca.json").exists() {
        r.add(
            "HATCH-H001",
            "certificates",
            "ok",
            "Local HTTPS is not set up (optional)",
            "",
        );
    } else {
        match tls::load(paths) {
            Ok(a) => {
                let days =
                    (a.info.not_after - time::OffsetDateTime::now_utc().unix_timestamp()) / 86_400;
                r.add(
                    "HATCH-H001",
                    "certificates",
                    if days < 0 {
                        "error"
                    } else if days < 30 {
                        "warning"
                    } else {
                        "ok"
                    },
                    format!("{} is valid for {days} more days", a.info.name),
                    "Run hatch https rotate and trust the new certificate.",
                );
            }
            Err(e) => {
                r.add(
                    "HATCH-H002",
                    "certificates",
                    "error",
                    format!("Local HTTPS cannot start: {e:#}"),
                    "Run hatch doctor --fix for wrong permissions, otherwise hatch https rotate.",
                );
                for (path, mode) in [(paths.tls(), 0o700), (paths.tls().join("ca.key"), 0o600)] {
                    if fs::symlink_metadata(&path)
                        .is_ok_and(|m| !m.is_symlink() && m.mode() & 0o077 != 0)
                    {
                        r.fix(Fix::Mode(path, mode));
                    }
                }
            }
        }
    }
    let docker = Path::new("/var/run/docker.sock").exists();
    r.add(
        "HATCH-O001",
        "docker",
        "ok",
        if docker {
            "Docker in Ubuntu is available (optional)"
        } else {
            "Docker in Ubuntu is not running (optional)"
        },
        "",
    );
    r
}

pub fn summary(checks: &[Check]) -> Value {
    let count = |s: &str| checks.iter().filter(|c| c.severity == s).count();
    json!({"version":1,"ok":count("error")==0,"errors":count("error"),"warnings":count("warning"),"checks":checks})
}
pub async fn json(paths: &Paths) -> Value {
    summary(&inspect(paths).await.checks)
}

#[derive(Debug, Deserialize, Serialize)]
struct Change {
    code: String,
    path: PathBuf,
    /// Previous mode, or None when the file was moved to `backup`.
    mode: Option<u32>,
    backup: Option<PathBuf>,
}
fn describe(fix: &Fix) -> String {
    match fix {
        Fix::Mode(p, m) => format!("set mode {m:o} on {}", p.display()),
        Fix::Quarantine(p) => format!("move {} to a backup folder", p.display()),
    }
}
fn store(paths: &Paths) -> PathBuf {
    paths.state.join("repairs")
}
fn apply(paths: &Paths, fixes: Vec<(&'static str, Fix)>) -> Result<String> {
    // Permissions of the state directory itself must be right before writing.
    let mut fixes = fixes;
    fixes.sort_by_key(|(_, f)| matches!(f, Fix::Quarantine(_)));
    let id = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
    let dir = store(paths).join(&id);
    let mut done: Vec<Change> = Vec::new();
    let run = |done: &mut Vec<Change>| -> Result<()> {
        for (code, fix) in fixes {
            let mut change = Change {
                code: code.into(),
                path: PathBuf::new(),
                mode: None,
                backup: None,
            };
            match fix {
                Fix::Mode(path, mode) => {
                    let old = fs::symlink_metadata(&path)?;
                    ensure!(!old.is_symlink(), "{} is a link", path.display());
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
                    change.mode = Some(old.mode() & 0o7777);
                    change.path = path;
                }
                Fix::Quarantine(path) => {
                    config::private_dir(&dir)?;
                    let target = dir.join(format!(
                        "{}-{}",
                        done.len(),
                        path.file_name().context("Missing name")?.to_string_lossy()
                    ));
                    move_file(&path, &target)?;
                    change.backup = Some(target);
                    change.path = path;
                }
            }
            done.push(change);
        }
        config::private_dir(&dir)?;
        config::write_json(&dir.join("manifest.json"), &*done)
    };
    if let Err(e) = run(&mut done) {
        undo(&done).context("Rollback after a failed repair")?;
        return Err(e.context("Repair failed and was rolled back"));
    }
    Ok(id)
}
fn move_file(from: &Path, to: &Path) -> Result<()> {
    ensure!(!to.exists(), "{} already exists", to.display());
    match fs::rename(from, to) {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            // A stale socket in /run holds no data. Keep a marker in the backup.
            let kind = fs::symlink_metadata(from)?.file_type();
            if std::os::unix::fs::FileTypeExt::is_socket(&kind) {
                fs::write(to, "stale socket\n")?;
            } else {
                fs::copy(from, to)?;
            }
            Ok(fs::remove_file(from)?)
        }
        other => Ok(other?),
    }
}
fn undo(changes: &[Change]) -> Result<()> {
    for c in changes.iter().rev() {
        if let Some(mode) = c.mode {
            fs::set_permissions(&c.path, fs::Permissions::from_mode(mode))?;
        }
        if let Some(backup) = &c.backup {
            if fs::read(backup).is_ok_and(|d| d == b"stale socket\n") {
                continue;
            }
            move_file(backup, &c.path)?;
        }
    }
    Ok(())
}
fn rollback(paths: &Paths, id: &str) -> Result<()> {
    ensure!(
        id.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty(),
        "Invalid repair ID"
    );
    let dir = store(paths).join(id);
    let changes: Vec<Change> =
        config::read_json(&dir.join("manifest.json"))?.context("Unknown repair ID")?;
    for c in &changes {
        ensure!(
            c.path.starts_with(&paths.state) || c.path.starts_with(&paths.run),
            "Unexpected path in the manifest"
        );
    }
    undo(&changes)?;
    fs::rename(dir.join("manifest.json"), dir.join("rolled-back.json"))?;
    println!("Rolled back {} changes of repair {id}.", changes.len());
    Ok(())
}
pub async fn run(paths: &Paths, args: &[String]) -> Result<()> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let report = match args.as_slice() {
        ["--rollback", id] => return rollback(paths, id),
        []
        | ["--json"]
        | ["--fix"]
        | ["--dry-run"]
        | ["--fix", "--dry-run"]
        | ["--dry-run", "--fix"] => inspect(paths).await,
        _ => anyhow::bail!("doctor [--json | --dry-run | --fix | --rollback ID]"),
    };
    let result = summary(&report.checks);
    if args == ["--json"] {
        println!("{result}");
    } else {
        for c in &report.checks {
            println!("{:<7} {} {}: {}", c.severity, c.code, c.area, c.message);
            if let Some(help) = &c.help {
                println!("        {help}");
            }
        }
    }
    if args.contains(&"--dry-run") {
        for (code, fix) in &report.fixes {
            println!("would fix {code}: {}", describe(fix));
        }
        println!(
            "{} repairs available. Nothing was changed.",
            report.fixes.len()
        );
        return Ok(());
    }
    if args == ["--fix"] {
        if report.fixes.is_empty() {
            println!("No automatic repair available.");
        } else {
            for (code, fix) in &report.fixes {
                println!("fixing {code}: {}", describe(fix));
            }
            let id = apply(paths, report.fixes)?;
            println!("Done. Undo with: hatch doctor --rollback {id}");
            let _ = super::request(paths, "reload").await;
            return Ok(());
        }
    }
    ensure!(result["ok"] == true, "{} checks failed", result["errors"]);
    if args.is_empty() {
        // Keep the version overview of earlier releases.
        crate::check(nerd().arg("version"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{super::config::tests::temp, *};
    #[test]
    fn repair_and_rollback() {
        let t = temp("repair");
        let file = t.0.projects().join("demo.json");
        fs::write(&file, "broken").unwrap();
        fs::set_permissions(&t.0.state, fs::Permissions::from_mode(0o755)).unwrap();
        let id = apply(
            &t.0,
            vec![
                ("HATCH-G001", Fix::Quarantine(file.clone())),
                ("HATCH-P001", Fix::Mode(t.0.state.clone(), 0o700)),
            ],
        )
        .unwrap();
        assert!(!file.exists());
        assert_eq!(fs::metadata(&t.0.state).unwrap().mode() & 0o777, 0o700);
        rollback(&t.0, &id).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"broken");
        assert_eq!(fs::metadata(&t.0.state).unwrap().mode() & 0o777, 0o755);
        assert!(rollback(&t.0, &id).is_err());
        assert!(rollback(&t.0, "../x").is_err());
    }
    #[test]
    fn failed_repair_restores_everything() {
        let t = temp("partial");
        let file = t.0.projects().join("demo.json");
        fs::write(&file, "broken").unwrap();
        let result = apply(
            &t.0,
            vec![
                ("HATCH-G001", Fix::Quarantine(file.clone())),
                ("HATCH-G002", Fix::Quarantine(t.0.state.join("missing"))),
            ],
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), b"broken");
    }
    #[tokio::test]
    async fn checks_only_read() {
        let t = temp("readonly");
        fs::write(t.0.projects().join("demo.json"), "broken").unwrap();
        let r = inspect(&t.0).await;
        assert!(
            r.checks
                .iter()
                .any(|c| c.code == "HATCH-G001" && c.fixable && c.severity == "error")
        );
        assert_eq!(
            fs::read(t.0.projects().join("demo.json")).unwrap(),
            b"broken"
        );
        assert!(!store(&t.0).exists());
        assert!(
            r.checks
                .iter()
                .all(|c| c.severity == "ok" || c.help.is_some())
        );
    }
}

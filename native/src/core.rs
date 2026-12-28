//! Rust-owned lifecycle for isolated OCI workloads.
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
#[path = "core_api.rs"]
mod api;
#[path = "core_api_io.rs"]
mod api_io;
#[path = "core_build.rs"]
pub(crate) mod builder;
#[path = "core_cache.rs"]
mod cache;
#[path = "core_cli.rs"]
pub(crate) mod cli;
#[path = "core_compose.rs"]
pub mod compose;
#[path = "core_device_cache.rs"]
pub mod device_cache;
#[path = "core_events.rs"]
mod events;
#[path = "core_image.rs"]
pub(crate) mod image;
#[path = "core_init.rs"]
pub mod init;
#[path = "core_layers.rs"]
mod layers;
#[path = "core_logs.rs"]
mod logs;
#[cfg(feature = "legacy-migration")]
#[path = "core_migrate.rs"]
mod migrate;
#[path = "core_migrate_image.rs"]
mod migrate_image;
#[path = "core_once.rs"]
mod once;
#[path = "core_overlay.rs"]
mod overlay;
#[path = "core_policy.rs"]
mod policy;
#[path = "core_process.rs"]
mod process;
#[path = "core_ready.rs"]
mod ready;
#[path = "core_registry.rs"]
mod registry;
#[path = "core_resources.rs"]
mod resources;
#[path = "core_sync.rs"]
mod sync;
#[path = "core_system.rs"]
mod system;
pub use cli::{dispatch, run};
const ROOT: &str = "/var/lib/hatch/core";
pub(crate) const BASE: &str = "/var/lib/hatch/core/containers";
const IMAGES: &str = "/var/lib/hatch/core/images";
const LIVE: &str = "/run/hatch-core";
pub fn dev_create(reference: &str, args: &[String]) -> Result<String> {
    ensure!(
        image::find(reference).is_ok(),
        "Run hatch core pull IMAGE before starting a development service"
    );
    image::create_for(args, None)
}
pub fn restore_volume(name: &str, archive: &Path) -> Result<()> {
    ensure!(identity::routable_name(name), "Use a Core volume name");
    let base = Path::new(ROOT).join("volumes");
    mkdir(&base)?;
    let dest = base.join(name);
    ensure!(!dest.try_exists()?, "Volume already exists");
    let tmp = Stage::new(base.to_str().unwrap())?;
    let data = tmp.0.join("data");
    fs::create_dir(&data)?;
    check(
        Command::new("/usr/bin/tar")
            .args(["--keep-old-files", "-C"])
            .arg(data)
            .arg("-xf")
            .arg(archive),
    )?;
    let _guard = catalog()?;
    ensure!(!dest.try_exists()?, "Volume already exists");
    fs::rename(&tmp.0, dest)?;
    println!("{name}");
    Ok(())
}
pub fn stamp() -> Option<std::time::SystemTime> {
    fs::metadata(BASE).ok()?.modified().ok()
}
fn mkdir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)?;
    Ok(())
}
fn catalog_dir() -> Result<File> {
    for path in [ROOT, BASE, IMAGES] {
        mkdir(Path::new(path))?;
    }
    Ok(File::open(ROOT)?)
}
fn catalog_read() -> Result<File> {
    let f = catalog_dir()?;
    f.lock_shared()?;
    Ok(f)
}
fn catalog() -> Result<File> {
    let f = catalog_dir()?;
    f.lock()?;
    Ok(f)
}
fn dirs(base: &str) -> Result<Vec<PathBuf>> {
    if !Path::new(base).try_exists()? {
        return Ok(vec![]);
    }
    let mut dirs = vec![];
    for item in fs::read_dir(base)? {
        let item = item?;
        if item.file_type()?.is_dir() && item.file_name().to_str().is_some_and(identity::full_id) {
            dirs.push(item.path());
        }
    }
    Ok(dirs)
}
/// Another process may delete an entry while a listing reads it.
fn present<T>(dir: &Path, value: Result<T>) -> Result<Option<T>> {
    match value {
        Ok(v) => Ok(Some(v)),
        Err(_) if !dir.try_exists()? => Ok(None),
        Err(e) => Err(e),
    }
}
/// The given JSON file of every entry.
fn entries(base: &str, file: &str) -> Result<Vec<(PathBuf, Value)>> {
    let mut out = vec![];
    for dir in dirs(base)? {
        if let Some(value) = present(&dir, read(&dir.join(file)))? {
            out.push((dir, value));
        }
    }
    Ok(out)
}
pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut id = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        write!(&mut id, "{b:02x}")?;
    }
    Ok(id)
}
struct Stage(PathBuf);
impl Stage {
    fn new(base: &str) -> Result<Self> {
        let path = Path::new(base).join(format!(".tmp-{}", random_id()?));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
    fn commit(&self, base: &str, id: &str) -> Result<()> {
        fs::rename(&self.0, Path::new(base).join(id))?;
        Ok(())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn read(file: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(file)?)?)
}
fn write(file: &Path, data: &Value) -> Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    std::io::Write::write_all(&mut f, &serde_json::to_vec(data)?)?;
    fs::rename(tmp, file)?;
    if file.file_name().is_some_and(|n| n == "state") {
        File::open(BASE)?.set_modified(std::time::SystemTime::now())?;
    }
    Ok(())
}
/// Never trust a cached mapping across deletes and renames.
pub(crate) fn matches_name(id: &str, key: &str) -> bool {
    identity::full_id(id)
        && identity::routable_name(key)
        && read(&Path::new(BASE).join(id).join("meta")).is_ok_and(|meta| meta["name"] == key)
}
pub fn resolve(key: &str) -> Result<Option<String>> {
    if identity::full_id(key) {
        return Ok(Path::new(BASE).join(key).is_dir().then(|| key.to_owned()));
    }
    if !identity::routable_name(key) {
        if (12..64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut matches = dirs(BASE)?
                .into_iter()
                .filter_map(|p| p.file_name()?.to_str().map(String::from))
                .filter(|id| id.starts_with(key));
            let id = matches.next();
            ensure!(matches.next().is_none(), "Ambiguous container prefix");
            return Ok(id);
        }
        return Ok(None);
    }
    // Validate the JSON but skip allocating all labels, mounts and other
    // unrelated fields when checking a name against a large catalog.
    #[derive(serde::Deserialize)]
    struct Name {
        #[serde(default)]
        name: Value,
    }
    for dir in dirs(BASE)? {
        let name = || -> Result<Name> { Ok(serde_json::from_slice(&fs::read(dir.join("meta"))?)?) };
        if let Some(meta) = present(&dir, name())?
            && meta.name == key
        {
            return Ok(Some(
                dir.file_name().unwrap().to_string_lossy().into_owned(),
            ));
        }
    }
    Ok(None)
}
fn crun() -> Command {
    let mut cmd = Command::new(isolated::CRUN);
    cmd.args(["--root", LIVE, "--cgroup-manager=cgroupfs"]);
    cmd
}
/// Identifies one uptime of the distribution. /run is empty after WSL restarts.
fn boot() -> Result<String> {
    mkdir(Path::new(LIVE))?;
    let path = Path::new(LIVE).join("boot");
    if !path.try_exists()? {
        let tmp = Path::new(LIVE).join(format!("boot.{}", random_id()?));
        fs::write(&tmp, random_id()?)?;
        // The first writer wins.
        let _ = fs::hard_link(&tmp, &path);
        fs::remove_file(tmp)?;
    }
    Ok(fs::read_to_string(path)?)
}
fn runstate(id: &str) -> Result<Value> {
    if !Path::new(LIVE).join(id).is_dir() {
        return Ok(Value::Null);
    }
    let out = crun().args(["state", id]).output()?;
    if !out.status.success() && !Path::new(LIVE).join(id).exists() {
        return Ok(Value::Null);
    }
    ensure!(
        out.status.success(),
        "crun state: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}
fn state(dir: &Path) -> Result<Value> {
    let path = dir.join("state");
    let mut st = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"Status":"created","Running":false,"Pid":0,"ExitCode":0}));
        }
        Err(e) => return Err(e.into()),
    };
    if st["Running"] == true {
        let pid = st["Pid"].as_u64().context("Missing PID")?;
        let id = dir.file_name().unwrap().to_string_lossy();
        let group = format!("/hatch-core/{id}");
        if !fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .is_ok_and(|s| s.lines().any(|l| l.ends_with(&group)))
        {
            let runtime = runstate(&id)?;
            if !matches!(runtime["status"].as_str(), Some("running" | "paused")) {
                let refreshed = read(&path)?;
                let same = refreshed["Token"] == st["Token"];
                st = refreshed;
                if st["Running"] == true && same {
                    st["Running"] = json!(false);
                    st["Status"] = json!("exited");
                    st["Pid"] = json!(0);
                    st["ExitCode"] = Value::Null;
                }
            }
        }
    }
    if st["Running"] == true && st["HasHealth"] == true {
        let mut h = read(&dir.join("health")).unwrap_or_default();
        if h["Token"] != st["Token"] {
            h = json!({"Status":"starting","FailingStreak":0})
        }
        h.as_object_mut().unwrap().remove("Token");
        st["Health"] = h;
    }
    Ok(st)
}
fn lock(dir: &Path) -> Result<File> {
    let f = File::open(dir)?;
    let begin = Instant::now();
    // A process that another thread is starting right now shares this lock
    // until it runs its program. Only a longer owner is a real conflict.
    while let Err(e) = f.try_lock() {
        if begin.elapsed() > Duration::from_millis(250) {
            return Err(e).context("Another Core operation is in progress");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(f)
}

pub fn monitor(id: &str, token: &str) -> Result<()> {
    ensure!(
        identity::full_id(id) && identity::full_id(token),
        "Invalid Core identity"
    );
    let dir = Path::new(BASE).join(id);
    let start = read(&dir.join("state"))?;
    ensure!(
        start["Token"] == token && start["Status"] == "starting",
        "Invalid start generation"
    );
    let pidfile = Path::new(LIVE).join(format!("{id}.pid"));
    let begin = Instant::now();
    let result = resources::bridge::publish(&dir, id).and_then(|proxy| {
        let outgoing = resources::bridge::egress::launch(&dir, id)?;
        let mut run = crun();
        run.current_dir(&dir)
            .args(["run", "--pid-file"])
            .arg(&pidfile)
            .arg(id);
        overlay::attach(&mut run, &dir)?;
        let meta = read(&dir.join("meta"))?;
        let input = api_io::input(&mut run, &dir, token, &meta)?;
        let output = api_io::record(&mut run, &dir, &meta)?;
        let outcome = policy::supervise(&mut run, &dir, id, token, &meta);
        drop(run);
        drop(input);
        if let Some(output) = output {
            output.finish();
        }
        if let Some(outgoing) = outgoing {
            outgoing.stop()
        }
        if let Some(proxy) = proxy {
            proxy.stop()
        }
        outcome.map_err(anyhow::Error::from)
    });
    let code = result.as_ref().ok().and_then(|v| v.code()).unwrap_or(125);
    if !pidfile.exists() {
        fs::write(dir.join("failed"), token)?;
    }
    let _guard = File::open(dir.join("monitor.lock"))?;
    _guard.lock()?;
    let retry = if pidfile.exists() && result.is_ok() {
        policy::pending(&dir, code)?
    } else {
        None
    };
    if read(&dir.join("state"))?["Token"] == token {
        if dir.join("api-logs").is_file() {
            let _ = write(
                &dir.join("api-exit"),
                &json!({"Token":token,"StatusCode":code}),
            );
        }
        write(
            &dir.join("state"),
            &json!({"Status":"exited","Running":false,"Pid":0,"ExitCode":code,"Restarting":retry.is_some(),"Boot":start["Boot"],"StartedAt":start["StartedAt"],"FinishedAt":logger::timestamp()?,"Token":token}),
        )?;
    }
    drop(_guard);
    result?;
    if let Some(n) = retry {
        policy::restart(&dir, id, token, n, begin.elapsed())?;
    } else if dir.join("auto-remove").exists() && pidfile.exists() {
        // Never remove a newer generation of a restarted container.
        let Ok(guard) = File::open(&dir) else {
            return Ok(());
        };
        guard.lock()?;
        if read(&dir.join("state")).is_ok_and(|s| s["Token"] == token && s["Status"] == "exited") {
            let exit = Path::new(LIVE).join(format!("{id}.exit"));
            write(&exit, &json!({"StatusCode":code,"Token":token}))?;
            change_locked("rm-volumes", id, None, guard)?;
            if let Ok(entries) = fs::read_dir(LIVE) {
                for e in entries.flatten() {
                    if e.file_name()
                        .to_str()
                        .and_then(|s| s.strip_suffix(".exit"))
                        .is_some_and(identity::full_id)
                        && e.metadata()
                            .and_then(|m| m.modified())
                            .is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 3600))
                    {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
        }
    }
    Ok(())
}
pub(crate) fn policy_start(id: &str, pid: u32) -> bool {
    identity::full_id(id)
        && read(&Path::new(BASE).join(id).join("state"))
            .is_ok_and(|s| s["Pid"] == pid && s["PolicyStart"] == true)
}
fn start(id: &str, dir: &Path, policy: bool) -> Result<()> {
    ensure!(state(dir)?["Running"] != true, "Already running");
    launch(id, dir, policy, false)
}

/// Check idempotence while holding the same lock as the transition. A second
/// concurrent API start sees the running generation without resetting policy.
fn api_start(id: &str) -> Result<bool> {
    ensure!(identity::full_id(id), "Invalid Core id");
    let dir = Path::new(BASE).join(id);
    let _guard = lock(&dir)?;
    if state(&dir)?["Running"] == true {
        return Ok(false);
    }
    reset_policy(&dir)?;
    launch(id, &dir, false, true)?;
    Ok(true)
}

fn launch(id: &str, dir: &Path, policy: bool, api: bool) -> Result<()> {
    let started = Instant::now();
    ensure!(
        isolated::crun_available(),
        "Core requires the pinned crun runtime on a supported host"
    );
    let meta = read(&dir.join("meta"))?;
    if let Some(owner) = meta["NetworkOwner"].as_str() {
        ensure!(
            identity::full_id(owner) && state(&Path::new(BASE).join(owner))?["Running"] == true,
            "Start the network owner first"
        );
    }
    let health = !meta["Healthcheck"].is_null() && meta["Healthcheck"]["Test"][0] != "NONE";
    let boot = boot()?;
    resources::prepare(dir)?;
    let old = runstate(id)?;
    if !old.is_null() {
        ensure!(old["status"] == "stopped", "Task still active");
        check(crun().args(["delete", id]))?;
    }
    let token = random_id()?;
    let time = logger::timestamp()?;
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(dir.join("output"))?;
    let pidfile = Path::new(LIVE).join(format!("{id}.pid"));
    let failed = dir.join("failed");
    for stale in [&failed, &pidfile] {
        if let Err(e) = fs::remove_file(stale)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
    }
    let guard = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("monitor.lock"))?;
    guard.lock()?;
    write(
        &dir.join("state"),
        &json!({"Status":"starting","Running":false,"Pid":0,"StartedAt":time,"Token":token,"Boot":boot}),
    )?;
    // Keep the worker's exact binary even after an atomic upgrade replaces its path.
    let mut monitor = Command::new("/proc/self/exe");
    if !dir.join("network").try_exists()? {
        device_cache::attach(&mut monitor);
    } else {
        device_cache::attach_networked(&mut monitor);
    }
    let prepared = started.elapsed();
    let mut child = monitor
        .args(["core-monitor", id, &token])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    let spawned = started.elapsed();
    let monitor = events::pidfd(&child);
    let pid = ready::wait(&pidfile, &failed, &mut child, monitor.as_ref());
    let published = started.elapsed();
    ready::reap(child, monitor, api);
    let pid = pid?.with_context(|| format!("Core launch failed. See hatch core logs {id}"))?;
    write(
        &dir.join("state"),
        &json!({"Status":"running","Running":true,"Pid":pid,"StartedAt":time,"Token":token,"ExitCode":0,"PolicyStart":policy,"HasHealth":health,"Boot":boot}),
    )?;
    if std::env::var_os("HATCH_TRACE_START").is_some() {
        eprintln!(
            "start_us prepare={} spawn={} monitor_and_crun={} commit={}",
            prepared.as_micros(),
            (spawned - prepared).as_micros(),
            (published - spawned).as_micros(),
            (started.elapsed() - published).as_micros()
        );
    }
    Ok(())
}
/// How long a container may take to react to its stop signal.
pub fn grace(id: &str) -> Result<Duration> {
    let meta = read(&Path::new(BASE).join(id).join("meta"))?;
    Ok(Duration::from_millis(
        meta["StopTimeout"].as_u64().unwrap_or(10_000),
    ))
}
fn stop(id: &str, dir: &Path, kill: bool, limit: Option<Duration>) -> Result<()> {
    let meta = read(&dir.join("meta"))?;
    let limit = limit
        .unwrap_or_else(|| Duration::from_millis(meta["StopTimeout"].as_u64().unwrap_or(10_000)));
    let st = state(dir)?;
    fs::write(dir.join("manual-stop"), b"1")?;
    if st["Restarting"] == true {
        let mut st = st;
        st["Restarting"] = json!(false);
        write(&dir.join("state"), &st)?;
        return Ok(());
    }
    ensure!(st["Running"] == true, "Not running");
    let sig = meta["StopSignal"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("TERM");
    check(crun().args([
        "kill",
        id,
        if kill {
            "KILL"
        } else {
            sig.trim_start_matches("SIG")
        },
    ]))?;
    let begin = Instant::now();
    let mut forced = kill;
    let mut changes = events::Changes::state(dir);
    let deadline = limit.saturating_add(Duration::from_secs(4));
    loop {
        let current = read(&dir.join("state"))?;
        ensure!(
            current["Token"] == st["Token"],
            "Container generation changed"
        );
        if current["Running"] != true {
            return Ok(());
        }
        if !forced && begin.elapsed() >= limit {
            check(crun().args(["kill", id, "KILL"]))?;
            forced = true;
            continue;
        }
        ensure!(begin.elapsed() < deadline, "Exit not confirmed");
        let until = if forced { deadline } else { limit };
        changes.wait(
            until
                .saturating_sub(begin.elapsed())
                .min(Duration::from_millis(250)),
            Duration::from_millis(if begin.elapsed().as_millis() < 100 {
                1
            } else {
                10
            }),
        );
    }
}
pub fn mutate(op: &str, id: &str) -> Result<()> {
    change(op, id, None)
}
/// The limit replaces the container's own stop timeout.
fn change(op: &str, id: &str, limit: Option<Duration>) -> Result<()> {
    ensure!(identity::full_id(id), "Invalid Core id");
    let dir = Path::new(BASE).join(id);
    let guard = lock(&dir)?;
    change_locked(op, id, limit, guard)
}
fn reset_policy(dir: &Path) -> Result<()> {
    for file in ["manual-stop", "restarts"] {
        let p = dir.join(file);
        if p.try_exists()? {
            fs::remove_file(p)?;
        }
    }
    Ok(())
}
fn change_locked(op: &str, id: &str, limit: Option<Duration>, _guard: File) -> Result<()> {
    let dir = Path::new(BASE).join(id);
    if matches!(op, "start" | "wake" | "restart") {
        reset_policy(&dir)?;
    }
    match op {
        "start" | "wake" => start(id, &dir, op == "wake")?,
        "stop" | "kill" => stop(id, &dir, op == "kill", limit)?,
        "restart" => {
            if state(&dir)?["Running"] == true {
                stop(id, &dir, false, limit)?;
                fs::remove_file(dir.join("manual-stop"))?;
            }
            start(id, &dir, false)?;
        }
        "pause" | "unpause" => {
            let mut st = state(&dir)?;
            ensure!(st["Running"] == true, "Not running");
            let pause = op == "pause";
            let guard = File::open(dir.join("monitor.lock"))?;
            guard.lock()?;
            check(crun().args([if pause { "pause" } else { "resume" }, id]))?;
            st["Status"] = json!(if pause { "paused" } else { "running" });
            st["Paused"] = json!(pause);
            write(&dir.join("state"), &st)?;
        }
        "rm" | "force-rm" | "rm-volumes" | "force-rm-volumes" => {
            ensure!(
                !dirs(BASE)?
                    .iter()
                    .any(|p| read(&p.join("meta")).is_ok_and(|m| m["NetworkOwner"] == id)),
                "Network namespace still shared"
            );
            if op.starts_with("force-rm") && state(&dir)?["Running"] == true {
                stop(id, &dir, true, limit)?;
            }
            ensure!(state(&dir)?["Running"] != true, "Stop the container first");
            let live = runstate(id)?;
            if !live.is_null() {
                ensure!(live["status"] == "stopped", "Task still active");
                check(crun().args(["delete", id]))?;
            }
            let pidfile = Path::new(LIVE).join(format!("{id}.pid"));
            if pidfile.exists() {
                fs::remove_file(pidfile)?;
            }
            resources::bridge::detach(&dir, id)?;
            let owned = if op.ends_with("-volumes") {
                resources::mounts(&read(&dir.join("meta"))?)
                    .iter()
                    .filter_map(|m| m["Name"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            } else {
                vec![]
            };
            let trash = Path::new(BASE).join(format!(".removed-{id}"));
            let image = fs::read_to_string(dir.join("lower")).ok();
            fs::rename(&dir, &trash)?;
            fs::remove_dir_all(trash)?;
            if !owned.is_empty() {
                let _guard = catalog()?;
                for name in owned {
                    if !name.strip_prefix("anon-").is_some_and(identity::full_id) {
                        continue;
                    }
                    let volume = Path::new(ROOT).join("volumes").join(&name);
                    if fs::read_to_string(volume.join("anonymous-owner"))
                        .is_ok_and(|owner| owner == id)
                        && !entries(BASE, "meta")?.iter().any(|(_, meta)| {
                            resources::mounts(meta).iter().any(|m| m["Name"] == name)
                        })
                    {
                        let retired = Stage(
                            Path::new(ROOT)
                                .join("volumes")
                                .join(format!(".removed-{}", random_id()?)),
                        );
                        fs::rename(&volume, &retired.0)?;
                    }
                }
            }
            if let Some(image) = image {
                overlay::collect(&image)?;
            }
        }
        _ => anyhow::bail!("Unsupported Core operation"),
    }
    Ok(())
}
/// Continue services that were running when the distribution stopped.
/// Containers last started by an older worker have no boot marker and stay off.
pub fn resume() -> Result<()> {
    let current = boot()?;
    let guard = File::create(Path::new(LIVE).join("resume.lock"))?;
    if guard.try_lock().is_err() {
        return Ok(());
    }
    let mut projects = std::collections::BTreeMap::<String, Vec<String>>::new();
    let mut single = vec![];
    for dir in dirs(BASE)? {
        let Ok(st) = read(&dir.join("state")) else {
            continue;
        };
        let active =
            st["Running"] == true || st["Restarting"] == true || st["Status"] == "starting";
        if !active
            || st["Boot"].as_str().is_none_or(|b| b == current)
            || dir.join("manual-stop").exists()
        {
            continue;
        }
        let meta = read(&dir.join("meta"))?;
        if !matches!(
            meta["RestartPolicy"].as_str(),
            Some("always" | "unless-stopped")
        ) {
            continue;
        }
        let id = meta["id"].as_str().context("Invalid container")?.to_owned();
        match meta["Project"].as_str().filter(|p| !p.is_empty()) {
            Some(p) => projects.entry(p.to_owned()).or_default().push(id),
            None => single.push(id),
        }
    }
    for (name, ids) in projects {
        if let Err(e) = compose::resume(&name, &ids) {
            eprintln!("Resume {name}: {e:#}");
        }
    }
    for id in single {
        if let Err(e) = mutate("start", &id) {
            eprintln!("Resume {id}: {e:#}");
        }
    }
    Ok(())
}
pub fn rows() -> Result<Vec<Value>> {
    let mut out = vec![];
    for (dir, meta) in entries(BASE, "meta")? {
        let Some(st) = present(&dir, state(&dir))? else {
            continue;
        };
        let status = match st["Status"].as_str() {
            Some("running") => st["Health"]["Status"]
                .as_str()
                .map_or_else(|| "Up".to_owned(), |h| format!("Up ({h})")),
            Some("paused") => "Up (Paused)".to_owned(),
            Some("exited") if st["Restarting"] == true => "Restarting".into(),
            Some("exited") if st["ExitCode"].is_null() => "Exited".into(),
            Some("exited") => format!("Exited ({})", st["ExitCode"]),
            _ => "Created".into(),
        };
        out.push(json!({"ID":meta["id"],"Names":meta["name"],"Image":meta["image"],"State":st["Status"],"Status":status,"Ports":resources::bridge::display(&meta),"IPAddress":meta["IPAddress"],"Project":meta["Project"].as_str().unwrap_or(""),"Folder":meta["Folder"].as_str().unwrap_or(""),"Service":meta["Service"].as_str().unwrap_or(""),"Pid":st["Pid"],"Runtime":"core"}));
    }
    Ok(out)
}
pub fn tasks() -> Result<Vec<Value>> {
    // A task query needs no image, port, project or volume metadata.
    let mut tasks = vec![];
    for dir in dirs(BASE)? {
        let Some(st) = present(&dir, state(&dir))? else {
            continue;
        };
        let status = match st["Status"].as_str() {
            Some("running") => 2,
            Some("paused") => 4,
            _ => continue,
        };
        tasks.push(json!({"id":dir.file_name().unwrap().to_string_lossy(),"pid":st["Pid"],"status":status}));
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_are_never_container_keys() {
        for key in [
            "../",
            "core-/etc/passwd",
            "/root",
            "core-..\\bad",
            "--name",
            "core-\nstart",
        ] {
            assert!(resolve(key).unwrap().is_none())
        }
    }
    #[test]
    fn reject_unsafe_spec() {
        let ns = ["pid", "ipc", "uts", "mount", "network", "cgroup"].map(|s| json!({"type":s}));
        let mut v = json!({"root":{"path":"rootfs","readonly":true},"process":{"noNewPrivileges":true,"capabilities":{}},"linux":{"namespaces":ns,"seccomp":{"defaultAction":"SCMP_ACT_ERRNO"}}});
        assert!(image::validate(&v).is_ok());
        v["linux"]["namespaces"][0]["path"] = json!("/proc/1/ns/pid");
        assert!(image::validate(&v).is_err());
        v["linux"]["namespaces"][0]["path"] = Value::Null;
        v["process"]["capabilities"]["effective"] = json!(["CAP_SYS_ADMIN"]);
        assert!(image::validate(&v).is_err());
        assert!(image::validate(&Value::Null).is_err());
    }
}

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    time::timeout,
};
#[cfg(feature = "docker-compat")]
mod compat;
mod daemon;
#[cfg(feature = "docker-compat")]
mod docker;
mod host;
mod identity;
mod pipe;
mod ports;
mod quick;
mod runtime;
mod wincred;
mod wire;
/// The override runs a worker next to an installed one, for example in tests.
static LINUX: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("HATCH_LINUX")
        .ok()
        .filter(|p| p.starts_with('/'))
        .unwrap_or_else(|| "/opt/hatch/hatch-core-linux".into())
});
static DISTRO: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| std::env::var("HATCH_DISTRO").unwrap_or_else(|_| "Ubuntu".into()));
fn valid_distro(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn linux() -> Command {
    let mut c = Command::new(r"C:\Windows\System32\wsl.exe");
    c.args(["-d", DISTRO.as_str(), "-u", "root"]);
    c
}
fn single_start(args: &[String]) -> Option<&str> {
    let args = match args {
        [prefix, rest @ ..] if prefix == "container" => rest,
        other => other,
    };
    match args {
        [op, key] if op == "start" && (identity::full_id(key) || identity::routable_name(key)) => {
            Some(key)
        }
        _ => None,
    }
}

#[test]
fn select_native_start() {
    let key = "a".repeat(64);
    for prefix in ["start", "container start"] {
        let args = format!("{prefix} {key}")
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(single_start(&args), Some(key.as_str()));
    }
    assert_eq!(
        single_start(&["start".into(), "nginx".into()]),
        Some("nginx")
    );
    assert!(single_start(&["start".into(), "abc".into()]).is_none());
    assert!(single_start(&["start".into(), key.clone(), key.clone()]).is_none());
    assert!(single_start(&["restart".into(), key]).is_none());
}

fn fast_native(args: &[String]) -> Result<bool> {
    if let Some(key) = single_start(args)
        && daemon::try_start(key)?
    {
        return Ok(true);
    }
    let plain = args.strip_prefix(&["container".to_owned()]).unwrap_or(args);
    if let [op, key] = plain
        && op == "kill"
        && identity::full_id(key)
        && daemon::try_kill(key)?
    {
        return Ok(true);
    }
    Ok(false)
}
fn core_worker() -> Command {
    let mut cmd = linux();
    cmd.args(["--exec", &LINUX, "--core-only"]);
    cmd
}

async fn native(args: &[String]) -> Result<()> {
    let code = core_worker().args(args).status().await?;
    ensure!(code.success(), "Native command failed ({code})");
    Ok(())
}

/// Translate public shortcuts once, before trying either transport. Never
/// reinterpret a legacy run NAME IMAGE as a different workload.
fn route(mut args: Vec<String>) -> Result<Vec<String>> {
    match args.first().map(String::as_str) {
        Some("serve") => {
            args.splice(..1, ["core", "api", "serve"].map(String::from));
        }
        Some("run") => {
            match args.get(1).map(String::as_str) {
                Some("-d" | "--detach" | "--rm") => {}
                Some(image) if !image.starts_with('-') && args.len() == 2 => {
                    args.insert(1, "-d".into());
                }
                _ => bail!(
                    "Use hatch run -d [--name NAME] IMAGE [COMMAND ...] or hatch run --rm IMAGE [COMMAND ...]. The old NAME IMAGE syntax requires hatch docker managed run with docker-compat."
                ),
            }
            args.insert(0, "core".into());
        }
        Some(
            "ps" | "create" | "start" | "stop" | "kill" | "restart" | "pause" | "unpause" | "rm"
            | "inspect" | "logs" | "exec" | "wait" | "port" | "load" | "import" | "rmi" | "cache"
            | "image" | "api" | "system" | "auth" | "login" | "logout" | "push" | "running",
        ) => args.insert(0, "core".into()),
        _ => {}
    }
    Ok(args)
}

fn main() -> Result<()> {
    ensure!(
        valid_distro(&DISTRO),
        "Invalid HATCH_DISTRO. Use 1–64 letters, digits, dots, underscores or dashes, starting with a letter or digit."
    );
    let args = route(std::env::args().skip(1).collect())?;
    if daemon::shared_worker() {
        if let Some((op, rest)) = args.split_first() {
            if op == "core" && daemon::core(rest)? {
                return Ok(());
            }
            if op == "native" && fast_native(rest)? {
                return Ok(());
            }
        }
        let direct = match args.first().map(String::as_str) {
            Some("native") => &args[1..],
            Some("core" | "network" | "volume" | "images" | "compose") => &args[..],
            _ => &[],
        };
        if let Some(code) = daemon::exec(direct)? {
            ensure!(code == 0, "Native command failed (exit code: {code})");
            return Ok(());
        }
    }
    cli(args)
}

async fn status() -> Result<()> {
    let start = Instant::now();
    let running = if let Some(count) = daemon::running_count()? {
        count
    } else {
        let output = core_worker()
            .args(["core", "running"])
            .stderr(Stdio::inherit())
            .output()
            .await?;
        ensure!(output.status.success(), "Could not query Hatch Core");
        let ids = std::str::from_utf8(&output.stdout)?;
        ensure!(ids.lines().all(identity::full_id), "Invalid Core task list");
        ids.lines().count()
    };
    println!(
        "Hatch Core | {} WSL | {running} running | {} ms",
        DISTRO.as_str(),
        start.elapsed().as_millis()
    );
    Ok(())
}

#[cfg(feature = "docker-compat")]
async fn compatibility(args: &[String]) -> Result<()> {
    ensure!(
        std::env::var_os("HATCH_CORE_ONLY").as_deref() != Some(std::ffi::OsStr::new("1")),
        "Docker commands disabled by HATCH_CORE_ONLY"
    );
    match args {
        [a] if a == "serve" => pipe::serve(pipe::Endpoint::Docker).await,
        [a] if a == "bench" => compat::bench().await,
        [a, rest @ ..] if a == "managed" => compat::managed_command(rest).await,
        _ => docker::run(args).await,
    }
}
#[tokio::main(flavor = "current_thread")]
async fn cli(args: Vec<String>) -> Result<()> {
    let op = args.first().map(String::as_str).unwrap_or("help");
    match (op, args.len()) {
        #[cfg(feature = "docker-compat")]
        ("docker", _) => compatibility(&args[1..]).await,
        #[cfg(not(feature = "docker-compat"))]
        ("docker", _) => bail!(
            "Docker support is optional. Rebuild with --features docker-compat to use hatch docker."
        ),
        ("core", 3) if args[1] == "api" && args[2] == "pipe" => {
            pipe::serve(pipe::Endpoint::Core).await
        }
        ("core", _) if wincred::handles(&args[1..]) => wincred::run(&args[1..]).await,
        ("pull", _) if wincred::handles(&args) => wincred::run(&args).await,
        ("native", _) => native(&args[1..]).await,
        ("doctor", _) => host::doctor(&args[1..]).await,
        ("https", _) => host::https(&args[1..]).await,
        (
            "core" | "gateway" | "domains" | "insights" | "dev" | "compose" | "build" | "network"
            | "volume" | "pull" | "images" | "backup" | "clone" | "restore" | "fork" | "sleep"
            | "wake" | "rebuild" | "snapshots" | "builder" | "container" | "stats" | "info"
            | "version" | "--version",
            _,
        ) => native(&args).await,
        ("daemon", 2) if args[1] == "--core-only" => daemon::serve().await,
        ("daemon", 1) => daemon::serve().await,
        ("client", 2..=4) => daemon::client(&args[1..]).await,
        ("tasks" | "watch", 1) => runtime::show(op == "watch").await,
        ("bench", 1) => runtime::bench().await,
        ("status", 1) => status().await,
        ("help" | "--help", _) => {
            println!("Hatch Core — Linux containers on WSL 2
  hatch pull IMAGE | build -t TAG DIR | images | load | import | push
  hatch run IMAGE | run -d [--name NAME] IMAGE [COMMAND ...] | run --rm IMAGE [COMMAND ...]
  hatch create | ps [-a] | start | stop | kill | restart | exec | logs | inspect | rm
  hatch compose | network | volume | backup | clone | restore | cache | system
  hatch auth save REGISTRY USER --password-stdin | auth forget REGISTRY | pull --wincred REGISTRY/IMAGE
  hatch login | logout | auth | api serve | api pipe | daemon | client | status | tasks | running | watch | bench
  hatch gateway | domains | sleep | wake | https | insights | doctor | dev | native help");
            #[cfg(feature = "docker-compat")]
            println!(
                "  hatch docker serve | docker COMMAND | docker managed COMMAND | docker bench"
            );
            Ok(())
        }
        _ => bail!("Check the arguments with hatch help"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(s: &str) -> Result<Vec<String>> {
        route(s.split_whitespace().map(String::from).collect())
    }
    #[test]
    fn core_shortcuts() {
        for command in [
            "ps -a",
            "start widget",
            "stop widget",
            "rm widget",
            "run --rm alpine echo hi",
            "run -d --name web nginx",
            "api serve",
            "login registry",
            "system df",
            "push repo/img",
            "running",
        ] {
            assert_eq!(
                parse(command).unwrap(),
                parse(&format!("core {command}")).unwrap()
            );
        }
        assert_eq!(parse("run nginx").unwrap(), ["core", "run", "-d", "nginx"]);
        assert_eq!(parse("serve").unwrap(), ["core", "api", "serve"]);
        assert_eq!(parse("docker ps").unwrap(), ["docker", "ps"]);
        assert!(parse("run widget nginx").is_err());
        assert!(parse("run").is_err());
    }
    #[test]
    fn distro_names() {
        for name in ["Ubuntu", "Hatch", "Ubuntu-24.04", "Hatch_test"] {
            assert!(valid_distro(name));
        }
        for name in ["", "--help", "a/b", "a b", "a\nb", &"x".repeat(65)] {
            assert!(!valid_distro(name));
        }
    }
}

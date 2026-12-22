use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{os::unix::process::CommandExt, path::Path, process::Command};
use tokio::net::UnixStream;
#[path = "../../src/grpc.rs"]
mod grpc;
#[path = "../../src/identity.rs"]
mod identity;
use identity::id;
mod core;
mod dev;
mod endpoints;
mod exited;
mod fast;
mod gateway;
#[path = "../../src/inventory.rs"]
mod inventory;
mod isolated;
mod logger;
mod projects;
mod service;
mod shim;
mod watch;
#[path = "../../src/wire.rs"]
mod wire;

const TOOLS: &str = "/opt/hatch/tools-2.4.4";
const CTR: &str = "/run/containerd/containerd.sock";
const BUILDKIT: &str = "unix:///run/hatch-buildkit/buildkitd.sock";
const BINPATH: &str =
    "/opt/hatch/tools-2.4.4/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

static STANDALONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
fn standalone() -> bool {
    *STANDALONE.get_or_init(|| !Path::new(TOOLS).join("bin/nerdctl").is_file())
}
fn compat_available() -> bool {
    !standalone() && Path::new(CTR).exists()
}
fn nerd() -> Command {
    let mut c = Command::new(format!("{TOOLS}/bin/nerdctl"));
    c.env("PATH", BINPATH)
        .env("BUILDKIT_HOST", BUILDKIT)
        .env("CONTAINERD_NAMESPACE", "hatch")
        .args([
            "--address",
            CTR,
            "--namespace",
            "hatch",
            "--data-root",
            "/var/lib/hatch/nerdctl",
            "--cni-netconfpath",
            "/var/lib/hatch/cni",
            "--cni-path",
            &format!("{TOOLS}/libexec/cni"),
        ]);
    c
}
fn supported(args: &[String]) -> Result<()> {
    let op = args.first().map(String::as_str).unwrap_or_default();
    ensure!(
        matches!(
            op,
            "run"
                | "create"
                | "start"
                | "stop"
                | "pause"
                | "unpause"
                | "restart"
                | "kill"
                | "rm"
                | "ps"
                | "inspect"
                | "exec"
                | "logs"
                | "stats"
                | "top"
                | "port"
                | "wait"
                | "update"
                | "pull"
                | "push"
                | "tag"
                | "images"
                | "image"
                | "load"
                | "save"
                | "rmi"
                | "volume"
                | "network"
                | "compose"
                | "build"
                | "version"
                | "info"
                | "events"
                | "cp"
                | "commit"
                | "system"
                | "container"
                | "history"
                | "export"
                | "import"
                | "rename"
                | "login"
                | "logout"
                | "attach"
                | "diff"
        ),
        "Unknown native command"
    );
    for a in args.iter().skip(1).take_while(|a| a.as_str() != "--") {
        let k = a.split('=').next().unwrap();
        ensure!(
            !matches!(
                k,
                "--namespace"
                    | "--address"
                    | "--host"
                    | "--data-root"
                    | "--cni-path"
                    | "--cni-netconfpath"
                    | "--buildkit-host"
                    | "-H"
            ) && !k.starts_with("-n")
                && !k.starts_with("-H")
                && !(a.starts_with("-a") && a != "-a" && a != "-aq"),
            "Runtime overrides are disabled in Hatch"
        );
    }
    Ok(())
}
fn check(c: &mut Command) -> Result<()> {
    let s = c.status()?;
    ensure!(s.success(), "Command failed: {s}");
    Ok(())
}
fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("core-monitor") {
        let a = std::env::args().collect::<Vec<_>>();
        ensure!(a.len() == 4, "Invalid monitor request");
        return core::monitor(&a[2], &a[3]);
    }
    if std::env::args_os().next().as_deref() == Some(std::ffi::OsStr::new(shim::PATH)) {
        return shim::run(&std::env::args().skip(1).collect::<Vec<_>>());
    }
    if std::env::args_os().len() == 1 && std::env::var_os("CONTAINER_ID").is_some() {
        return logger::run();
    }
    if std::env::args().nth(1).as_deref() == Some("isolated-hook") {
        return isolated::run(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    cli()
}
#[tokio::main(flavor = "current_thread")]
async fn cli() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|v| v == "--core-only") {
        args.remove(0);
        let _ = STANDALONE.set(true);
    }
    if args.first().is_some_and(|v| v == "core-session") {
        let _ = STANDALONE.set(true);
    }
    let op = args.first().map(String::as_str).unwrap_or("help");
    let sub = if op == "container" {
        &args[1..]
    } else {
        &args[..]
    };
    if op == "core" {
        return core::run(&args[1..]);
    }
    if op == "compose" && args.get(1).is_some_and(|v| v == "start-parallel") {
        return service::parallel(&args[2..]).await;
    }
    if op == "compose" && core::compose::opted_in(&args[1..]) {
        return core::compose::run(&args[1..]);
    }
    if core::dispatch(&args, sub)? {
        return Ok(());
    }
    if !compat_available()
        && matches!(
            op,
            "pull"
                | "images"
                | "create"
                | "volume"
                | "network"
                | "rmi"
                | "run"
                | "port"
                | "build"
                | "backup"
                | "clone"
                | "restore"
                | "snapshots"
        )
        && args != ["network", "endpoints"]
    {
        return core::run(&args);
    }
    if standalone() && matches!(op, "fork" | "sleep" | "wake") {
        return projects::run(&args);
    }
    if standalone() && matches!(op, "version" | "--version" | "doctor") {
        ensure!(isolated::crun_available(), "Missing crun runtime");
        println!("Hatch Core {}", env!("CARGO_PKG_VERSION"));
        return check(Command::new(isolated::CRUN).arg("--version"));
    }
    if standalone()
        && !matches!(
            op,
            "session" | "core-session" | "daemon" | "help" | "--help" | "query" | "dev"
        )
    {
        return core::run(sub);
    }
    if let Some(verb) = sub.first().map(String::as_str) {
        if matches!(verb, "kill" | "stop")
            && sub.len() == 2
            && let Some(key) = exited::target(&sub[1])
        {
            supported(&args)?;
            return exited::stop(&args, &key).await;
        }
        if matches!(verb, "ps" | "inspect" | "ls" | "list" | "wait")
            && Path::new(fast::ROOT).is_dir()
        {
            supported(&args)?;
            if verb == "wait"
                && sub.len() == 2
                && let Some(code) = exited::code(&sub[1])
            {
                println!("{code}");
                return Ok(());
            }
            if verb != "wait" {
                return exited::display(&args, sub);
            }
        }
    }
    if gateway::dispatch(&args).await? {
        return Ok(());
    }
    match op {
        "network" if args == ["network", "endpoints"] => endpoints::show().await?,
        "follow" if args.len() == 1 => service::follow().await?,
        "help" | "--help" => println!(
            "Hatch Linux | follow | network endpoints | compose start-parallel PROJECT SERVICE... | dev NAME IMAGE PORT [IDLE_SECONDS] | watch SERVICE DIRECTORY | doctor | daemon | query inventory|native|running|tasks|metrics | builder start|stop|status | backup VOLUME SNAPSHOT | restore SNAPSHOT NEW_VOLUME | clone VOLUME NEW_VOLUME | fork PROJECT | sleep PROJECT | wake PROJECT | rebuild SERVICE | run | ps | compose | build | network | volume | images | logs | stats | exec"
        ),
        "create" if isolated::available(&args) => isolated::create(&args).await?,
        "dev" => dev::run(&args[1..]).await?,
        "watch" => watch::run(&args[1..]).await?,
        "daemon" => service::daemon().await?,
        "session" | "core-session" => {
            service::session(standalone() || op == "core-session").await?
        }
        "query" => service::query(&args[1..]).await?,
        "relay" => {
            let mut socket = UnixStream::connect(CTR).await?;
            let mut stdio = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
            tokio::io::copy_bidirectional(&mut stdio, &mut socket).await?;
        }
        "builder" | "backup" | "restore" | "clone" | "fork" | "sleep" | "wake" | "rebuild"
        | "snapshots" | "import-docker" => projects::run(&args)?,
        _ => {
            supported(&args)?;
            return Err(nerd().args(&args).exec().into());
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope() {
        for a in [
            "--namespace=moby",
            "-nmoby",
            "--address",
            "--data-root=/tmp",
        ] {
            assert!(supported(&["ps".into(), a.into()]).is_err());
        }
        assert!(supported(&["namespace".into(), "remove".into()]).is_err());
        assert!(supported(&["compose".into(), "up".into(), "-d".into()]).is_ok());
    }
}

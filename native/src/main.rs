use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{os::unix::process::CommandExt, path::Path, process::Command};
use tokio::net::UnixStream;
#[path = "../../src/identity.rs"]
mod identity;
#[cfg(feature = "docker-compat")]
use identity::id;
mod core;
mod dev;
mod endpoints;
mod gateway;
#[cfg(feature = "docker-compat")]
#[path = "../../src/inventory.rs"]
mod inventory;
mod isolated;
mod logger;
mod projects;
#[path = "../../src/quick.rs"]
mod quick;
mod service;
mod watch;
#[path = "../../src/wire.rs"]
mod wire;

const BINPATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
fn check(c: &mut Command) -> Result<()> {
    let s = c.status()?;
    ensure!(s.success(), "Command failed: {s}");
    Ok(())
}
fn main() -> Result<()> {
    if std::env::args().next().as_deref() == Some(core::init::TARGET) {
        let a = std::env::args().skip(1).collect::<Vec<_>>();
        std::process::exit(core::init::run(&a));
    }
    if std::env::args().nth(1).as_deref() == Some("core-monitor") {
        let a = std::env::args().collect::<Vec<_>>();
        ensure!(a.len() == 4, "Invalid monitor request");
        return core::monitor(&a[2], &a[3]);
    }
    cli()
}
#[tokio::main(flavor = "current_thread")]
async fn cli() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let restricted = args.first().is_some_and(|v| v == "--core-only");
    if restricted {
        args.remove(0);
    }
    let op = args.first().map(String::as_str).unwrap_or("help");
    if op == "core" {
        return core::run(&args[1..]);
    }
    if gateway::dispatch(&args).await? {
        return Ok(());
    }
    match op {
        "compose" if args.get(1).is_some_and(|v| v == "start-parallel") => {
            service::parallel(&args[2..]).await
        }
        "network" if args == ["network", "endpoints"] => endpoints::show().await,
        "follow" => service::follow().await,
        "dev" => dev::run(&args[1..]).await,
        "watch" => watch::run(&args[1..]).await,
        "daemon" => service::daemon(restricted).await,
        "session" | "core-session" => service::session(restricted || op == "core-session").await,
        "query" => service::query(&args[1..]).await,
        "builder" | "fork" | "sleep" | "wake" | "rebuild" => projects::run(&args),
        "version" | "--version" => {
            println!("Hatch Core {}", env!("CARGO_PKG_VERSION"));
            check(Command::new(isolated::CRUN).arg("--version"))
        }
        "help" | "--help" => {
            println!(
                "Hatch Core | pull | load | build | images | create | run | ps | start | stop | exec | logs | inspect | stats | rm | compose | volume | network | backup | restore | clone | api | system | auth | push | follow | dev | watch | doctor | gateway | domains | insights"
            );
            Ok(())
        }
        _ => {
            let sub = if op == "container" {
                &args[1..]
            } else {
                &args[..]
            };
            if core::dispatch(&args, sub)? {
                Ok(())
            } else {
                core::run(sub)
            }
        }
    }
}

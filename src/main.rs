use anyhow::{Context, Result, bail, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io,
    process::{Child, Command},
    time::{sleep, timeout},
};
mod daemon;
mod docker;
mod host;
mod identity;
mod pipe;
mod quick;
mod runtime;
mod wire;
use identity::id;

const LABEL: &str = "io.mvriu5.hatch.managed";
const API: &str = "/v1.44";

fn managed(labels: &Value) -> bool {
    // Keep containers created by the original Diffy preview accessible.
    labels[LABEL] == "1" || labels["io.rust-engine.managed"] == "1"
}

/// The override runs a worker next to an installed one, for example in tests.
static LINUX: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("HATCH_LINUX")
        .ok()
        .filter(|p| p.starts_with('/'))
        .unwrap_or_else(|| "/opt/hatch/hatch-core-linux".into())
});
fn linux() -> Command {
    let mut c = Command::new(r"C:\Windows\System32\wsl.exe");
    c.args(["-d", "Ubuntu", "-u", "root"]);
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

pub(crate) fn standalone() -> bool {
    std::env::var_os("HATCH_CORE_ONLY").as_deref() == Some(std::ffi::OsStr::new("1"))
}
fn fast_native(args: &[String]) -> Result<bool> {
    if standalone() {
        return Ok(false);
    }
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
async fn native(args: &[String]) -> Result<()> {
    let mut cmd = linux();
    cmd.args(["--exec", &LINUX]);
    if standalone() {
        cmd.arg("--core-only");
    }
    let code = cmd.args(args).status().await?;
    ensure!(code.success(), "Native command failed ({code})");
    Ok(())
}
fn dial() -> Result<Child> {
    Ok(Command::new("wsl.exe")
        .args([
            "-d",
            "Ubuntu",
            "--cd",
            "~",
            "--exec",
            "/usr/bin/docker",
            "--host",
            "unix:///var/run/docker.sock",
            "system",
            "dial-stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?)
}

struct Engine {
    tx: http1::SendRequest<Full<Bytes>>,
    _worker: Child,
}

impl Engine {
    async fn open() -> Result<Self> {
        let mut worker = dial()?;
        let io = io::join(worker.stdout.take().unwrap(), worker.stdin.take().unwrap());
        let (tx, conn) = http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self {
            tx,
            _worker: worker,
        })
    }
    async fn request(&mut self, method: &str, path: &str, body: Value) -> Result<Value> {
        let bytes = if body.is_null() {
            vec![]
        } else {
            serde_json::to_vec(&body)?
        };
        let req = Request::builder()
            .method(method)
            .uri(format!("{API}{path}"))
            .header("Host", "localhost")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(bytes)))?;
        timeout(Duration::from_secs(30), async {
            let response = self.tx.send_request(req).await?;
            let status = response.status();
            let bytes = Limited::new(response.into_body(), 16 * 1024 * 1024)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_bytes();
            ensure!(
                status.is_success(),
                "{status} {}",
                String::from_utf8_lossy(&bytes)
            );
            if bytes.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(serde_json::from_slice(&bytes)?)
            }
        })
        .await?
    }
    async fn connect() -> Result<(Self, Value)> {
        let start = Instant::now();
        loop {
            let attempt = async {
                let mut e = Self::open().await?;
                let info = e.request("GET", "/info", Value::Null).await?;
                Ok::<_, anyhow::Error>((e, info))
            }
            .await;
            match attempt {
                Ok((e, i)) => {
                    verify(&i)?;
                    return Ok((e, i));
                }
                Err(err) if start.elapsed() >= Duration::from_secs(12) => {
                    return Err(err.context("Cannot reach Docker in Ubuntu"));
                }
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        }
    }
    async fn owned(&mut self, name: &str) -> Result<String> {
        validate(name)?;
        let obj = self
            .request("GET", &format!("/containers/{name}/json"), Value::Null)
            .await?;
        ensure!(
            managed(&obj["Config"]["Labels"]),
            "This container is not managed by Hatch"
        );
        id(&obj)
    }
    async fn action(&mut self, op: &str, name: &str) -> Result<()> {
        let key = self.owned(name).await?;
        let path = format!("/containers/{key}");
        match op {
            "rm" => {
                self.request("DELETE", &path, Value::Null).await?;
            }
            "start" | "stop" => {
                self.request("POST", &format!("{path}/{op}"), Value::Null)
                    .await?;
            }
            _ => bail!("Unknown action"),
        }
        println!("{op} {key}");
        Ok(())
    }
    async fn run(&mut self, args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "run NAME IMAGE [COMMAND ...]");
        let name = &args[0];
        validate(name)?;
        let mut config = json!({"Image":args[1],"Labels":{(LABEL):"1"},"HostConfig":{"NetworkMode":"none","ReadonlyRootfs":true,"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges=true"]}});
        if args.len() > 2 {
            config["Cmd"] = json!(&args[2..]);
        }
        let created = self
            .request("POST", &format!("/containers/create?name={name}"), config)
            .await?;
        let key = id(&created)?;
        println!("created {key}");
        self.request("POST", &format!("/containers/{key}/start"), Value::Null)
            .await
            .context(
                "Start failed. Check hatch ps and remove the stopped container with hatch rm NAME.",
            )?;
        println!("started {name}");
        Ok(())
    }
}
fn validate(s: &str) -> Result<()> {
    ensure!(
        (2..=100).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "Invalid container name"
    );
    Ok(())
}
fn verify(v: &Value) -> Result<()> {
    ensure!(
        v["OSType"] == "linux"
            && v["ID"].as_str().is_some_and(|s| !s.is_empty())
            && v["Name"] != "docker-desktop"
            && !v["OperatingSystem"]
                .as_str()
                .unwrap_or("")
                .contains("Docker Desktop"),
        "Expected a standalone Linux backend"
    );
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Some((op, rest)) = args.split_first()
        && op == "core"
        && daemon::core(rest)?
    {
        return Ok(());
    }
    if let [prefix, rest @ ..] = args.as_slice()
        && prefix == "native"
        && fast_native(rest)?
    {
        return Ok(());
    }
    let direct = match args.first().map(String::as_str) {
        Some("native") => &args[1..],
        Some("core" | "network" | "volume" | "images") => &args[..],
        _ => &[],
    };
    if let Some(code) = daemon::exec(direct)? {
        ensure!(code == 0, "Native command failed (exit code: {code})");
        return Ok(());
    }
    cli(args)
}
#[tokio::main(flavor = "current_thread")]
async fn cli(args: Vec<String>) -> Result<()> {
    let op = args.first().map(String::as_str).unwrap_or("help");
    match (op, args.len()) {
        ("core", _) => return native(&args).await,
        ("docker", _) => return docker::run(&args[1..]).await,
        ("native", _) => return native(&args[1..]).await,
        ("doctor", _) => return host::doctor(&args[1..]).await,
        ("https", _) => return host::https(&args[1..]).await,
        ("gateway" | "domains" | "insights", _) => return native(&args).await,
        (
            "dev" | "compose" | "build" | "network" | "volume" | "pull" | "images" | "backup"
            | "clone" | "restore" | "fork" | "sleep" | "wake" | "rebuild" | "snapshots" | "builder",
            _,
        ) => return native(&args).await,
        ("daemon", 2) if args[1] == "--core-only" => return daemon::serve().await,
        ("daemon", 1) => return daemon::serve().await,
        ("client", 2..=4) => return daemon::client(&args[1..]).await,
        ("tasks" | "running" | "watch", 1) => {
            return runtime::show(op == "running", op == "watch").await;
        }
        ("bench", 1) => return runtime::bench().await,
        ("serve" | "status" | "ps", 1) | ("start" | "stop" | "rm", 2) | ("run", 3..) => {}
        ("help" | "--help", _) => {
            println!(
                "Gateway: hatch gateway | domains | sleep | wake | https | insights | doctor. See docs/gateway.md."
            );
            println!(
                "hatch core pull|load|import|build|create|run|start|ps|stop|rm|network|volume|compose|backup|clone|restore | docker COMMAND | native help | dev NAME IMAGE PORT [IDLE_SECONDS] | doctor | compose | build | network | volume | daemon [--core-only] | client inventory|running|native|tasks|metrics|start ID|shutdown | status | tasks | watch | bench | running | ps | serve | run NAME IMAGE [COMMAND ...] | start NAME | stop NAME | rm NAME"
            );
            return Ok(());
        }
        _ => bail!("Check the arguments with hatch help"),
    }
    let start = Instant::now();
    let (mut e, i) = Engine::connect().await?;
    match op {
        "status" => println!(
            "Ubuntu WSL | Docker {} | {} | {} running | {} ms",
            i["ServerVersion"],
            i["ID"],
            i["ContainersRunning"],
            start.elapsed().as_millis()
        ),
        "serve" => pipe::serve().await?,
        "ps" => {
            let all = e
                .request("GET", "/containers/json?all=1", Value::Null)
                .await?;
            for c in all.as_array().context("Missing container list")? {
                if managed(&c["Labels"]) {
                    println!("{} {} {}", c["Names"][0], c["Image"], c["State"]);
                }
            }
        }
        "run" => e.run(&args[1..]).await?,
        _ => e.action(op, &args[1]).await?,
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn management_labels() {
        assert!(managed(&json!({(LABEL):"1"})));
        assert!(managed(&json!({"io.rust-engine.managed":"1"})));
        assert!(!managed(&json!({(LABEL):"0"})));
        assert!(!managed(&Value::Null));
    }
    #[test]
    fn names() {
        for s in ["", "a", "/path", "a?force=1", "../x", "a b", "-v", "%00"] {
            assert!(validate(s).is_err())
        }
        assert!(validate("rust-test.1").is_ok());
    }
    #[test]
    fn ids() {
        assert!(id(&json!({"Id":"abc"})).is_err());
        assert!(id(&json!({"Id":"a".repeat(64)})).is_ok());
    }
    #[test]
    fn backend() {
        let mut v = json!({"OSType":"linux","ID":"test","Name":"ubuntu"});
        assert!(verify(&v).is_ok());
        v["OperatingSystem"] = json!("Docker Desktop");
        assert!(verify(&v).is_err());
    }
}

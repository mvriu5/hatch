use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::sync::{Mutex, Semaphore};
/// The override lets a second instance run beside the installed service. The
/// pipe keeps the same user-only access rules under every name.
static NAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let name = std::env::var("HATCH_PIPE").unwrap_or_default();
    let valid = (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    format!(
        r"\\.\pipe\{}",
        if valid { &name } else { "wsl-inventory-v1" }
    )
});
const LIMIT: usize = 16 * 1024 * 1024;

struct Session {
    _worker: Child,
    input: tokio::process::ChildStdin,
    output: tokio::process::ChildStdout,
}
impl Session {
    async fn open() -> Result<Self> {
        let mut child = linux()
            .args(["--cd", "/", "--exec", &LINUX, "session"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut instance = Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            _worker: child,
        };
        ensure!(
            instance.request("ping").await?["ready"] == true,
            "Linux worker unavailable"
        );
        Ok(instance)
    }
    async fn request(&mut self, cmd: &str) -> Result<Value> {
        ensure!(!cmd.contains(['\r', '\n']), "Invalid request");
        self.input.write_all(format!("{cmd}\n").as_bytes()).await?;
        let size = self.output.read_u32_le().await? as usize;
        ensure!(size <= LIMIT, "Invalid response");
        let mut raw = vec![0; size];
        self.output.read_exact(&mut raw).await?;
        Ok(serde_json::from_slice(&raw)?)
    }
}

// Reconnect after WSL exits. Never replay a request that could have changed state.
fn read_only(cmd: &str) -> bool {
    matches!(
        cmd,
        "ping" | "inventory" | "running" | "native" | "metrics" | "tasks" | "gateway" | "doctor"
    ) || cmd.starts_with("insights ")
}
async fn request(session: &Mutex<Option<Session>>, cmd: &str) -> Result<Value> {
    let mut guard = session.lock().await;
    let mut active = match guard.take() {
        Some(s) => s,
        None => Session::open().await?,
    };
    let result = match active.request(cmd).await {
        Ok(value) => value,
        Err(_) if read_only(cmd) => {
            active = Session::open().await?;
            active.request(cmd).await?
        }
        Err(e) => return Err(e),
    };
    *guard = Some(active);
    Ok(result)
}

async fn process(
    mut pipe: NamedPipeServer,
    session: Arc<Mutex<Option<Session>>>,
    stop: tokio::sync::mpsc::Sender<()>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(97);
    let mut reader = tokio::io::BufReader::with_capacity(97, &mut pipe);
    if !wire::command(&mut reader, &mut buf).await? {
        return Ok(());
    }
    let cmd = std::str::from_utf8(&buf)?;
    let result = if cmd == "shutdown" {
        json!({"stopped":true})
    } else {
        match request(&session, cmd).await {
            Ok(v) => v,
            Err(e) => json!({"error":e.to_string()}),
        }
    };
    wire::reply(&mut pipe, &result, LIMIT).await?;
    // Wait for the client to consume the reply before dropping the pipe.
    let _ = timeout(Duration::from_secs(2), pipe.read_u8()).await;
    if cmd == "shutdown" {
        let _ = stop.send(()).await;
    }
    Ok(())
}

pub async fn serve() -> Result<()> {
    let acl = pipe::descriptor()?;
    let mut listener = pipe::listen(&NAME, true, &acl)?;
    let shared = Arc::new(Mutex::new(Some(
        timeout(Duration::from_secs(40), Session::open()).await??,
    )));
    let slots = Arc::new(Semaphore::new(12));
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    loop {
        tokio::select! {
            _=rx.recv()=>return Ok(()),
            _=tokio::signal::ctrl_c()=>return Ok(()),
            result=listener.connect()=>result?,
        }
        let stream = std::mem::replace(&mut listener, pipe::listen(&NAME, false, &acl)?);
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let state = shared.clone();
            let notify = tx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = timeout(Duration::from_secs(35), process(stream, state, notify)).await;
            });
        }
    }
}
pub async fn ask(cmd: &str) -> Result<Value> {
    exchange(connect()?, cmd).await
}
pub async fn client(args: &[String]) -> Result<()> {
    let cmd = args.join(" ");
    ensure!(!cmd.contains(['\r', '\n']), "Invalid command");
    let response = exchange(connect()?, &cmd).await?;
    if cmd == "running" {
        for key in response["ids"].as_array().context("Missing IDs")? {
            println!("{}", key.as_str().context("Missing ID")?);
        }
    } else {
        println!("{response}")
    }
    Ok(())
}

type Pipe = tokio::net::windows::named_pipe::NamedPipeClient;
fn connect() -> std::io::Result<Pipe> {
    ClientOptions::new()
        .security_qos_flags(0x00100000)
        .open(NAME.as_str())
}

// Fall back only before sending any bytes. A disconnected reply may mean
// the operation succeeded, so the caller must never replay it.
pub async fn try_start(key: &str) -> Result<bool> {
    let Ok(stream) = connect() else {
        return Ok(false);
    };
    let by_name = identity::routable_name(key);
    let op = if by_name {
        "native-start-name"
    } else {
        "native-start"
    };
    let reply = exchange(stream, &format!("{op} {key}")).await?;
    if by_name && reply["unsupported"] == true {
        return Ok(false);
    }
    ensure!(reply["started"] == key, "Unexpected native start reply");
    println!("{key}");
    Ok(true)
}

pub async fn try_kill(key: &str) -> Result<bool> {
    let Ok(stream) = connect() else {
        return Ok(false);
    };
    let reply = exchange(stream, &format!("native-kill {key}")).await?;
    // The worker may explicitly decline before sending a signal.
    if reply["unsupported"] == true {
        return Ok(false);
    }
    ensure!(reply["killed"] == key, "Unexpected native kill reply");
    println!("{key}");
    Ok(true)
}

async fn exchange(mut stream: Pipe, cmd: &str) -> Result<Value> {
    let response = timeout(Duration::from_secs(40), async {
        stream.write_all(format!("{cmd}\n").as_bytes()).await?;
        let len = stream.read_u32_le().await? as usize;
        ensure!(len <= LIMIT, "Invalid response");
        let mut data = vec![0; len];
        stream.read_exact(&mut data).await?;
        Ok::<Value, anyhow::Error>(serde_json::from_slice(&data)?)
    })
    .await??;
    if let Some(e) = response["error"].as_str() {
        bail!("{e}")
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_replay_mutations() {
        for op in [
            "native-kill abc",
            "native-start abc",
            "native-start-name web",
            "start abc",
            "stop",
            "shutdown",
            "anything",
        ] {
            assert!(!read_only(op));
        }
        for op in [
            "inventory",
            "tasks",
            "running",
            "native",
            "gateway",
            "insights 3600 demo",
        ] {
            assert!(read_only(op));
        }
    }
}

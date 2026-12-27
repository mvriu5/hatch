use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::sync::{Mutex, Semaphore};
/// The override lets a second instance run beside the installed service. The
/// pipe keeps the same user-only access rules under every name.
static NAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let name = std::env::var("HATCH_PIPE").unwrap_or_default();
    let suffix = pipe_suffix(&name, &DISTRO);
    format!(r"\\.\pipe\{suffix}")
});

fn pipe_suffix(name: &str, distro: &str) -> String {
    if valid_pipe(name) {
        name.to_owned()
    } else if distro.eq_ignore_ascii_case("Ubuntu") {
        "wsl-inventory-v1".into()
    } else {
        format!("wsl-inventory-v1-{distro}")
    }
}
fn valid_pipe(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
/// A custom worker must never mutate containers via the installed daemon.
pub fn shared_worker() -> bool {
    !std::env::var_os("HATCH_LINUX").is_some_and(|v| !v.is_empty())
        || std::env::var("HATCH_PIPE").is_ok_and(|s| valid_pipe(&s))
}
pub fn running_count() -> Result<Option<usize>> {
    if !shared_worker() {
        return Ok(None);
    }
    let Some(reply) = sync_request("core-running", &[])? else {
        return Ok(None);
    };
    Ok(Some(
        reply["ids"].as_array().context("Missing Core IDs")?.len(),
    ))
}
const LIMIT: usize = 16 * 1024 * 1024;

// Coalesce bursts from concurrent UI readers. Never retain errors or large frames.
#[derive(Default)]
struct Burst(Option<(String, Instant, Arc<Vec<u8>>)>);
impl Burst {
    fn lookup(&mut self, cmd: &str) -> Option<Arc<Vec<u8>>> {
        if !read_only(cmd) {
            self.0 = None;
        }
        let (key, when, frame) = self.0.as_ref()?;
        (key == cmd && when.elapsed() < Duration::from_millis(10)).then(|| frame.clone())
    }
    fn remember(&mut self, cmd: &str, frame: &Arc<Vec<u8>>) {
        if matches!(cmd, "tasks" | "native" | "inventory")
            && frame.len() <= 256 * 1024
            && frame.get(4..).is_some_and(|data| {
                data.starts_with(br#"{"tasks":"#) || data.starts_with(br#"{"items":"#)
            })
        {
            self.0 = Some((cmd.to_owned(), Instant::now(), frame.clone()));
        }
    }
}
struct Session {
    burst: Burst,
    _worker: Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::BufReader<tokio::process::ChildStdout>,
}
impl Session {
    async fn open() -> Result<Self> {
        let mut child = linux()
            .args(["--cd", "/", "--exec", &LINUX, "core-session"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut instance = Self {
            burst: Burst::default(),
            input: child.stdin.take().unwrap(),
            // A small worker reply usually arrives in one read, including the
            // length prefix. Avoid a second WSL pipe completion per operation.
            output: tokio::io::BufReader::with_capacity(4096, child.stdout.take().unwrap()),
            _worker: child,
        };
        ensure!(
            serde_json::from_slice::<Value>(&instance.request("ping", &[]).await?[4..])?["ready"]
                == true,
            "Linux worker unavailable"
        );
        Ok(instance)
    }
    async fn request(&mut self, cmd: &str, body: &[u8]) -> Result<Arc<Vec<u8>>> {
        if let Some(hit) = self.burst.lookup(cmd)
            && self._worker.try_wait()?.is_none()
        {
            return Ok(hit);
        }
        ensure!(!cmd.contains(['\r', '\n']), "Invalid request");
        let frame = [cmd.as_bytes(), b"\n", body].concat();
        self.input.write_all(&frame).await?;
        let size = self.output.read_u32_le().await? as usize;
        ensure!(size <= LIMIT, "Invalid response");
        let mut raw = vec![0; size + 4];
        raw[..4].copy_from_slice(&(size as u32).to_le_bytes());
        self.output.read_exact(&mut raw[4..]).await?;
        let frame = Arc::new(raw);
        self.burst.remember(cmd, &frame);
        Ok(frame)
    }
}

// Reconnect after WSL exits. Never replay a request that could have changed state.
fn read_only(cmd: &str) -> bool {
    matches!(
        cmd,
        "ping"
            | "features"
            | "inventory"
            | "running"
            | "native"
            | "metrics"
            | "tasks"
            | "core-running"
            | "gateway"
            | "doctor"
    ) || cmd.starts_with("insights ")
}
async fn request(session: &Mutex<Option<Session>>, cmd: &str, body: &[u8]) -> Result<Arc<Vec<u8>>> {
    let mut guard = session.lock().await;
    let mut active = match guard.take() {
        Some(s) => s,
        None => Session::open().await?,
    };
    let result = match active.request(cmd, body).await {
        Ok(value) => value,
        Err(_) if read_only(cmd) => {
            active = Session::open().await?;
            active.request(cmd, body).await?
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
    let mut body = vec![];
    if let Some(size) = cmd.strip_prefix("core-exec ") {
        let size: usize = size.parse()?;
        ensure!(size <= wire::BODY, "Oversized request");
        body.resize(size, 0);
        reader.read_exact(&mut body).await?;
    }
    if cmd == "shutdown" {
        wire::reply(&mut pipe, &json!({"stopped":true}), LIMIT).await?;
    } else {
        match request(&session, cmd, &body).await {
            Ok(frame) if matches!(cmd, "metrics" | "features") => {
                let mut report: Value = serde_json::from_slice(&frame[4..])?;
                report["windowsPid"] = json!(std::process::id());
                wire::reply(&mut pipe, &report, LIMIT).await?;
            }
            Ok(frame) => pipe.write_all(&frame).await?,
            Err(e) => wire::reply(&mut pipe, &json!({"error":e.to_string()}), LIMIT).await?,
        }
    }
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
    let cmd = match args {
        [a] if a == "inventory" => "native".into(),
        [a] if a == "running" => "core-running".into(),
        [a, key] if a == "start" && (identity::full_id(key) || identity::routable_name(key)) => {
            format!("core-start {key}")
        }
        _ => {
            let raw = args.join(" ");
            ensure!(
                !matches!(
                    raw.split_whitespace().next(),
                    Some("start" | "inventory" | "running")
                ),
                "Invalid client arguments"
            );
            raw
        }
    };
    ensure!(!cmd.contains(['\r', '\n']), "Invalid command");
    let response = exchange(connect()?, &cmd).await?;
    if cmd == "core-running" {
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
pub fn core(args: &[String]) -> Result<bool> {
    let cmd = match args {
        [op] if op == "running" => "core-running".to_string(),
        [op, key]
            if matches!(op.as_str(), "start" | "kill" | "stop")
                && (identity::full_id(key) || identity::routable_name(key)) =>
        {
            format!("core-{op} {key}")
        }
        _ => return Ok(false),
    };
    let Some(reply) = sync_request(&cmd, &[])? else {
        return Ok(false);
    };
    if reply["declined"] == true {
        return Ok(false);
    }
    if cmd == "core-running" {
        for id in reply["ids"].as_array().context("Expected Core IDs")? {
            println!("{}", id.as_str().context("Bad Core ID")?)
        }
    } else {
        ensure!(reply["core"] == args[1], "Unexpected Core reply");
        println!("{}", args[1]);
    }
    Ok(true)
}

/// Run a short command in the worker of the service. None means that it did
/// not run and needs its own WSL process.
pub fn exec(args: &[String]) -> Result<Option<i64>> {
    use std::io::Write;
    let Some(kind) = quick::kind(args) else {
        return Ok(None);
    };
    // Compose files can use variables that only a direct call passes on.
    let shared = std::env::var("WSLENV").unwrap_or_default();
    if args.iter().any(|a| a == "compose")
        && shared
            .split(':')
            .any(|v| !v.is_empty() && !v.starts_with("WT_"))
    {
        return Ok(None);
    }
    let Some(cwd) = std::env::current_dir()
        .ok()
        .and_then(|d| d.to_str().map(String::from))
    else {
        return Ok(None);
    };
    let body = serde_json::to_vec(&json!({"args":args,"cwd":cwd}))?;
    if body.len() > wire::BODY {
        return Ok(None);
    }
    // Service and worker may have different versions after an update. Both have
    // to know this request before it is sent.
    let ready = matches!(sync_request("features", &[]), Ok(Some(f))
        if f["exec"] == true
            && f["windowsPid"].is_u64()
            && f["coreOnly"] == true);
    if !ready {
        return Ok(None);
    }
    let reply = match sync_request(&format!("core-exec {}", body.len()), &body) {
        Ok(Some(reply)) => reply,
        Ok(None) => return Ok(None),
        Err(_) if kind == quick::Kind::Read => return Ok(None),
        Err(e) => {
            return Err(e.context("The command may have finished. Check it with hatch core ps -a"));
        }
    };
    if reply["declined"] == true {
        return Ok(None);
    }
    let text = |key: &str| reply[key].as_str().context("Invalid command output");
    std::io::stdout().write_all(text("stdout")?.as_bytes())?;
    std::io::stdout().flush()?;
    std::io::stderr().write_all(text("stderr")?.as_bytes())?;
    Ok(Some(reply["code"].as_i64().context("Missing exit code")?))
}

fn sync_request(cmd: &str, body: &[u8]) -> Result<Option<Value>> {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    // The server enforces a 35s session deadline. No async reactor or WSL
    // process is needed for one bounded request to the local worker.
    let Ok(mut stream) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(0x00100000)
        .open(NAME.as_str())
    else {
        return Ok(None);
    };
    stream.write_all(&[cmd.as_bytes(), b"\n", body].concat())?;
    // Small replies normally arrive as a single pipe frame.
    let reply = read_reply(stream)?;
    if let Some(message) = reply["error"].as_str() {
        bail!("{message}")
    }
    Ok(Some(reply))
}
// Read the header and common short replies into one stack buffer. A stream
// may split the header at any byte boundary. Never resend an accepted command.
fn read_reply(mut stream: impl std::io::Read) -> Result<Value> {
    let mut frame = [0u8; 1024];
    let count = stream.read(&mut frame)?;
    if count < 4 {
        stream.read_exact(&mut frame[count..4])?;
    }
    let size = u32::from_le_bytes(frame[..4].try_into()?) as usize;
    ensure!((1..=LIMIT).contains(&size), "Invalid response length");
    let buffered = count.saturating_sub(4);
    ensure!(buffered <= size, "Unexpected trailing response");
    if size <= frame.len() - 4 {
        stream.read_exact(&mut frame[4 + buffered..4 + size])?;
        return Ok(serde_json::from_slice(&frame[4..4 + size])?);
    }
    let mut body = vec![0; size];
    body[..buffered].copy_from_slice(&frame[4..4 + buffered]);
    stream.read_exact(&mut body[buffered..])?;
    Ok(serde_json::from_slice(&body)?)
}
pub fn try_start(key: &str) -> Result<bool> {
    let by_name = identity::routable_name(key);
    let op = if by_name {
        "native-start-name"
    } else {
        "native-start"
    };
    let Some(reply) = sync_request(&format!("{op} {key}"), &[])? else {
        return Ok(false);
    };
    if by_name && reply["unsupported"] == true {
        return Ok(false);
    }
    ensure!(reply["started"] == key, "Unexpected native start reply");
    println!("{key}");
    Ok(true)
}

pub fn try_kill(key: &str) -> Result<bool> {
    let Some(reply) = sync_request(&format!("native-kill {key}"), &[])? else {
        return Ok(false);
    };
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
    fn alternate_distros_use_separate_pipes() {
        assert_eq!(pipe_suffix("", "Ubuntu"), "wsl-inventory-v1");
        assert_eq!(pipe_suffix("", "Hatch"), "wsl-inventory-v1-Hatch");
        assert_eq!(pipe_suffix("test-pipe", "Hatch"), "test-pipe");
        assert!(!valid_pipe("a/b"));
    }
    #[test]
    fn split_and_large_replies() {
        use std::io::Read;
        for n in [2, 1020, 4096] {
            let data = json!({"data":"x".repeat(n)});
            let bytes = serde_json::to_vec(&data).unwrap();
            let frame = [(bytes.len() as u32).to_le_bytes().as_slice(), &bytes].concat();
            for k in 0..8 {
                assert_eq!(
                    read_reply(Read::chain(&frame[..k], &frame[k..])).unwrap(),
                    data
                );
            }
            assert!(read_reply(&frame[..frame.len() - 1]).is_err());
        }
        assert!(read_reply(&[255u8; 4][..]).is_err());
    }
    #[test]
    fn bursts_are_bounded() {
        let mut cache = Burst::default();
        let data = Arc::new(br#"xxxx{"tasks":[]}"#.to_vec());
        cache.remember("tasks", &data);
        assert!(cache.lookup("tasks").is_some());
        assert!(cache.lookup("native").is_none());
        cache.lookup("native-start x");
        assert!(cache.lookup("tasks").is_none());
        cache.remember("tasks", &data);
        cache.0.as_mut().unwrap().1 -= Duration::from_secs(1);
        assert!(cache.lookup("tasks").is_none());
        cache.remember("tasks", &Arc::new(br#"xxxx{"error":"offline"}"#.to_vec()));
        assert!(cache.lookup("tasks").is_none());
    }
    #[test]
    fn never_replay_mutations() {
        for op in [
            "core-exec 12",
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

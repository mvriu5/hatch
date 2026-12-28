//! Bounded execution handles and Docker multiplexed or raw terminal streams.
#[path = "core_api_follow.rs"]
mod follow;
#[path = "core_api_pty.rs"]
mod pty;
pub(super) fn wait(id: String, cond: &str) -> Result<Reply> {
    follow::wait(id, cond)
}
use super::*;
use std::sync::LazyLock;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, Command as Process},
    sync::mpsc::Sender,
};

#[derive(Deserialize, Debug, Default)]
#[serde(default, deny_unknown_fields, rename_all = "PascalCase")]
struct Create {
    attach_stdout: bool,
    attach_stderr: bool,
    attach_stdin: bool,
    tty: bool,
    privileged: bool,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    working_dir: Option<String>,
    detach_keys: Option<String>,
    user: Option<String>,
    console_size: Option<[u32; 2]>,
}

impl Create {
    fn validate(&self) -> Result<()> {
        ensure!(!self.privileged, "Privileged execution is not supported");
        if let Some(size) = self.console_size {
            ensure!(self.tty, "ConsoleSize requires Tty");
            pty::validate(size)?;
        }
        ensure!(
            self.user.as_deref().unwrap_or_default().is_empty(),
            "Exec must use the container user"
        );
        ensure!(
            self.detach_keys.as_deref().unwrap_or_default().is_empty(),
            "Custom detach keys are not supported"
        );
        let cmd = self.cmd.as_ref().context("Expected Cmd")?;
        ensure!(
            cmd.first().is_some_and(|a| !a.is_empty()) && cmd.iter().all(|a| !a.contains('\0')),
            "Invalid Cmd"
        );
        for e in self.env.iter().flatten() {
            ensure!(
                e.split_once('=').is_some_and(|(k, _)| !k.is_empty()) && !e.contains('\0'),
                "Expected KEY=value"
            );
        }
        if let Some(wd) = &self.working_dir {
            ensure!(
                (wd.is_empty() || wd.starts_with('/')) && !wd.contains('\0'),
                "Expected absolute working directory"
            );
        }
        Ok(())
    }
    fn process(&self, id: &str) -> Process {
        let mut cmd = Process::from(crun());
        cmd.args(["exec", "--no-new-privs"]);
        if self.tty {
            cmd.arg("--tty");
        }
        for env in self.env.iter().flatten() {
            cmd.arg("--env").arg(env);
        }
        if let Some(wd) = self.working_dir.as_deref().filter(|s| !s.is_empty()) {
            cmd.arg("--cwd").arg(wd);
        }
        cmd.arg(id).args(self.cmd.iter().flatten());
        cmd
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "PascalCase")]
struct Start {
    detach: bool,
    tty: bool,
    console_size: Option<[u32; 2]>,
}
struct Entry {
    container: String,
    spec: Option<Create>,
    when: Instant,
    exit: Option<i32>,
    terminal: Option<std::sync::Weak<pty::Terminal>>,
}
type Sessions = BTreeMap<String, Entry>;
static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);
fn sessions() -> std::sync::MutexGuard<'static, Sessions> {
    let mut sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    sessions.retain(|_, s| {
        (s.spec.is_none() && s.exit.is_none()) || s.when.elapsed() < Duration::from_secs(600)
    });
    sessions
}

fn allocate(id: String, spec: Create) -> Result<Reply> {
    spec.validate()?;
    let key = random_id()?;
    let mut all = sessions();
    if all.len() >= 256 {
        let old = all
            .iter()
            .filter(|(_, v)| v.exit.is_some())
            .min_by_key(|(_, v)| v.when)
            .map(|(key, _)| key.clone());
        let Some(old) = old else {
            return Ok(error(429, "Too many active or pending executions"));
        };
        all.remove(&old);
    }
    all.insert(
        key.clone(),
        Entry {
            container: id,
            spec: Some(spec),
            when: Instant::now(),
            exit: None,
            terminal: None,
        },
    );
    Ok(reply(201, json!({"Id":key})))
}

fn frame(channel: u8, bytes: &[u8]) -> Bytes {
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.extend_from_slice(&[channel, 0, 0, 0]);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    Bytes::from(buf)
}

async fn pump(mut reader: impl tokio::io::AsyncRead + Unpin, channel: u8, tx: Sender<Bytes>) {
    let mut buf = [0u8; 16384];
    loop {
        let n = tokio::select! {
            _=tx.closed()=>break,
            result=reader.read(&mut buf)=>match result {Ok(n)=>n,Err(_)=>break},
        };
        if n == 0 || tx.send(frame(channel, &buf[..n])).await.is_err() {
            break;
        }
    }
}

fn upgraded(req: &Request<Incoming>) -> bool {
    req.headers()
        .get("upgrade")
        .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"tcp"))
        && req
            .headers()
            .get("connection")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
            })
}

// HTTP connections release their ordinary server slots as soon as Hyper
// upgrades them. Keep a separate cap until the streams themselves close.
static UPGRADE_LIMIT: Semaphore = Semaphore::const_new(32);
type UpgradeSlot = std::sync::Arc<tokio::sync::SemaphorePermit<'static>>;

enum Input {
    Pipe(ChildStdin),
    Container(PathBuf),
    Terminal(std::sync::Arc<pty::Terminal>),
}
fn connect(req: &mut Request<Incoming>, stdin: Option<Input>) -> (Sender<Bytes>, Reply) {
    let (tx, mut res) = if upgraded(req) {
        let slot = req.extensions_mut().remove::<UpgradeSlot>();
        let on = hyper::upgrade::on(req);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(8);
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(Ok(conn)) = timeout(Duration::from_secs(10), on).await else {
                return;
            };
            let (mut read, mut write) = tokio::io::split(TokioIo::new(conn));
            let downstream = async {
                while let Some(data) = rx.recv().await {
                    if write.write_all(&data).await.is_err() {
                        break;
                    }
                }
                let _ = write.shutdown().await;
            };
            let upstream = async {
                match stdin {
                    Some(Input::Container(dir)) => {
                        let _ = follow::stdin(&dir, &mut read).await;
                    }
                    Some(Input::Pipe(mut input)) => {
                        let _ = tokio::io::copy(&mut read, &mut input).await;
                    }
                    Some(Input::Terminal(pty)) => {
                        let _ = pty.input(&mut read).await;
                    }
                    None => {
                        let _ = tokio::io::copy(&mut read, &mut tokio::io::sink()).await;
                    }
                }
                // EOF on a half-closed stream still permits receiving output.
                std::future::pending::<()>().await
            };
            tokio::select! {_=downstream=>(),_=upstream=>(),_=tokio::time::sleep(Duration::from_secs(3600))=>()}
        });
        let mut out = Response::new(empty_body());
        *out.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        out.headers_mut()
            .insert("connection", "Upgrade".parse().unwrap());
        out.headers_mut().insert("upgrade", "tcp".parse().unwrap());
        (tx, out)
    } else {
        stream()
    };
    res.headers_mut().insert(
        "content-type",
        "application/vnd.docker.multiplexed-stream".parse().unwrap(),
    );
    (tx, res)
}

fn start(req: &mut Request<Incoming>, key: &str, options: Start) -> Result<Reply> {
    if let Some(size) = options.console_size {
        ensure!(options.tty, "ConsoleSize requires Tty");
        pty::validate(size)?;
    }
    let (id, spec) = {
        let mut all = sessions();
        let Some(entry) = all.get_mut(key) else {
            return Ok(error(404, "Unknown execution"));
        };
        let Some(spec) = &entry.spec else {
            return Ok(error(409, "Execution already started"));
        };
        ensure!(
            !spec.attach_stdin || (!options.detach && upgraded(req)),
            "Exec stdin requires a TCP upgrade"
        );
        ensure!(spec.tty == options.tty, "Mismatched Tty at exec start");
        ensure!(!spec.tty || !options.detach, "Detached TTY is unsupported");
        (entry.container.clone(), entry.spec.take().unwrap())
    };
    let mut cmd = spec.process(&id);
    let pipe = |yes| {
        if yes && !options.detach {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };
    let terminal = if spec.tty {
        match pty::Terminal::prepare(
            &mut cmd,
            options
                .console_size
                .or(spec.console_size)
                .unwrap_or([24, 80]),
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                sessions().remove(key);
                return Ok(error(500, &e.to_string()));
            }
        }
    } else {
        cmd.stdin(pipe(spec.attach_stdin))
            .stdout(pipe(spec.attach_stdout))
            .stderr(pipe(spec.attach_stderr));
        None
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            sessions().remove(key);
            return Ok(error(500, &e.to_string()));
        }
    };
    drop(cmd);
    let (sender, res) = if let Some(terminal) = terminal {
        if let Some(entry) = sessions().get_mut(key) {
            entry.terminal = Some(std::sync::Arc::downgrade(&terminal));
        }
        let (tx, mut res) = connect(
            req,
            spec.attach_stdin.then(|| Input::Terminal(terminal.clone())),
        );
        res.headers_mut().insert(
            "content-type",
            "application/vnd.docker.raw-stream".parse().unwrap(),
        );
        let sink = tx.clone();
        tokio::spawn(async move {
            terminal
                .output(sink, spec.attach_stdout || spec.attach_stderr)
                .await;
        });
        (Some(tx), res)
    } else if options.detach {
        (None, reply(200, Value::Null))
    } else {
        let (tx, res) = connect(req, child.stdin.take().map(Input::Pipe));
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump(out, 1, tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, 2, tx.clone()));
        }
        (Some(tx), res)
    };
    let key = key.to_owned();
    tokio::spawn(async move {
        let code = child
            .wait()
            .await
            .ok()
            .and_then(|s| s.code())
            .unwrap_or(255);
        if let Some(entry) = sessions().get_mut(&key) {
            entry.exit = Some(code);
            entry.when = Instant::now();
        }
        drop(sender);
    });
    Ok(res)
}

fn output(req: &mut Request<Incoming>, id: String, attach: bool) -> Result<Reply> {
    let mut query: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()) {
        ensure!(
            query.insert(k.into_owned(), v.into_owned()).is_none(),
            "Duplicate query parameter"
        );
    }
    let yes = |key: &str, def| match query.get(key).map(String::as_str) {
        Some("1" | "true") => Ok(true),
        Some("0" | "false") => Ok(false),
        None => Ok(def),
        _ => Err(anyhow::anyhow!("Invalid boolean {key}")),
    };
    ensure!(
        query.keys().all(|k| matches!(
            k.as_str(),
            "stdout"
                | "stderr"
                | "stdin"
                | "logs"
                | "stream"
                | "follow"
                | "tail"
                | "timestamps"
                | "since"
                | "until"
                | "details"
                | "detachKeys"
        )),
        "Unsupported log filter"
    );
    ensure!(
        !yes("details", false)? && query.get("detachKeys").is_none_or(String::is_empty),
        "Custom detach keys and details are unsupported"
    );
    let stdin = yes("stdin", false)?;
    let stdout = yes("stdout", true)?;
    let stderr = yes("stderr", true)?;
    let timestamps = yes("timestamps", false)?;
    let since = query
        .get("since")
        .map(|s| follow::bound(s))
        .transpose()?
        .unwrap_or(0);
    let until = query
        .get("until")
        .map(|s| follow::bound(s))
        .transpose()?
        .unwrap_or(u64::MAX);
    ensure!(stdout || stderr || stdin, "Select at least one stream");
    let follow = if attach {
        yes("stream", true)?
    } else {
        yes("follow", false)?
    };
    let dir = Path::new(BASE).join(&id);
    let fresh = attach && follow && !dir.join("output").exists();
    let tail = if attach && !yes("logs", false)? && !fresh {
        Some(0)
    } else {
        query
            .get("tail")
            .filter(|s| s.as_str() != "all")
            .map(|s| s.parse::<usize>())
            .transpose()?
    };
    let input = if stdin {
        ensure!(
            attach && follow && upgraded(req),
            "Container stdin requires streaming attach with HTTP upgrade"
        );
        ensure!(
            read(&dir.join("meta"))?["StdinOpen"] == true,
            "Container was created without OpenStdin"
        );
        Some(Input::Container(dir.clone()))
    } else {
        None
    };
    if dir.join("api-logs").exists() {
        let options = follow::Options {
            stdout,
            stderr,
            timestamps,
            since,
            until,
            follow,
            tail,
        };
        let reader = api_io::Cursor::new(&dir, tail == Some(0))?;
        let (tx, res) = connect(req, input);
        std::thread::Builder::new()
            .name("api-output".into())
            .spawn(move || {
                if let Err(e) = options.run(&dir, reader, &tx) {
                    let _ =
                        tx.blocking_send(frame(2, format!("Error reading logs: {e}\n").as_bytes()));
                }
            })?;
        return Ok(res);
    }
    ensure!(
        stdout && !timestamps && since == 0 && until == u64::MAX,
        "Legacy Core logs only support merged output without timestamps"
    );
    let (tx, res) = connect(req, input);
    tokio::spawn(async move {
        // Docker run attaches before starting a newly created container.
        if fresh {
            let begin = Instant::now();
            let mut changes = events::AsyncChanges::new(&dir);
            while !dir.join("state").exists() {
                if !dir.is_dir() || begin.elapsed() > Duration::from_secs(60) || tx.is_closed() {
                    return;
                }
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = changes.wait(Duration::from_secs(1)) => {}
                }
            }
        }
        let mut cmd = Process::new("/proc/self/exe");
        cmd.args(["core", "logs"]);
        if let Some(lines) = tail {
            cmd.arg("--tail").arg(lines.to_string());
        }
        if follow {
            cmd.arg("--follow");
        }
        cmd.arg(&id)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            let _ = tx.send(frame(2, b"Could not open Core logs\n")).await;
            return;
        };
        if let Some(out) = child.stdout.take() {
            pump(out, 1, tx.clone()).await;
        }
        if tx.is_closed() {
            let _ = child.kill().await;
        }
        if !child.wait().await.is_ok_and(|status| status.success()) {
            let _ = tx
                .send(frame(2, b"Core log reader stopped unexpectedly\n"))
                .await;
        }
    });
    Ok(res)
}

fn resize(key: &str, query: &str) -> Result<Reply> {
    let mut size = [0, 0];
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match k.as_ref() {
            "h" => 0,
            "w" => 1,
            _ => anyhow::bail!("Expected h and w"),
        };
        ensure!(size[slot] == 0, "Duplicate terminal dimension");
        size[slot] = v.parse::<u32>()?;
        ensure!(size[slot] > 0, "Invalid terminal dimension");
    }
    pty::validate(size)?;
    let mut entries = sessions();
    let Some(entry) = entries.get_mut(key) else {
        return Ok(error(404, "Unknown execution"));
    };
    if let Some(spec) = &mut entry.spec
        && spec.tty
    {
        spec.console_size = Some(size);
    } else if entry.exit.is_none()
        && let Some(master) = entry.terminal.as_ref().and_then(std::sync::Weak::upgrade)
    {
        master.resize(size)?;
    } else {
        return Ok(error(409, "No active terminal"));
    }
    Ok(reply(200, Value::Null))
}

async fn dispatch(mut req: Request<Incoming>) -> Result<Reply> {
    if upgraded(&req) {
        let Ok(slot) = UPGRADE_LIMIT.try_acquire() else {
            return Ok(error(429, "Too many upgraded streams"));
        };
        req.extensions_mut().insert(UpgradeSlot::new(slot));
    }
    let path = req.uri().path().to_owned();
    let parts = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
    let route = match parts.as_slice() {
        [v, tail @ ..]
            if v.starts_with("v1.")
                && v.len() > 3
                && v[3..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            tail
        }
        other => other,
    };
    let bytes = timeout(
        Duration::from_secs(10),
        Limited::new(req.body_mut(), MAX_BODY).collect(),
    )
    .await?
    .map_err(|_| anyhow::anyhow!("Invalid or oversized body"))?
    .to_bytes();
    let method = req.method().clone();
    match (method.as_str(), route) {
        ("POST", ["containers", key, "exec"]) => {
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            if state(&Path::new(BASE).join(&id))?["Running"] != true {
                return Ok(error(409, "Container is not running"));
            }
            allocate(id, serde_json::from_slice(&bytes)?)
        }
        ("POST", ["exec", key, "start"]) => start(&mut req, key, serde_json::from_slice(&bytes)?),
        ("POST", ["exec", key, "resize"]) => resize(key, req.uri().query().unwrap_or("")),
        ("GET", ["exec", key, "json"]) => {
            let all = sessions();
            let Some(e) = all.get(*key) else {
                return Ok(error(404, "Unknown execution"));
            };
            Ok(reply(
                200,
                json!({"ID":key,"ContainerID":e.container,"Running":e.spec.is_none() && e.exit.is_none(),"ExitCode":e.exit}),
            ))
        }
        ("GET", ["containers", key, "logs"]) | ("POST", ["containers", key, "attach"]) => {
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            output(&mut req, id, method == "POST")
        }
        _ => Ok(error(404, "Unsupported exec endpoint")),
    }
}

pub(super) async fn handle(req: Request<Incoming>) -> Result<Reply, Infallible> {
    Ok(dispatch(req)
        .await
        .unwrap_or_else(|e| error(400, &e.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unsupported_exec_requests() {
        for body in [
            json!({"Privileged":true,"Cmd":["echo"]}),
            json!({"Cmd":[]}),
            json!({"Tty":true,"Cmd":["ls"],"ConsoleSize":[0,1]}),
            json!({"Cmd":["env"],"Env":["invalid"]}),
        ] {
            assert!(
                serde_json::from_value::<Create>(body)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let ok:Create=serde_json::from_value(json!({"Cmd":["printf","hello world"],"AttachStdout":true,"WorkingDir":"/app","Env":["KEY=value"]})).unwrap();
        assert!(ok.validate().is_ok());
    }
    #[tokio::test]
    async fn tcp_upgrade_retains_the_multiplexed_header() -> Result<()> {
        let (mut client, server) = tokio::io::duplex(4096);
        let job = tokio::spawn(async move {
            http1::Builder::new()
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(|mut req| async move {
                        let (tx, res) = connect(&mut req, None);
                        tx.send(frame(1, b"result")).await.unwrap();
                        Ok::<_, Infallible>(res)
                    }),
                )
                .with_upgrades()
                .await
        });
        client.write_all(b"POST /exec/a/start HTTP/1.1\r\nHost: local\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n").await?;
        let mut resp = vec![];
        timeout(Duration::from_secs(3), client.read_to_end(&mut resp)).await??;
        job.await??;
        assert!(resp.starts_with(b"HTTP/1.1 101"));
        assert!(resp.ends_with(&frame(1, b"result")));
        Ok(())
    }
    #[tokio::test]
    async fn stream_is_framed_and_cancellable() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let (read, mut write) = tokio::io::duplex(1024);
        let job = tokio::spawn(pump(read, 2, tx));
        write.write_all(b"abc").await.unwrap();
        assert_eq!(
            rx.recv().await.unwrap().as_ref(),
            b"\x02\0\0\0\0\0\0\x03abc"
        );
        drop(rx);
        timeout(Duration::from_secs(1), job).await.unwrap().unwrap();
    }
}

//! Windows side of the Core published-port tunnel. The WSL worker announces
//! live IPv4 loopback TCP publications. No user-supplied dial addresses cross
//! the pipe. Keep the API relay independent so a missing tunnel, port conflict,
//! or older worker still allows the normal WSL localhost forwarder to work.
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    io,
    net::Ipv4Addr,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[path = "port_frame.rs"]
mod port_frame;
use port_frame::{MAX_FRAME, OPEN, RESET, frame, pump};
const LIMIT: usize = 256;

pub async fn run() {
    if std::env::var_os("HATCH_DISABLE_PORT_RELAY").is_some() {
        return;
    }
    if let Err(err) = tunnel().await {
        eprintln!("Port relay unavailable ({err}). Using WSL localhost forwarding.");
    }
}
async fn tunnel() -> Result<()> {
    let mut child = super::linux()
        .args([
            "--cd",
            "/",
            "--exec",
            &super::LINUX,
            "--core-only",
            "core",
            "api",
            "port-stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    relay(child.stdout.take().unwrap(), child.stdin.take().unwrap()).await
}

struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}
struct Stream {
    port: u16,
    data: mpsc::Sender<Vec<u8>>,
    _task: Task,
}
enum Event {
    Packet(u32, Option<Vec<u8>>),
    Open(u16, u64, TcpStream, Option<Instant>),
    Done(u32, bool),
}

// Each direction uses a complete big-endian header and at most 64 KiB of
// payload. None resets both halves. An empty Vec closes just one direction.
async fn read_packets(input: impl AsyncRead + Unpin, tx: mpsc::Sender<Event>) -> Result<()> {
    let mut input = tokio::io::BufReader::with_capacity(16384, input);
    loop {
        let id = input.read_u32().await?;
        let len = input.read_u32().await?;
        let data = if len == RESET {
            None
        } else {
            ensure!(
                len as usize <= MAX_FRAME && (id != 0 || len <= 32),
                "Invalid port frame"
            );
            let mut bytes = vec![0; len as usize];
            input.read_exact(&mut bytes).await?;
            Some(bytes)
        };
        tx.send(Event::Packet(id, data)).await?;
    }
}
async fn write_packets(
    mut out: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    while let Some(mut bytes) = rx.recv().await {
        // Pack already queued short frames (e.g. OPEN + request or reply
        // + EOF) in one pipe write. Never wait for another packet to arrive.
        while bytes.len() < 1024 {
            let Ok(next) = rx.try_recv() else { break };
            bytes.extend_from_slice(&next);
        }
        out.write_all(&bytes).await?;
        out.flush().await?;
    }
    Ok(())
}

async fn forward(
    mut socket: TcpStream,
    id: u32,
    tx: mpsc::Sender<Vec<u8>>,
    mut rx: mpsc::Receiver<Vec<u8>>,
    mut accepted: Option<Instant>,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let (r, mut w) = socket.split();
    let upload = pump(r, id, &tx);
    let download = async {
        while let Some(bytes) = rx.recv().await {
            if bytes.is_empty() {
                w.shutdown().await?;
                break;
            }
            w.write_all(&bytes).await?;
            if let Some(start) = accepted.take() {
                eprintln!(
                    "network stream={id} accept_to_first_write_us={}",
                    start.elapsed().as_micros()
                );
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::pin!(upload, download);
    // Retain half-close semantics, but bound abandoned peers.
    tokio::select! {
        result=&mut upload=>{result?; timeout(Duration::from_secs(60),download).await??;}
        result=&mut download=>{result?; timeout(Duration::from_secs(60),upload).await??;}
    }
    Ok(())
}

fn publication(bytes: &[u8]) -> Result<(bool, u16)> {
    let (op, key) = std::str::from_utf8(bytes)?
        .split_once(' ')
        .context("Missing port")?;
    ensure!(
        matches!(op, "bind" | "unbind") && key.bytes().all(|c| c.is_ascii_digit()),
        "Invalid publication"
    );
    let port = key.parse::<u16>()?;
    ensure!(port > 0, "Missing fixed port");
    Ok((op == "bind", port))
}

async fn accept(listener: TcpListener, port: u16, generation: u64, tx: mpsc::Sender<Event>) {
    let trace = std::env::var_os("HATCH_TRACE_NETWORK").is_some();
    let mut bound = trace.then(Instant::now);
    loop {
        match listener.accept().await {
            Ok((socket, peer)) if peer.ip().is_loopback() => {
                let accepted = trace.then(Instant::now);
                if let Some(start) = bound.take() {
                    eprintln!(
                        "network port={port} listener_to_accept_us={}",
                        start.elapsed().as_micros()
                    );
                }
                if tx
                    .send(Event::Open(port, generation, socket, accepted))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(_) => (),
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
}

async fn dispatch(
    tx: mpsc::Sender<Event>,
    mut events: mpsc::Receiver<Event>,
    out: mpsc::Sender<Vec<u8>>,
) -> Result<()> {
    let mut listeners = HashMap::<u16, (u64, Task)>::new();
    let mut streams = HashMap::<u32, Stream>::new();
    let mut generation = 0u64;
    let mut id = 0u32;
    while let Some(event) = events.recv().await {
        match event {
            Event::Packet(0, data) => {
                let (bind, port) = publication(&data.context("Invalid control frame")?)?;
                if !bind {
                    if let Some((_, mut listener)) = listeners.remove(&port) {
                        // Release the socket before an immediate rebind for a new owner.
                        listener.0.abort();
                        let _ = (&mut listener.0).await;
                    }
                    let closed: Vec<_> = streams
                        .iter()
                        .filter_map(|(&key, stream)| (stream.port == port).then_some(key))
                        .collect();
                    for key in closed {
                        streams.remove(&key);
                        out.send(frame(key, None)).await?;
                    }
                } else if !listeners.contains_key(&port) && listeners.len() < LIMIT {
                    // std::net does not set SO_REUSEADDR on Windows. Do not
                    // take over an existing service (including WSL itself).
                    match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                        Ok(listener) => {
                            listener.set_nonblocking(true)?;
                            let listener = TcpListener::from_std(listener)?;
                            generation += 1;
                            let task =
                                Task(tokio::spawn(accept(listener, port, generation, tx.clone())));
                            listeners.insert(port, (generation, task));
                        }
                        Err(e) if e.kind() == io::ErrorKind::AddrInUse => (),
                        Err(e) => eprintln!("Cannot publish 127.0.0.1:{port} ({e})"),
                    }
                }
            }
            Event::Open(port, epoch, socket, accepted) => {
                if listeners.get(&port).map(|v| v.0) != Some(epoch) || streams.len() >= 128 {
                    continue;
                }
                id = id.checked_add(1).context("Port stream IDs exhausted")?;
                let mut open = Vec::with_capacity(10);
                open.extend(id.to_be_bytes());
                open.extend(OPEN.to_be_bytes());
                open.extend(port.to_be_bytes());
                out.send(open).await?;
                let (data, rx) = mpsc::channel(8);
                let events = tx.clone();
                let output = out.clone();
                let task = Task(tokio::spawn(async move {
                    let failed = forward(socket, id, output, rx, accepted).await.is_err();
                    let _ = events.send(Event::Done(id, failed)).await;
                }));
                streams.insert(
                    id,
                    Stream {
                        port,
                        data,
                        _task: task,
                    },
                );
            }
            Event::Packet(key, Some(bytes)) => {
                if let Some(stream) = streams.get(&key)
                    && !matches!(
                        timeout(Duration::from_secs(1), stream.data.send(bytes)).await,
                        Ok(Ok(()))
                    )
                {
                    streams.remove(&key);
                    out.send(frame(key, None)).await?;
                }
            }
            Event::Packet(key, None) => {
                streams.remove(&key);
            }
            Event::Done(key, failed) => {
                if streams.remove(&key).is_some() && failed {
                    out.send(frame(key, None)).await?;
                }
            }
        }
    }
    Ok(())
}

async fn relay(input: impl AsyncRead + Unpin, output: impl AsyncWrite + Unpin) -> Result<()> {
    let (tx, events) = mpsc::channel(64);
    let (out, rx) = mpsc::channel(64);
    tokio::select! {
        result=read_packets(input,tx.clone())=>result,
        result=write_packets(output,rx)=>result,
        result=dispatch(tx,events,out)=>result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publication_has_no_address_or_command_injection() {
        assert_eq!(publication(b"bind 80").unwrap(), (true, 80));
        assert_eq!(publication(b"unbind 65535").unwrap(), (false, 65535));
        for invalid in [
            "bind 0",
            "bind 65536",
            "bind localhost:22",
            "open 80",
            "bind 80\nbind 81",
            "bind +1",
            "bind 80 90",
        ] {
            assert!(publication(invalid.as_bytes()).is_err())
        }
    }
    #[tokio::test]
    async fn bounds_checked_before_reading_payload() {
        let (tx, _) = mpsc::channel(1);
        for (id, len) in [(0u32, 33u32), (42, 65537), (1, RESET - 1)] {
            let header = [id.to_be_bytes(), len.to_be_bytes()].concat();
            let err = read_packets(&header[..], tx.clone()).await.unwrap_err();
            assert!(err.to_string().contains("Invalid port frame"));
        }
    }
    #[tokio::test]
    async fn queued_frames_preserve_order_across_short_writes() -> Result<()> {
        let (tx, rx) = mpsc::channel(4);
        let mut expected = Vec::new();
        for bytes in [
            frame(1, Some(b"short request")),
            frame(2, None),
            frame(1, Some(&vec![42; MAX_FRAME])),
            frame(1, Some(&[])),
        ] {
            expected.extend_from_slice(&bytes);
            tx.send(bytes).await?;
        }
        drop(tx);
        let (mut client, pipe) = tokio::io::duplex(73);
        let mut got = vec![];
        let task = tokio::spawn(write_packets(pipe, rx));
        timeout(Duration::from_secs(3), client.read_to_end(&mut got)).await??;
        task.await??;
        assert_eq!(got, expected);
        Ok(())
    }

    #[tokio::test]
    async fn server_can_send_first_without_client_payload() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (socket, _) = listener.accept().await?;
        let (out, mut packets) = mpsc::channel(2);
        let (data, input) = mpsc::channel(2);
        let task = tokio::spawn(forward(socket, 7, out, input, None));
        data.send(b"hello".to_vec()).await?;
        data.send(vec![]).await?;
        let mut got = vec![];
        timeout(Duration::from_secs(3), client.read_to_end(&mut got)).await??;
        assert_eq!(got, b"hello");
        client.shutdown().await?;
        timeout(Duration::from_secs(3), task).await???;
        assert_eq!(packets.recv().await, Some(frame(7, Some(&[]))));
        Ok(())
    }

    #[tokio::test]
    async fn loopback_preserves_bytes_half_close_and_unbind() -> Result<()> {
        timeout(Duration::from_secs(8), async {
            let addr = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
            let port = addr.port();
            let (mut linux, bridge) = tokio::io::duplex(128);
            let (input, output) = tokio::io::split(bridge);
            let task = tokio::spawn(relay(input, output));
            linux
                .write_all(&frame(0, Some(format!("bind {port}").as_bytes())))
                .await?;
            sleep(Duration::from_millis(30)).await;
            let mut client = TcpStream::connect(addr).await?;
            let id = linux.read_u32().await?;
            assert_eq!(id, 1);
            assert_eq!(linux.read_u32().await?, RESET - 1);
            assert_eq!(linux.read_u16().await?, port);
            let req = b"first\r\n\x00second";
            client.write_all(req).await?;
            client.shutdown().await?;
            let mut request = vec![];
            loop {
                assert_eq!(linux.read_u32().await?, id);
                let n = linux.read_u32().await? as usize;
                if n == 0 {
                    break;
                }
                let mut chunk = vec![0; n];
                linux.read_exact(&mut chunk).await?;
                request.extend(chunk);
            }
            assert_eq!(request, req);
            let data = (0..MAX_FRAME).map(|n| n as u8).collect::<Vec<_>>();
            linux.write_all(&frame(id, Some(&data))).await?;
            linux.write_all(&frame(id, Some(&[]))).await?;
            let mut response = vec![];
            client.read_to_end(&mut response).await?;
            assert_eq!(response, data);
            linux
                .write_all(&frame(0, Some(format!("unbind {port}").as_bytes())))
                .await?;
            sleep(Duration::from_millis(30)).await;
            let _released = std::net::TcpListener::bind(addr)?;
            drop(linux);
            assert!(task.await?.is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}

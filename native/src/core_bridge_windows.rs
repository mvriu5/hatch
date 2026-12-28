//! Fast Windows loopback path. The monitor owns one private Unix listener for
//! each published IPv4 TCP port. It accepts inside the same namespace thread as
//! the Linux relay. The Windows mux cannot choose an IP or container port.
use super::*;
use crate::service::catalog::Changes;
#[path = "../../src/port_frame.rs"]
mod port_frame;
use port_frame::{MAX_FRAME, OPEN, RESET, frame, pump};
use std::{
    collections::BTreeMap,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixListener,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
    time::timeout,
};

fn directory() -> Result<PathBuf> {
    let dir = Path::new(LIVE).join("ports");
    mkdir(&dir)?;
    for path in [Path::new(LIVE), &dir] {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
            "Unsafe port directory"
        );
    }
    Ok(dir)
}

struct Binding(PathBuf);
impl Drop for Binding {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub(super) struct Published(UnixListener, Binding);
impl Published {
    pub(super) fn bind(host: u16) -> Result<Self> {
        let path = directory()?.join(format!("{}-{}", host, std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let entry = Binding(path);
        socket.set_nonblocking(true)?;
        Ok(Self(socket, entry))
    }

    pub(super) async fn serve(self, guest: SocketAddr) {
        let Self(listener, _binding) = self;
        let Ok(listener) = tokio::net::UnixListener::from_std(listener) else {
            return;
        };
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(128));
        while let Ok(slot) = slots.clone().acquire_owned().await {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            if !client.peer_cred().is_ok_and(|c| c.uid() == 0) {
                continue;
            }
            tokio::spawn(async move {
                let _slot = slot;
                if let Ok(Ok(mut stream)) =
                    timeout(Duration::from_secs(5), super::dial(guest)).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut stream).await;
                }
            });
        }
    }
}

// Frames are big-endian [stream id, length, payload]. The control stream
// (id 0) only carries bind/unbind announcements to Windows. The two reserved
// lengths represent OPEN (followed by a u16 port) and RESET. EOF is length 0.
type Output = mpsc::Sender<Vec<u8>>;
async fn send(out: &Output, id: u32, data: Option<&[u8]>) -> Result<()> {
    out.send(frame(id, data))
        .await
        .context("Windows port channel closed")
}

type Ports = std::rc::Rc<std::cell::RefCell<BTreeMap<u16, i32>>>;
async fn watch(dir: &Path, ports: Ports, out: &Output) -> Result<()> {
    // Keep the queue alive across bind/unbind bursts. Closing an inotify fd
    // can block this single-threaded mux (including unrelated connections).
    let mut watched = None;
    loop {
        let meta = fs::symlink_metadata(dir)?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
            "Unsafe port directory"
        );
        let key = (meta.dev(), meta.ino());
        if watched.as_ref().is_none_or(|(prev, _)| *prev != key) {
            // Register before the snapshot, including after directory replacement.
            watched = Some((key, Changes::watch(dir)?));
        }
        let (_, events) = watched.as_ref().unwrap();
        let start = Instant::now();
        let mut next = BTreeMap::new();
        for item in fs::read_dir(dir)? {
            let item = item?;
            let name = item.file_name();
            let Some((port, pid)) = name.to_str().and_then(|s| s.split_once('-')) else {
                continue;
            };
            let (Ok(port), Ok(pid)) = (port.parse::<u16>(), pid.parse::<i32>()) else {
                continue;
            };
            if port == 0 || pid <= 0 || !Path::new(&format!("/proc/{pid}")).is_dir() {
                continue;
            }
            if fs::symlink_metadata(item.path())
                .is_ok_and(|m| m.uid() == 0 && m.file_type().is_socket())
            {
                next.insert(port, pid);
            }
        }
        let old = ports.replace(next);
        let mut updates = Vec::new();
        {
            let next = ports.borrow();
            for (port, pid) in &old {
                if next.get(port) != Some(pid) {
                    updates.push(format!("unbind {port}"));
                }
            }
            for (port, pid) in next.iter() {
                if old.get(port) != Some(pid) {
                    updates.push(format!("bind {port}"));
                }
            }
        }
        for update in &updates {
            send(out, 0, Some(update.as_bytes())).await?;
        }
        if !updates.is_empty() && std::env::var_os("HATCH_TRACE_NETWORK").is_some() {
            eprintln!(
                "network publish_scan_us={} changes={}",
                start.elapsed().as_micros(),
                updates.len()
            );
        }
        // A SIGKILL can leave a stale pathname without an inotify event.
        if let Ok(result) = timeout(Duration::from_secs(5), events.changed()).await {
            result?
        }
    }
}

async fn stream(
    dir: PathBuf,
    port: u16,
    pid: i32,
    id: u32,
    out: &Output,
    mut queue: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let mut socket = UnixStream::connect(dir.join(format!("{port}-{pid}"))).await?;
    let owner = socket.peer_cred()?;
    ensure!(
        owner.uid() == 0 && owner.pid() == Some(pid),
        "Wrong TCP proxy owner"
    );
    let (rx, mut tx) = socket.split();
    let upstream = async {
        while let Some(bytes) = queue.recv().await {
            if bytes.is_empty() {
                break;
            }
            tx.write_all(&bytes).await?;
        }
        tx.shutdown().await?;
        Ok::<_, std::io::Error>(())
    };
    tokio::try_join!(upstream, pump(rx, id, out))?;
    Ok(())
}

struct Session(mpsc::Sender<Vec<u8>>, tokio::task::JoinHandle<()>);
impl Drop for Session {
    fn drop(&mut self) {
        self.1.abort()
    }
}
async fn receive(
    input: impl tokio::io::AsyncRead + Unpin,
    dir: &Path,
    ports: Ports,
    out: &Output,
) -> Result<()> {
    let mut sessions = BTreeMap::<u32, Session>::new();
    // stdin is backed by blocking reads. Read ahead across OPEN, header
    // and request bytes without waiting for a full buffer.
    let mut input = tokio::io::BufReader::with_capacity(16384, input);
    loop {
        let id = match input.read_u32().await {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            n => n?,
        };
        ensure!(id != 0, "Unexpected control frame");
        match input.read_u32().await? {
            RESET => {
                sessions.remove(&id);
            }
            OPEN => {
                let port = input.read_u16().await?;
                sessions.retain(|_, s| !s.1.is_finished());
                let pid = ports.borrow().get(&port).copied();
                let Some(pid) = pid.filter(|_| sessions.len() < 128 && !sessions.contains_key(&id))
                else {
                    send(out, id, None).await?;
                    continue;
                };
                let (tx, rx) = mpsc::channel(8);
                let out = out.clone();
                let dir = dir.to_owned();
                let task = tokio::spawn(async move {
                    if stream(dir, port, pid, id, &out, rx).await.is_err() {
                        let _ = send(&out, id, None).await;
                    }
                });
                sessions.insert(id, Session(tx, task));
            }
            n => {
                ensure!(n as usize <= MAX_FRAME, "Oversized port frame");
                let mut bytes = vec![0; n as usize];
                input.read_exact(&mut bytes).await?;
                if let Some(session) = sessions.get(&id)
                    && !matches!(
                        timeout(Duration::from_secs(5), session.0.send(bytes)).await,
                        Ok(Ok(()))
                    )
                {
                    sessions.remove(&id);
                    send(out, id, None).await?;
                }
            }
        }
    }
}
pub async fn stdio() -> Result<()> {
    let dir = directory()?;
    let ports = Ports::default();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let write = async {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = rx.recv().await {
            stdout.write_all(&frame).await?;
            stdout.flush().await?;
        }
        Ok(())
    };
    tokio::select! {
        res=watch(&dir,ports.clone(),&tx)=>res,
        res=receive(tokio::io::stdin(),&dir,ports,&tx)=>res,
        res=write=>res,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reject_unpublished_ports_and_stale_data() -> Result<()> {
        let (out, mut rx) = mpsc::channel(2);
        let mut input = Vec::new();
        input.write_u32(1).await?;
        input.write_u32(OPEN).await?;
        input.write_u16(8080).await?;
        input.write_u32(1).await?;
        input.write_u32(7).await?;
        input.extend(b"open 80");
        receive(&input[..], Path::new(LIVE), Ports::default(), &out).await?;
        assert_eq!(
            rx.try_recv()?,
            [1u32.to_be_bytes(), RESET.to_be_bytes()].concat()
        );
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn reject_inbound_control_and_oversized_frames() {
        let (out, _rx) = mpsc::channel(1);
        for (id, len) in [(0u32, OPEN), (1, MAX_FRAME as u32 + 1)] {
            let data = [id.to_be_bytes(), len.to_be_bytes()].concat();
            assert!(
                receive(&data[..], Path::new(LIVE), Ports::default(), &out)
                    .await
                    .is_err()
            );
        }
    }
}

//! containerd v2 logging binary. File descriptors 3/4 carry output and
//! descriptor 5 is the readiness pipe. Start before Tokio allocates fds.
use anyhow::{Result, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{fs::OpenOptionsExt, io::FromRawFd},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn timestamp() -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let secs = now.as_secs() as i64;
    let mut buf = std::mem::MaybeUninit::uninit();
    // SAFETY: gmtime_r initializes the supplied tm on success.
    let t = unsafe {
        ensure!(
            !libc::gmtime_r(&secs, buf.as_mut_ptr()).is_null(),
            "Invalid clock"
        );
        buf.assume_init()
    };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        now.subsec_nanos()
    ))
}
fn emit(out: &mut impl Write, stream: &str, line: &[u8]) -> Result<()> {
    let row = serde_json::json!({"log":String::from_utf8_lossy(line),"stream":stream,"time":timestamp()?});
    let mut bytes = serde_json::to_vec(&row)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    Ok(())
}
pub fn run() -> Result<()> {
    let id = std::env::var("CONTAINER_ID")?;
    ensure!(
        crate::identity::full_id(&id) && std::env::var("CONTAINER_NAMESPACE")? == "hatch",
        "Invalid logger target"
    );
    for fd in 3..=5 {
        // SAFETY: F_GETFD takes only a descriptor and command.
        ensure!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
            "Missing logger pipe"
        );
    }
    // SAFETY: validated, distinct inherited descriptors owned by this process.
    let (mut inputs, mut ready) = unsafe {
        (
            [File::from_raw_fd(3), File::from_raw_fd(4)],
            File::from_raw_fd(5),
        )
    };
    let dir = format!("{}/{id}", crate::fast::ROOT);
    let open = |name: &str| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(format!("{dir}/{name}"))
    };
    let lock = open("logger-lock")?;
    lock.lock()?;
    let mut out = open(&format!("{id}-json.log"))?;
    // A stopped task can retain both FIFO writers until deletion. Observe
    // runc's exit marker to flush a final line without a newline.
    let exit = std::path::PathBuf::from(format!(
        "/run/containerd/io.containerd.runtime.v2.task/hatch/{id}/exit.json"
    ));
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn terminate(_: libc::c_int) {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: the signal handler only sets a lock-free atomic flag.
    unsafe {
        libc::signal(libc::SIGTERM, terminate as *const () as libc::sighandler_t);
    }
    ready.write_all(&[0])?;
    drop(ready);
    let mut fds = [3, 4].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut lines: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    let mut data = [0; 8192];
    while fds.iter().any(|p| p.fd >= 0) {
        let pending = lines.iter().any(|l| !l.is_empty());
        let timeout = if STOP.load(std::sync::atomic::Ordering::Relaxed) {
            0
        } else if pending {
            50
        } else {
            1000
        };
        // SAFETY: the array holds two live pollfd entries.
        let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if count == 0 && (timeout == 0 || exit.exists()) {
            for (line, stream) in lines.iter().zip(["stdout", "stderr"]) {
                if !line.is_empty() {
                    emit(&mut out, stream, line)?;
                }
            }
            break;
        }
        if count < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        for i in 0..2 {
            if fds[i].revents == 0 {
                continue;
            }
            let n = inputs[i].read(&mut data)?;
            let stream = ["stdout", "stderr"][i];
            let line = &mut lines[i];
            for part in data[..n].split_inclusive(|b| *b == b'\n') {
                line.extend_from_slice(part);
                if line.ends_with(b"\n") || line.len() >= 64 * 1024 {
                    emit(&mut out, stream, line)?;
                    line.clear();
                }
            }
            if n == 0 {
                if !line.is_empty() {
                    emit(&mut out, stream, line)?;
                }
                fds[i].fd = -1;
            }
        }
    }
    Ok(())
}

#[test]
fn json_lines() {
    let mut bytes = Vec::new();
    emit(&mut bytes, "stderr", b"one\t\"two\"\n").unwrap();
    let row: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(row["log"], "one\t\"two\"\n");
    assert_eq!(row["stream"], "stderr");
    assert_eq!(row["time"].as_str().unwrap().len(), 30);
}

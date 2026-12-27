//! Wait for crun to publish a PID without paying an extra scheduler tick.
//! Each blocking thread has its own queue so parallel starts cannot steal wakes.
use super::*;
use std::{
    cell::RefCell,
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    process::Child,
};

thread_local! {
    static EVENTS: RefCell<Option<File>> = const { RefCell::new(None) };
}

fn watch(dir: &Path) -> Option<File> {
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: the new descriptor has a single owner and never survives exec.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    let queue = unsafe { File::from_raw_fd(raw) };
    let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_ONLYDIR;
    // SAFETY: path remains NUL-terminated and queue owns the open descriptor.
    (unsafe { libc::inotify_add_watch(raw, path.as_ptr(), mask) } >= 0).then_some(queue)
}

fn notified(mut queue: &File) -> bool {
    let mut fd = libc::pollfd {
        fd: queue.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd. Timeout also reconciles lost events and
    // monitors that fail before crun creates the pid file.
    match unsafe { libc::poll(&mut fd, 1, 12) } {
        0 => true,
        1 if fd.revents & libc::POLLIN != 0 => {
            let mut buf = [0; 4096];
            queue.read(&mut buf).is_ok_and(|n| n > 0)
        }
        _ => false,
    }
}

fn pid(path: &Path) -> Option<u32> {
    let mut buf = [0; 32];
    let n = File::open(path).ok()?.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 1)
}

pub(super) fn wait(path: &Path, failed: &Path, child: &mut Child) -> Result<Option<u32>> {
    let begin = Instant::now();
    EVENTS.with(|cell| {
        let mut queue = cell.borrow_mut();
        // Register before the first read. An already published PID wins
        // even if an extremely short-lived command has exited.
        if queue.is_none() {
            *queue = watch(Path::new(LIVE));
        }
        loop {
            if let Some(n) = pid(path) {
                return Ok(Some(n));
            }
            let elapsed = begin.elapsed();
            if elapsed >= Duration::from_secs(5)
                || (elapsed >= Duration::from_millis(10)
                    && (failed.exists() || child.try_wait()?.is_some()))
            {
                return Ok(pid(path));
            }
            if let Some(q) = queue.as_ref() {
                if !notified(q) {
                    *queue = None;
                }
            } else {
                std::thread::sleep(Duration::from_micros(if elapsed.as_millis() < 50 {
                    250
                } else {
                    1000
                }));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pid_file_validation_and_rename() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let path = tmp.0.join("pid");
        for s in ["", "0", "1", "-1", "4294967296", "a"] {
            fs::write(&path, s)?;
            assert_eq!(pid(&path), None);
        }
        let q = watch(&tmp.0).context("inotify unavailable")?;
        let tmpfile = tmp.0.join("new");
        fs::write(&tmpfile, "125\n")?;
        fs::rename(tmpfile, &path)?;
        assert!(notified(&q));
        assert_eq!(pid(&path), Some(125));
        Ok(())
    }
}

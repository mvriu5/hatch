//! Notifications are hints. Arm before reading and always recheck authoritative
//! state after waking, including queue overflow, timeout and interrupted waits.
use super::*;
use std::{
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    process::Child,
};
use tokio::io::unix::AsyncFd;

const STATE: u32 = libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

// Closing an inotify instance can block for a grace period on WSL. Keep
// a bounded set of unregistered queues, never sharing one between waiters.
static SPARES: std::sync::Mutex<Vec<File>> = std::sync::Mutex::new(Vec::new());

fn queue() -> Option<File> {
    if let Some(file) = SPARES.lock().ok()?.pop() {
        return Some(file);
    }
    // SAFETY: the queue is uniquely owned, nonblocking and never survives exec.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    Some(unsafe { File::from_raw_fd(fd) })
}

struct Watch {
    file: Option<File>,
    wd: i32,
}
impl Watch {
    fn file(&self) -> &File {
        self.file.as_ref().unwrap()
    }
}
impl AsRawFd for Watch {
    fn as_raw_fd(&self) -> i32 {
        self.file().as_raw_fd()
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let Some(mut file) = self.file.take() else {
            return;
        };
        // SAFETY: this is the queue's only watch. On any failure close it.
        if unsafe { libc::inotify_rm_watch(file.as_raw_fd(), self.wd) } != 0 {
            return;
        }
        // Drain IN_IGNORED and any outstanding events. The watch has been
        // removed, so no writer can keep this loop busy.
        loop {
            match file.read(&mut [0; 4096]) {
                Ok(0) => return,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
        if let Ok(mut pool) = SPARES.lock()
            && pool.len() < 16
        {
            pool.push(file);
        }
    }
}

fn watch(path: &Path, mask: u32) -> Option<Watch> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let file = queue()?;
    // SAFETY: the path is NUL terminated and the descriptor is live.
    let wd = unsafe { libc::inotify_add_watch(file.as_raw_fd(), path.as_ptr(), mask) };
    if wd < 0 {
        return None;
    }
    Some(Watch {
        file: Some(file),
        wd,
    })
}

/// Only accept an unreaped direct child, never a PID from persistent state.
/// The caller retains the Child and reaps it even on the fallback path.
pub(super) fn pidfd(child: &Child) -> Option<File> {
    // SAFETY: no pointers. A dead, unreaped child cannot have its PID reused.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd as i32) })
}

/// Return readiness for each fd. No fd support or poll failure uses a bounded
/// sleep so callers can fall back to try_wait / reading the state file.
pub(super) fn poll(
    first: Option<&File>,
    second: Option<&File>,
    timeout: Duration,
    fallback: Duration,
) -> [bool; 2] {
    let mut fds = [first, second].map(|file| libc::pollfd {
        fd: file.map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    });
    if first.is_some() || second.is_some() {
        let ms = timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
        // SAFETY: both entries are initialized, -1 is ignored by poll.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms as i32) };
        if n >= 0 && !fds.iter().any(|fd| fd.revents & libc::POLLNVAL != 0) {
            return fds.map(|fd| fd.revents != 0);
        }
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            return [false; 2];
        }
    }
    std::thread::sleep(timeout.min(fallback));
    [false; 2]
}

pub(super) struct Changes(Option<Watch>);
impl Changes {
    pub fn readiness(dir: &Path) -> Self {
        Self(watch(dir, STATE | libc::IN_ONLYDIR | libc::IN_CLOSE_WRITE))
    }
    pub fn output(dir: &Path) -> Self {
        Self(watch(
            &dir.join("output"),
            libc::IN_MODIFY | libc::IN_DELETE_SELF,
        ))
    }
    pub fn state(dir: &Path) -> Self {
        Self(watch(dir, STATE | libc::IN_ONLYDIR))
    }
    pub fn logs(dir: &Path) -> Self {
        Self(watch(dir, STATE | libc::IN_ONLYDIR | libc::IN_MODIFY))
    }
    pub fn wait(&mut self, timeout: Duration, fallback: Duration) {
        self.wait_child(None, timeout, fallback)
    }
    pub fn wait_child(&mut self, child: Option<&File>, timeout: Duration, fallback: Duration) {
        let Some(watch) = &self.0 else {
            std::thread::sleep(timeout.min(fallback));
            return;
        };
        let mut file = watch.file();
        if poll(Some(file), child, timeout, fallback)[0]
            && !file.read(&mut [0; 4096]).is_ok_and(|n| n > 0)
        {
            self.0 = None;
        }
    }
}

pub(super) struct AsyncChanges(Option<AsyncFd<Watch>>);
impl AsyncChanges {
    pub fn new(dir: &Path) -> Self {
        // SAFETY: the owned nonblocking File is only borrowed for reads and
        // remains registered on the same descriptor until the waiter drops.
        Self(
            watch(dir, STATE | libc::IN_ONLYDIR | libc::IN_CLOSE_WRITE)
                .and_then(|f| unsafe { AsyncFd::register(f) }.ok()),
        )
    }
    pub async fn wait(&mut self, timeout: Duration) {
        if let Some(fd) = &self.0 {
            let read = fd.async_io(tokio::io::Interest::READABLE, |q| {
                q.file().read(&mut [0; 4096])
            });
            match tokio::time::timeout(timeout, read).await {
                Ok(Ok(0) | Err(_)) => self.0 = None,
                _ => return,
            }
        }
        tokio::time::sleep(timeout.min(Duration::from_millis(40))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pidfd_reports_exit_without_reaping_or_following_another_child() -> Result<()> {
        let mut child = Command::new("/bin/sh").args(["-c", "exit 17"]).spawn()?;
        let fd = pidfd(&child);
        if let Some(fd) = &fd {
            assert!(poll(Some(fd), None, Duration::from_secs(2), Duration::ZERO)[0]);
        }
        assert_eq!(child.wait()?.code(), Some(17));
        if let Some(fd) = &fd {
            assert!(poll(Some(fd), None, Duration::ZERO, Duration::ZERO)[0]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn renamed_before_first_await_and_missing_watch() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let mut changes = AsyncChanges::new(&stage.0);
        let path = stage.0.join("state");
        fs::write(stage.0.join("tmp"), "done")?;
        fs::rename(stage.0.join("tmp"), &path)?;
        tokio::time::timeout(Duration::from_secs(1), changes.wait(Duration::from_secs(5))).await?;
        assert_eq!(fs::read(path)?, b"done");
        let mut unavailable = AsyncChanges::new(&stage.0.join("missing"));
        assert!(unavailable.0.is_none());
        tokio::time::timeout(
            Duration::from_secs(1),
            unavailable.wait(Duration::from_secs(5)),
        )
        .await?;
        Ok(())
    }

    #[test]
    fn sync_notifications_are_independent_and_survive_atomic_replacement() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let mut a = Changes::state(&stage.0);
        let mut b = Changes::state(&stage.0);
        for n in 0..3 {
            write(&stage.0.join("health"), &json!({"n":n}))?;
            for changes in [&mut a, &mut b] {
                if let Some(watch) = &changes.0 {
                    assert!(poll(Some(watch.file()), None, Duration::ZERO, Duration::ZERO)[0]);
                }
                changes.wait(Duration::from_secs(1), Duration::from_millis(1));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_releases_watch() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let stage = Stage::new("/tmp")?;
        let mut changes = AsyncChanges::new(&stage.0);
        let Some(queue) = changes.0.as_ref() else {
            return Ok(());
        };
        let info = format!("/proc/self/fdinfo/{}", queue.as_raw_fd());
        let inode = format!("ino:{:x} ", fs::metadata(&stage.0)?.ino());
        assert!(fs::read_to_string(&info)?.contains(&inode));
        let task = tokio::spawn(async move { changes.wait(Duration::from_secs(60)).await });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            !fs::read_to_string(info)
                .unwrap_or_default()
                .contains(&inode)
        );
        Ok(())
    }

    #[test]
    fn dropped_subscriptions_leave_no_pending_events() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        for i in 0..32 {
            let changes = Changes::state(&stage.0);
            if let Some(watch) = &changes.0 {
                assert!(!poll(Some(watch.file()), None, Duration::ZERO, Duration::ZERO)[0]);
            }
            write(&stage.0.join("health"), &json!({"n":i}))?;
        }
        assert!(SPARES.lock().unwrap().len() <= 16);
        Ok(())
    }
}

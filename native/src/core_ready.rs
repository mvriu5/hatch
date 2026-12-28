//! Wait for crun to publish a PID without paying an extra scheduler tick.
//! Each start has its own queue so parallel starts cannot steal wakes.
use super::*;
use std::process::Child;

fn pid(path: &Path) -> Option<u32> {
    let mut buf = [0; 32];
    let n = File::open(path).ok()?.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (2..=i32::MAX as u32).contains(n))
}

pub(super) fn wait(
    path: &Path,
    failed: &Path,
    child: &mut Child,
    monitor: Option<&File>,
) -> Result<Option<u32>> {
    let begin = Instant::now();
    // Register before the first read. An already published PID wins
    // even if an extremely short-lived command has exited.
    let mut changes = events::Changes::readiness(Path::new(LIVE));
    loop {
        if let Some(n) = pid(path) {
            return Ok(Some(n));
        }
        let elapsed = begin.elapsed();
        if elapsed >= Duration::from_secs(5) || failed.exists() || child.try_wait()?.is_some() {
            return Ok(pid(path));
        }
        // A failed monitor can be blocked on monitor.lock until start
        // returns. Keep a bounded reconciliation for its failed file.
        changes.wait_child(
            monitor,
            Duration::from_millis(12),
            Duration::from_micros(if elapsed.as_millis() < 50 { 250 } else { 1000 }),
        );
    }
}

/// API starts run on the server's blocking pool. Reuse its reactor while
/// the monitor is alive, leaving waitpid and exit status to Child alone.
/// Synchronous CLI commands cannot rely on a reactor making progress.
pub(super) fn reap(mut child: Child, monitor: Option<File>, api: bool) {
    if api
        && let Some(file) = monitor
        && let Ok(handle) = tokio::runtime::Handle::try_current()
        // SAFETY: File owns the pidfd until deregistration. We only wait for
        // readiness, never issue a blocking read on this descriptor.
        && let Ok(fd) = (unsafe { tokio::io::unix::AsyncFd::register(file) })
    {
        handle.spawn(async move {
            if fd.readable().await.is_ok() && matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            wait_thread(child);
        });
    } else {
        wait_thread(child);
    }
}

fn wait_thread(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn reaps_api_monitor_with_or_without_pidfd() -> Result<()> {
        for fallback in [false, true] {
            let child = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn()?;
            let pid = child.id();
            let proc = File::open(format!("/proc/{pid}"))?;
            let fd = if fallback {
                None
            } else {
                events::pidfd(&child)
            };
            reap(child, fd, true);
            // Hold the original proc directory across the check so a reused
            // numeric PID cannot look like the unreaped child.
            use std::os::fd::AsRawFd;
            let status = PathBuf::from(format!("/proc/self/fd/{}/stat", proc.as_raw_fd()));
            tokio::time::timeout(Duration::from_secs(2), async {
                while status.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
        }
        Ok(())
    }

    #[test]
    fn pid_file_validation_and_rename() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let path = tmp.0.join("pid");
        for s in ["", "0", "1", "-1", "2147483648", "4294967296", "a"] {
            fs::write(&path, s)?;
            assert_eq!(pid(&path), None);
        }
        let mut changes = events::Changes::readiness(&tmp.0);
        let tmpfile = tmp.0.join("new");
        fs::write(&tmpfile, "125\n")?;
        fs::rename(tmpfile, &path)?;
        changes.wait(Duration::from_secs(1), Duration::ZERO);
        assert_eq!(pid(&path), Some(125));
        Ok(())
    }
}

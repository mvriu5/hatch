//! A fresh controlling terminal for each crun exec --tty. Its master stays
//! inside the API service and only the current exec session can resize it.
use anyhow::{Result, ensure};
use hyper::body::Bytes;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    sync::Arc,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, Interest, unix::AsyncFd},
    process::Command,
    sync::mpsc::Sender,
};

pub(super) struct Terminal(AsyncFd<File>);

pub(super) fn validate([height, width]: [u32; 2]) -> Result<()> {
    ensure!(
        (1..=65535).contains(&height) && (1..=65535).contains(&width),
        "Expected a nonzero 16-bit terminal height and width"
    );
    Ok(())
}

fn checked(n: libc::c_int) -> io::Result<libc::c_int> {
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n)
    }
}

impl Terminal {
    pub(super) fn prepare(cmd: &mut Command, size: [u32; 2]) -> Result<Arc<Self>> {
        validate(size)?;
        let flags = libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOCTTY;
        // SAFETY: own each successful descriptor exactly once. The peer is
        // opened directly from the master, never by resolving a pts path.
        let (master, slave) = unsafe {
            let fd = checked(libc::posix_openpt(flags | libc::O_NONBLOCK))?;
            let master = File::from_raw_fd(fd);
            checked(libc::grantpt(fd))?;
            checked(libc::unlockpt(fd))?;
            let slave = File::from_raw_fd(checked(libc::ioctl(fd, libc::TIOCGPTPEER, flags))?);
            (master, slave)
        };
        // SAFETY: the nonblocking master is owned until deregistration and never swapped.
        let tty = Arc::new(Self(unsafe { AsyncFd::register(master) }?));
        tty.resize(size)?;
        cmd.stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        // SAFETY: the child only uses async-signal-safe system calls after
        // stdio setup. 0 is the slave descriptor of this fresh terminal.
        unsafe {
            cmd.pre_exec(|| {
                checked(libc::setsid())?;
                checked(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
                Ok(())
            });
        }
        Ok(tty)
    }
    pub(super) fn resize(&self, [rows, cols]: [u32; 2]) -> Result<()> {
        validate([rows, cols])?;
        let size = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the master and size structure live through ioctl.
        checked(unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ, &size) })?;
        Ok(())
    }
    pub(super) async fn output(&self, tx: Sender<Bytes>, attach: bool) {
        let mut buf = [0u8; 16384];
        loop {
            let result = tokio::select! {
                _=tx.closed()=>break,
                n=self.0.async_io(Interest::READABLE, |mut f|f.read(&mut buf))=>n,
            };
            // Linux returns EIO when the last slave descriptor closes.
            let Ok(n) = result else { break };
            if n == 0 || (attach && tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err()) {
                break;
            }
        }
    }
    pub(super) async fn input(&self, mut source: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        loop {
            let n = source.read(&mut buf).await?;
            let mut data = if n == 0 { &b"\x04"[..] } else { &buf[..n] };
            while !data.is_empty() {
                let written = self
                    .0
                    .async_io(Interest::WRITABLE, |mut f| f.write(data))
                    .await?;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                data = &data[written..];
            }
            if n == 0 {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn terminal_has_raw_transport_and_can_resize() -> Result<()> {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c","test -t 0 && test -t 1 && test -t 2 || exit 42; stty size; read word; stty size; printf 'got:%s' \"$word\""]);
        let terminal = Terminal::prepare(&mut cmd, [25, 81])?;
        let mut child = cmd.kill_on_drop(true).spawn()?;
        drop(cmd);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let reader = terminal.clone();
        let output = tokio::spawn(async move { reader.output(tx, true).await });
        let mut data = vec![];
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = rx.recv().await {
                data.extend_from_slice(&frame);
                if data.ends_with(b"\n") {
                    break;
                }
            }
            assert!(data.starts_with(b"25 81"));
            terminal.resize([33, 105])?;
            terminal.input(&b"hello\n"[..]).await?;
            while let Some(frame) = rx.recv().await {
                data.extend_from_slice(&frame);
            }
            assert!(child.wait().await?.success());
            output.await?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let text = String::from_utf8(data)?;
        assert!(
            text.contains("33 105") && text.ends_with("got:hello"),
            "{text:?}"
        );
        assert!(terminal.resize([0, 12]).is_err());
        assert!(terminal.resize([1, 65536]).is_err());
        Ok(())
    }
}

//! Containers append directly to one file. Rotation moves the oldest blocks to
//! output.1 and removes them in place, so writers never lose or reopen the file.
use super::*;
use std::{
    io::{Seek, SeekFrom, Write},
    os::{fd::AsRawFd, unix::fs::FileExt},
};
pub const LIMIT: u64 = 10 * 1024 * 1024;
const BLOCK: u64 = 4096;

fn guard(dir: &Path, write: bool) -> Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("log.lock"))?;
    if write {
        f.lock()?
    } else {
        f.lock_shared()?
    }
    Ok(f)
}
/// Bytes that rotation has removed from the front of the current file.
fn base(dir: &Path) -> u64 {
    fs::read_to_string(dir.join("log.base"))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}
pub fn rotate(dir: &Path, limit: u64) -> Result<bool> {
    let path = dir.join("output");
    if fs::metadata(&path)?.len() <= limit {
        return Ok(false);
    }
    let _guard = guard(dir, true)?;
    let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
    let len = file.metadata()?.len();
    // The kernel removes whole blocks and must leave at least one byte.
    let mut cut = (len - 1) / BLOCK * BLOCK;
    if cut == 0 {
        return Ok(false);
    }
    let tmp = dir.join("output.tmp");
    let mut old = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    std::io::copy(&mut Read::by_ref(&mut file).take(cut), &mut old)?;
    // SAFETY: the descriptor stays open for both calls.
    let collapsed = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_COLLAPSE_RANGE,
            0,
            cut as i64,
        )
    } == 0;
    if !collapsed {
        cut += std::io::copy(&mut file, &mut old)?;
        file.set_len(0)?;
    }
    fs::write(dir.join("log.base"), (base(dir) + cut).to_string())?;
    fs::rename(tmp, dir.join("output.1"))?;
    Ok(true)
}
/// The monitor owns this thread. It ends with the monitor process.
pub fn watch(dir: &Path, limit: u64) {
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        // Keep the original first rotation deadline. Short jobs need no
        // inotify instance. Arm before measuring to include earlier writes.
        std::thread::sleep(Duration::from_secs(1));
        if !dir.join("output").is_file() {
            return;
        }
        let mut changes = events::Changes::output(&dir);
        loop {
            // Throttle rotation under sustained writes. A quiet container
            // needs only a slow recovery check for lost events.
            let begin = Instant::now();
            if rotate(&dir, limit).is_err() && !dir.is_dir() {
                return;
            }
            changes.wait(Duration::from_secs(30), Duration::from_secs(1));
            std::thread::sleep(Duration::from_secs(1).saturating_sub(begin.elapsed()));
        }
    });
}
/// Offset of the last `lines` lines, or None when the file holds fewer.
fn tail(file: &File, len: u64, lines: &mut usize) -> Result<Option<u64>> {
    let mut end = len;
    let mut buf = vec![0; 65536];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let part = &mut buf[..(end - start) as usize];
        file.read_exact_at(part, start)?;
        for (i, b) in part.iter().enumerate().rev() {
            if *b == b'\n' {
                if *lines == 0 {
                    return Ok(Some(start + i as u64 + 1));
                }
                *lines -= 1;
            }
        }
        end = start;
    }
    Ok(None)
}
struct Output<'a> {
    prefix: &'a str,
    line: Vec<u8>,
}
impl Output<'_> {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        let mut out = std::io::stdout().lock();
        if self.prefix.is_empty() {
            out.write_all(data)?;
        } else {
            self.line.extend_from_slice(data);
            while let Some(end) = self.line.iter().position(|b| *b == b'\n') {
                let line = self.line.drain(..=end).collect::<Vec<_>>();
                out.write_all(self.prefix.as_bytes())?;
                out.write_all(&line)?;
            }
        }
        out.flush()?;
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        if !self.line.is_empty() {
            self.write(b"\n")?;
        }
        Ok(())
    }
    fn copy(&mut self, file: &mut File, start: u64, end: u64) -> Result<()> {
        file.seek(SeekFrom::Start(start))?;
        let mut left = file.take(end.saturating_sub(start));
        let mut buf = vec![0; 65536];
        loop {
            let n = left.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            self.write(&buf[..n])?;
        }
    }
}
pub fn show(dir: &Path, lines: Option<usize>, follow: bool, prefix: &str) -> Result<()> {
    let mut out = Output {
        prefix,
        line: vec![],
    };
    let path = dir.join("output");
    let mut next = 0;
    if path.try_exists()? {
        let _guard = guard(dir, false)?;
        let mut current = File::open(&path)?;
        let len = current.metadata()?.len();
        let mut old = File::open(dir.join("output.1")).ok();
        let old_len = old
            .as_ref()
            .map_or(Ok(0), |f| f.metadata().map(|m| m.len()))?;
        // An unterminated last line counts as a line of its own.
        let mut left = lines.unwrap_or(usize::MAX);
        let mut last = *b"\n";
        if len > 0 {
            current.read_exact_at(&mut last, len - 1)?;
        }
        if last[0] != b'\n' {
            left = left.saturating_sub(1);
        }
        let (first, start) = if lines == Some(0) {
            (old_len, len)
        } else if lines.is_none() {
            (0, 0)
        } else if let Some(at) = tail(&current, len, &mut left)? {
            (old_len, at)
        } else if let Some(f) = &old {
            (tail(f, old_len, &mut left)?.unwrap_or(0), 0)
        } else {
            (0, 0)
        };
        if let Some(f) = &mut old {
            out.copy(f, first, old_len)?;
        }
        out.copy(&mut current, start, len)?;
        next = base(dir) + len;
    }
    if !follow {
        return out.finish();
    }
    let mut changes = events::Changes::logs(dir);
    loop {
        let st = state(dir)?;
        let active =
            st["Running"] == true || st["Restarting"] == true || st["Status"] == "starting";
        let mut idle = true;
        if path.try_exists()? {
            let _guard = guard(dir, false)?;
            let mut file = File::open(&path)?;
            let removed = base(dir);
            let end = removed + file.metadata()?.len();
            next = next.max(removed);
            if end > next {
                out.copy(&mut file, next - removed, end - removed)?;
                next = end;
                idle = false;
            }
        }
        if idle {
            if !active {
                break;
            }
            changes.wait(Duration::from_secs(1), Duration::from_millis(50));
        }
    }
    out.finish()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_keeps_every_byte() -> Result<()> {
        // A real filesystem exercises the in-place removal, tmpfs the fallback.
        for place in ["/tmp", "/dev/shm"] {
            let t = Stage::new(place)?;
            let path = t.0.join("output");
            let mut writer = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut all = vec![];
            for n in 0..3000 {
                writeln!(writer, "line {n}")?;
                writeln!(all, "line {n}")?;
            }
            assert!(!rotate(&t.0, 1 << 20)?);
            assert!(rotate(&t.0, 10000)?);
            writeln!(writer, "after")?;
            writeln!(all, "after")?;
            let mut joined = fs::read(t.0.join("output.1"))?;
            assert_eq!(base(&t.0), joined.len() as u64);
            joined.extend(fs::read(&path)?);
            assert!(joined == all);
        }
        Ok(())
    }
    #[test]
    fn last_lines() -> Result<()> {
        let t = Stage::new("/tmp")?;
        let path = t.0.join("x");
        fs::write(&path, "a\nbb\nccc\n")?;
        let f = File::open(&path)?;
        // The final newline ends the last line.
        assert_eq!(tail(&f, 9, &mut 1)?, Some(5));
        assert_eq!(tail(&f, 9, &mut 2)?, Some(2));
        assert_eq!(tail(&f, 9, &mut 3)?, None);
        Ok(())
    }
}

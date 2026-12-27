//! Follow Core log records and container generations independently of a
//! Docker daemon. No synthetic timestamps for legacy unindexed output.
use super::*;

pub(super) async fn stdin(dir: &Path, mut reader: impl tokio::io::AsyncRead + Unpin) -> Result<()> {
    let start = Instant::now();
    let mut generation = None;
    while start.elapsed() < Duration::from_secs(60) && dir.is_dir() {
        if let Ok(st) = read(&dir.join("state"))
            && let Some(token) = st["Token"].as_str()
        {
            if generation.get_or_insert_with(|| token.to_string()) != token {
                break;
            }
            let path = api_io::socket(token)?;
            if let Ok(mut writer) = tokio::net::UnixStream::connect(path).await {
                tokio::io::copy(&mut reader, &mut writer).await?;
                writer.shutdown().await?;
                return Ok(());
            }
            if st["Status"] == "exited" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("Container input unavailable")
}

fn stamp(ns: u64) -> Result<String> {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(ns as i128)?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z ",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.nanosecond()
    ))
}
pub(super) fn bound(raw: &str) -> Result<u64> {
    let (s, frac) = raw.split_once('.').unwrap_or((raw, ""));
    ensure!(
        frac.len() <= 9 && frac.bytes().all(|b| b.is_ascii_digit()),
        "Invalid fractional seconds"
    );
    let ns = format!("{frac:0<9}").parse::<u64>()?;
    s.parse::<u64>()?
        .checked_mul(1_000_000_000)
        .and_then(|a| a.checked_add(ns))
        .context("Invalid timestamp")
}

pub(super) struct Options {
    pub stdout: bool,
    pub stderr: bool,
    pub timestamps: bool,
    pub since: u64,
    pub until: u64,
    pub follow: bool,
    pub tail: Option<usize>,
}
impl Options {
    fn include(&self, r: &api_io::Record) -> bool {
        (if r.channel == 1 {
            self.stdout
        } else {
            self.stderr
        }) && (self.since..=self.until).contains(&r.nano)
    }
    pub(super) fn run(
        self,
        dir: &Path,
        mut cursor: api_io::Cursor,
        tx: &Sender<Bytes>,
    ) -> Result<()> {
        let mut skip = 0;
        if let Some(n) = self.tail
            && n > 0
        {
            // Count once without holding a complete copy of large logs in memory.
            let mut scan = api_io::Cursor::new(dir, false)?;
            let mut partial = [false; 2];
            while let Some(r) = scan.next()? {
                if tx.is_closed() {
                    return Ok(());
                }
                if self.include(&r) {
                    skip += r.data.iter().filter(|b| **b == b'\n').count();
                    partial[r.channel as usize - 1] = !r.data.ends_with(b"\n");
                }
            }
            skip = (skip + partial.iter().filter(|v| **v).count()).saturating_sub(n);
        }
        let mut begin = [true; 2];
        let started = Instant::now();
        let mut draining = false;
        while !tx.is_closed() {
            if let Some(r) = cursor.next()? {
                if !self.include(&r) {
                    continue;
                }
                let mut buf = Vec::with_capacity(r.data.len() + 64);
                let bol = &mut begin[r.channel as usize - 1];
                for slice in r.data.split_inclusive(|b| *b == b'\n') {
                    if skip > 0 {
                        if slice.ends_with(b"\n") {
                            skip -= 1;
                        }
                        continue;
                    }
                    if self.timestamps && *bol {
                        buf.extend_from_slice(stamp(r.nano)?.as_bytes());
                    }
                    buf.extend_from_slice(slice);
                    *bol = slice.ends_with(b"\n");
                    if buf.len() >= 16384 {
                        if tx.blocking_send(frame(r.channel, &buf)).is_err() {
                            return Ok(());
                        }
                        buf.clear();
                    }
                }
                if !buf.is_empty() && tx.blocking_send(frame(r.channel, &buf)).is_err() {
                    break;
                }
                continue;
            }
            if !self.follow || draining {
                break;
            }
            let fin = read(&dir.join("state")).is_ok_and(|s| s["Status"] == "exited");
            let pending =
                !dir.join("state").exists() && started.elapsed() > Duration::from_secs(60);
            if fin
                || !dir.is_dir()
                || pending
                || time::OffsetDateTime::now_utc().unix_timestamp_nanos() > self.until as i128
            {
                draining = true;
                continue;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

fn ended(st: &Value) -> bool {
    st["Status"] == "exited" && st["ExitCode"].is_i64()
}
pub(super) fn wait(id: String, cond: &str) -> Result<Reply> {
    let dir = Path::new(BASE).join(&id);
    wait_for(dir, id, cond)
}
fn wait_for(dir: PathBuf, id: String, cond: &str) -> Result<Reply> {
    let removed = cond == "removed";
    let next = cond == "next-exit";
    // Capture the initial generation synchronously, before returning response
    // headers. A short job can start and finish between two polls.
    let initial = state(&dir)?;
    let ignore = if ended(&initial) {
        initial["Token"].clone()
    } else {
        Value::Null
    };
    let previous = read(&dir.join("api-exit")).ok().map(|v| v["Token"].clone());
    let (tx, res) = stream();
    tokio::spawn(async move {
        let mut last = initial;
        let mut grace = None;
        loop {
            let value = if !dir.is_dir() {
                let tomb = read(&Path::new(LIVE).join(format!("{id}.exit"))).ok();
                let code = tomb
                    .and_then(|t| t["StatusCode"].as_i64())
                    .or_else(|| last["ExitCode"].as_i64());
                Some(json!({"StatusCode":code.unwrap_or(if removed{0}else{-1})}))
            } else if removed {
                None
            } else if ended(&last) && (!next || last["Token"] != ignore) {
                Some(json!({"StatusCode":last["ExitCode"]}))
            } else if next
                && let Ok(record) = read(&dir.join("api-exit"))
                && Some(&record["Token"]) != previous.as_ref()
                && record["Token"] != ignore
            {
                Some(json!({"StatusCode":record["StatusCode"]}))
            } else if !next && last["Status"] == "created" {
                Some(json!({"StatusCode":0}))
            } else if last["Status"] == "exited"
                && last["ExitCode"].is_null()
                && grace.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2)
            {
                Some(json!({"StatusCode":-1,"Error":{"Message":"Exit code unavailable"}}))
            } else {
                None
            };
            if let Some(status) = value {
                let _ = tx.send(Bytes::from(format!("{status}\n"))).await;
                break;
            }
            tokio::select! {_=tx.closed()=>break,_=tokio::time::sleep(Duration::from_millis(40))=>{}}
            let path = dir.clone();
            match tokio::task::spawn_blocking(move || state(&path)).await {
                Ok(Ok(value)) if dir.is_dir() => last = value,
                _ if !dir.is_dir() => continue,
                _ => {
                    let _=tx.send(Bytes::from_static(b"{\"StatusCode\":-1,\"Error\":{\"Message\":\"Container unavailable\"}}\n")).await;
                    break;
                }
            }
        }
    });
    Ok(res)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn next_exit_catches_jobs_shorter_than_a_poll() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let path = stage.0.join("state");
        fs::write(
            &path,
            br#"{"Token":"previous","Status":"exited","ExitCode":0}"#,
        )?;
        let response = wait_for(stage.0.clone(), random_id()?, "next-exit")?;
        // No intermediate running state is visible to the waiter.
        fs::write(
            &path,
            br#"{"Token":"next","Status":"exited","ExitCode":17}"#,
        )?;
        let body = timeout(Duration::from_secs(2), response.into_body().collect())
            .await??
            .to_bytes();
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(value["StatusCode"], 17);
        Ok(())
    }
    #[test]
    fn log_tail_preserves_stream_and_timestamp() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        fs::write(stage.0.join("api-logs"), "open")?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'a\\nb\\n' >&2"]);
        let record = api_io::record(&mut cmd, &stage.0, &json!({}))?.unwrap();
        assert!(cmd.status()?.success());
        drop(cmd);
        record.finish();
        let opts = Options {
            stdout: false,
            stderr: true,
            timestamps: true,
            since: 0,
            until: u64::MAX,
            follow: false,
            tail: Some(1),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(3);
        opts.run(&stage.0, api_io::Cursor::new(&stage.0, false)?, &tx)?;
        let bytes = rx.try_recv()?;
        assert_eq!(bytes[0], 2);
        assert!(bytes.ends_with(b"Z b\n"));
        assert!(rx.try_recv().is_err());
        Ok(())
    }
    #[test]
    fn docker_log_clock() -> Result<()> {
        assert_eq!(bound("1.001")?, 1_001_000_000);
        assert_eq!(stamp(bound("1.001")?)?, "1970-01-01T00:00:01.001000000Z ");
        assert!(bound("1.xyz").is_err());
        assert!(bound("18446744073709551615").is_err());
        Ok(())
    }
}

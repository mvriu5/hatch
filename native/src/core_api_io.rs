//! Per-generation attach socket and bounded, timestamped stream journal.
//! Only Docker-created containers incur the journal cost.
use super::*;
use std::{
    io::{self, Seek, SeekFrom, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::UnixListener,
    },
    sync::{Arc, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) struct Input(PathBuf);
impl Drop for Input {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub(super) fn socket(token: &str) -> Result<PathBuf> {
    ensure!(identity::full_id(token), "Invalid generation");
    Ok(Path::new(LIVE).join(format!("stdin-{token}")))
}
pub(super) fn input(
    cmd: &mut Command,
    dir: &Path,
    token: &str,
    meta: &Value,
) -> Result<Option<Input>> {
    if meta["StdinOpen"] != true {
        return Ok(None);
    }
    let path = socket(token)?;
    let server = UnixListener::bind(&path)?;
    let guard = Input(path);
    fs::set_permissions(&guard.0, fs::Permissions::from_mode(0o600))?;
    let once = fs::read_to_string(dir.join("api-logs")).is_ok_and(|s| s.trim() == "once");
    let (reader, mut writer) = io::pipe()?;
    cmd.stdin(reader);
    // The monitor owns stdin. Reattaching never routes input to a newer run.
    thread::Builder::new().name("stdin".into()).spawn(move || {
        for mut stream in server.incoming().map_while(Result::ok) {
            if io::copy(&mut stream, &mut writer).is_err() || once {
                break;
            }
        }
    })?;
    Ok(Some(guard))
}

const CHUNK: usize = 16384;
struct Writer {
    dir: PathBuf,
    raw: File,
    log: File,
    used: u64,
    limit: u64,
}
fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}
impl Writer {
    fn push(&mut self, channel: u8, data: &[u8]) -> Result<()> {
        self.raw.write_all(data)?;
        if self.used >= self.limit {
            let path = self.dir.join("api.current");
            fs::rename(&path, self.dir.join("api.previous"))?;
            self.log = append(&path)?;
            self.used = 0;
        }
        let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        let mut bytes = Vec::with_capacity(11 + data.len());
        bytes.push(channel);
        bytes.extend_from_slice(&ts.to_le_bytes());
        bytes.extend_from_slice(&(data.len() as u16).to_le_bytes());
        bytes.extend_from_slice(data);
        self.log.write_all(&bytes)?;
        self.used += bytes.len() as u64;
        Ok(())
    }
}

pub(super) struct Output(Vec<thread::JoinHandle<Result<()>>>);
impl Output {
    pub(super) fn finish(self) {
        for t in self.0 {
            if let Ok(Err(err)) = t.join() {
                eprintln!("Hatch API log: {err}");
            }
        }
    }
}
pub(super) fn record(cmd: &mut Command, dir: &Path, meta: &Value) -> Result<Option<Output>> {
    if !dir.join("api-logs").is_file() {
        return Ok(None);
    }
    let log = append(&dir.join("api.current"))?;
    let used = log.metadata()?.len();
    let writer = Arc::new(Mutex::new(Writer {
        dir: dir.to_owned(),
        raw: append(&dir.join("output"))?,
        log,
        used,
        limit: meta["LogMax"].as_u64().unwrap_or(logs::LIMIT),
    }));
    let mut handles = vec![];
    for channel in [1, 2] {
        let (mut reader, pipe) = io::pipe()?;
        if channel == 1 {
            cmd.stdout(pipe);
        } else {
            cmd.stderr(pipe);
        }
        let sink = writer.clone();
        handles.push(thread::Builder::new().name("api-log".into()).spawn(
            move || -> Result<()> {
                let mut buf = [0; CHUNK];
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        return Ok(());
                    }
                    sink.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(channel, &buf[..n])?;
                }
            },
        )?);
    }
    Ok(Some(Output(handles)))
}

pub(super) struct Record {
    pub channel: u8,
    pub nano: u64,
    pub data: Vec<u8>,
}
fn next_record(f: &mut File) -> Result<Option<Record>> {
    let mut h = [0u8; 11];
    let pos = f.stream_position()?;
    let read = (|| -> io::Result<Record> {
        f.read_exact(&mut h)?;
        let n = u16::from_le_bytes([h[9], h[10]]) as usize;
        if n == 0 || n > CHUNK || !matches!(h[0], 1 | 2) {
            return Err(io::Error::other("Invalid log record"));
        }
        let mut data = vec![0; n];
        f.read_exact(&mut data)?;
        Ok(Record {
            channel: h[0],
            nano: u64::from_le_bytes(h[1..9].try_into().unwrap()),
            data,
        })
    })();
    match read {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            f.seek(SeekFrom::Start(pos))?;
            Ok(None)
        }
        other => Ok(Some(other?)),
    }
}

pub(super) struct Cursor {
    path: PathBuf,
    previous: Option<File>,
    current: File,
}
impl Cursor {
    pub(super) fn new(dir: &Path, skip: bool) -> Result<Self> {
        let path = dir.join("api.current");
        let mut current = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        let previous = if skip {
            current.seek(SeekFrom::End(0))?;
            None
        } else {
            File::open(dir.join("api.previous")).ok()
        };
        Ok(Self {
            path,
            previous,
            current,
        })
    }
    pub(super) fn next(&mut self) -> Result<Option<Record>> {
        if let Some(f) = &mut self.previous {
            if let Some(r) = next_record(f)? {
                return Ok(Some(r));
            }
            self.previous = None;
        }
        if let Some(r) = next_record(&mut self.current)? {
            return Ok(Some(r));
        }
        if let Ok(meta) = fs::metadata(&self.path)
            && meta.ino() != self.current.metadata()?.ino()
        {
            if let Some(r) = next_record(&mut self.current)? {
                return Ok(Some(r));
            }
            self.current = File::open(&self.path)?;
            return next_record(&mut self.current);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stream_records_survive_rotation() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let mut writer = Writer {
            dir: stage.0.clone(),
            raw: append(&stage.0.join("output"))?,
            log: append(&stage.0.join("api.current"))?,
            used: 0,
            limit: 1,
        };
        writer.push(1, b"one\n")?;
        let mut cursor = Cursor::new(&stage.0, true)?;
        writer.push(2, b"two\n")?;
        assert_eq!(cursor.next()?.unwrap().channel, 2);
        assert!(cursor.next()?.is_none());
        let mut cursor = Cursor::new(&stage.0, false)?;
        assert_eq!(cursor.next()?.unwrap().data, b"one\n");
        assert_eq!(cursor.next()?.unwrap().data, b"two\n");
        assert_eq!(fs::read(stage.0.join("output"))?, b"one\ntwo\n");
        Ok(())
    }
}

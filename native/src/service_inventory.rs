use super::*;
use std::{
    collections::HashMap,
    ffi::CString,
    fs::File,
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
};
use tokio::io::unix::AsyncFd;

/// Built once per inventory version. The authoritative state remains on disk.
pub(super) struct Index {
    pub rows: Vec<Value>,
    names: HashMap<String, usize>,
    projects: HashMap<String, HashMap<String, Vec<usize>>>,
}
impl Index {
    pub(super) fn new(rows: Vec<Value>) -> Self {
        let mut index = Self {
            rows,
            names: HashMap::new(),
            projects: HashMap::new(),
        };
        for (pos, row) in index.rows.iter().enumerate() {
            if let Some(name) = row["Names"].as_str() {
                index.names.entry(name.to_owned()).or_insert(pos);
            }
            if let (Some(project), Some(service)) =
                (row["Project"].as_str(), row["Service"].as_str())
                && !project.is_empty()
                && !service.is_empty()
            {
                index
                    .projects
                    .entry(project.into())
                    .or_default()
                    .entry(service.into())
                    .or_default()
                    .push(pos);
            }
        }
        index
    }
    pub(super) fn by_name(&self, key: &str) -> Option<&str> {
        self.rows[*self.names.get(key)?]["ID"]
            .as_str()
            .filter(|id| identity::full_id(id))
    }
    pub(super) fn members(
        &self,
        project: &str,
        service: &str,
    ) -> Result<impl Iterator<Item = &Value>> {
        let members = self
            .projects
            .get(project)
            .and_then(|p| p.get(service))
            .with_context(|| format!("Missing service {service}"))?;
        Ok(members.iter().map(|&i| &self.rows[i]))
    }
}

/// Core updates the directory mtime after each atomic state commit. Registration
/// before taking the snapshot also catches changes during a slow first scan.
pub(crate) struct Changes(AsyncFd<File>);
impl Changes {
    pub(crate) fn watch(path: &Path) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_encoded_bytes())?;
        // SAFETY: a successful inotify_init1 returns a new, owned descriptor.
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: checked above; File is its sole owner.
        let fd = unsafe { File::from_raw_fd(raw) };
        let mask = libc::IN_ATTRIB
            | libc::IN_MODIFY
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_MOVE_SELF
            | libc::IN_DELETE_SELF
            | libc::IN_ONLYDIR;
        // SAFETY: fd and the NUL-terminated path stay valid through this call.
        if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the owned nonblocking File remains registered on this
        // descriptor until drop, and is only ever borrowed for reads.
        Ok(Self(unsafe { AsyncFd::register(fd) }?))
    }
    pub(crate) async fn changed(&self) -> io::Result<()> {
        let mut buf = [0_u8; 4096];
        self.0
            .async_io(tokio::io::Interest::READABLE, |mut fd| fd.read(&mut buf))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn index_preserves_replicas_and_separates_projects() {
        let id = "1".repeat(64);
        let rows = vec![
            json!({"Names":"app","ID":id,"Project":"A","Service":"web"}),
            json!({"Project":"A","Service":"web"}),
            json!({"Project":"B","Service":"web"}),
        ];
        let idx = Index::new(rows);
        assert_eq!(idx.by_name("app"), Some(id.as_str()));
        assert_eq!(idx.members("A", "web").unwrap().count(), 2);
        assert_eq!(idx.members("B", "web").unwrap().count(), 1);
        assert!(idx.members("A", "db").is_err());
    }

    #[tokio::test]
    async fn directory_update_wakes_watcher() -> Result<()> {
        let path = std::env::temp_dir().join(format!("hatch-watcher-{}", std::process::id()));
        std::fs::create_dir(&path)?;
        let watch = Changes::watch(&path)?;
        for _ in 0..3 {
            File::open(&path)?.set_modified(std::time::SystemTime::now())?;
            timeout(Duration::from_secs(2), watch.changed()).await??;
        }
        std::fs::remove_dir(path)?;
        Ok(())
    }
}

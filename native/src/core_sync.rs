//! Copy edited files into running containers (develop.watch in Compose).
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::{
        fd::AsRawFd,
        unix::fs::{PermissionsExt, chown},
    },
    time::SystemTime,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Sync,
    Restart,
    SyncRestart,
    Rebuild,
}
#[derive(Debug, Clone)]
pub struct Rule {
    pub action: Action,
    pub path: PathBuf,
    pub target: String,
    pub ignore: Vec<String>,
}
fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, tail)) => text.strip_prefix(head).is_some_and(|rest| {
            let tail = tail.trim_start_matches('*');
            (0..=rest.len())
                .filter(|i| rest.is_char_boundary(*i))
                .any(|i| glob(tail, &rest[i..]))
        }),
    }
}
/// A pattern without a slash matches a name at any depth.
fn ignored(rel: &Path, patterns: &[String]) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let full = rel.to_str().unwrap_or_default();
    name == ".git"
        || patterns.iter().any(|p| {
            let p = p.trim_start_matches("./").trim_end_matches('/');
            let p = p.strip_suffix("/**").unwrap_or(p);
            match p.strip_prefix("**/") {
                Some(p) if !p.contains('/') => glob(p, name),
                _ if p.contains('/') => glob(p.trim_start_matches('/'), full),
                _ => glob(p, name),
            }
        })
}
/// A rule for a single file has an empty relative path.
fn join(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(rel)
    }
}
type Index = BTreeMap<PathBuf, (SystemTime, u64)>;
fn scan(root: &Path, rel: &Path, ignore: &[String], out: &mut Index) -> Result<()> {
    let path = join(root, rel);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        // Editors replace files while the scan is running.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_file() {
        out.insert(rel.to_owned(), (meta.modified()?, meta.len()));
        ensure!(
            out.len() <= 50000,
            "Watch a smaller directory or ignore more files (50,000 files maximum)"
        );
    } else if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let rel = rel.join(entry?.file_name());
            if !ignored(&rel, ignore) {
                scan(root, &rel, ignore, out)?;
            }
        }
    }
    Ok(())
}
/// Files that are new or changed, and files that are gone.
fn diff(old: &Index, new: &Index) -> (Vec<PathBuf>, Vec<PathBuf>) {
    (
        new.iter()
            .filter(|(k, v)| old.get(*k) != Some(v))
            .map(|(k, _)| k.clone())
            .collect(),
        old.keys()
            .filter(|k| !new.contains_key(*k))
            .cloned()
            .collect(),
    )
}
fn parents(dir: &Path, uid: u32, gid: u32) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        parents(parent, uid, gid)?;
    }
    fs::create_dir(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    chown(dir, Some(uid), Some(gid))?;
    Ok(())
}
fn explain(e: anyhow::Error, target: &Path) -> anyhow::Error {
    let fixed = e
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.raw_os_error() == Some(libc::EROFS));
    let hint = if fixed {
        ". Syncing needs read_only: false"
    } else {
        ""
    };
    e.context(format!("Cannot write {}{hint}", target.display()))
}
/// Replace files inside a running container. The thread changes its root to
/// the container first, so links in the container cannot lead to the host.
fn apply(id: &str, changed: Vec<(File, PathBuf)>, removed: Vec<PathBuf>) -> Result<()> {
    let dir = Path::new(BASE).join(id);
    let st = state(&dir)?;
    ensure!(st["Running"] == true, "Container is not running");
    let pid = st["Pid"].as_u64().context("Missing PID")?;
    let root = File::open(format!("/proc/{pid}/root"))?;
    // The process still belongs to this container, so the root does as well.
    ensure!(
        fs::read_to_string(format!("/proc/{pid}/cgroup"))?
            .lines()
            .any(|l| l.ends_with(&format!("/hatch-core/{id}"))),
        "Container stopped"
    );
    let user = read(&dir.join("config.json"))?["process"]["user"].clone();
    let uid = user["uid"].as_u64().unwrap_or(0) as u32;
    let gid = user["gid"].as_u64().unwrap_or(0) as u32;
    let token = random_id()?[..12].to_owned();
    std::thread::spawn(move || -> Result<()> {
        // SAFETY: only this thread gets its own root and working directory.
        // The descriptor stays open and the path is a static string.
        let ok = unsafe {
            libc::unshare(libc::CLONE_FS) == 0
                && libc::fchdir(root.as_raw_fd()) == 0
                && libc::chroot(c".".as_ptr()) == 0
                && libc::chdir(c"/".as_ptr()) == 0
        };
        if !ok {
            return Err(std::io::Error::last_os_error().into());
        }
        for (mut source, target) in changed {
            let folder = target.parent().context("Invalid target")?;
            parents(folder, uid, gid).map_err(|e| explain(e, &target))?;
            let mode = match fs::metadata(&target) {
                Ok(m) => m.permissions().mode(),
                Err(_) => source.metadata()?.permissions().mode(),
            };
            // Readers see either the old or the new file.
            let tmp = folder.join(format!(".hatch-{token}"));
            let result = (|| -> Result<()> {
                let mut out = File::create(&tmp)?;
                std::io::copy(&mut source, &mut out)?;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(mode & 0o777))?;
                chown(&tmp, Some(uid), Some(gid))?;
                fs::rename(&tmp, &target)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            result.map_err(|e| explain(e, &target))?;
        }
        for target in removed {
            match fs::remove_file(&target) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    })
    .join()
    .unwrap_or_else(|_| Err(anyhow::anyhow!("Sync thread failed")))
}
fn update(id: &str, rule: &Rule, changed: &[PathBuf], removed: &[PathBuf]) -> Result<()> {
    if rule.action != Action::Restart {
        let mut files = vec![];
        for rel in changed {
            // A file that vanished again shows up as removed in the next scan.
            if let Ok(f) = File::open(join(&rule.path, rel)) {
                files.push((f, join(Path::new(&rule.target), rel)));
            }
        }
        apply(
            id,
            files,
            removed
                .iter()
                .map(|r| join(Path::new(&rule.target), r))
                .collect(),
        )?;
    }
    if rule.action != Action::Sync {
        mutate("restart", id)?;
    }
    Ok(())
}
struct Watch<'a> {
    service: &'a str,
    rule: &'a Rule,
    index: Index,
}
/// Blocks until the process is interrupted.
pub fn watch(
    rules: &[(String, Rule)],
    id: &dyn Fn(&str) -> Result<String>,
    rebuild: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    ensure!(!rules.is_empty(), "No service has develop.watch rules");
    let index = |rule: &Rule| -> Result<Index> {
        let mut out = Index::new();
        scan(&rule.path, Path::new(""), &rule.ignore, &mut out)?;
        Ok(out)
    };
    let mut watches = vec![];
    for (service, rule) in rules {
        ensure!(
            rule.path.exists(),
            "Watched path {} missing",
            rule.path.display()
        );
        watches.push(Watch {
            service,
            rule,
            index: index(rule)?,
        });
    }
    println!(
        "Watching {} files. Press Ctrl+C to stop.",
        watches.iter().map(|w| w.index.len()).sum::<usize>()
    );
    let mut pending = BTreeSet::new();
    loop {
        let begin = Instant::now();
        let mut quiet = true;
        for w in &mut watches {
            let next = index(w.rule)?;
            let (changed, removed) = diff(&w.index, &next);
            w.index = next;
            if changed.is_empty() && removed.is_empty() {
                continue;
            }
            quiet = false;
            if w.rule.action == Action::Rebuild {
                pending.insert(w.service);
                continue;
            }
            let count = changed.len() + removed.len();
            match id(w.service).and_then(|id| update(&id, w.rule, &changed, &removed)) {
                Ok(()) => println!("{}: {count} files updated", w.service),
                Err(e) => eprintln!("{}: {e:#}", w.service),
            }
        }
        // Collect a burst of edits into one build.
        if quiet {
            for service in std::mem::take(&mut pending) {
                match rebuild(service) {
                    Ok(()) => println!("{service}: rebuilt"),
                    Err(e) => eprintln!("{service}: {e:#}"),
                }
            }
        }
        // Slow Windows folders get more time between two scans.
        std::thread::sleep((begin.elapsed() * 2).max(Duration::from_millis(300)));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_patterns() {
        let list = ["node_modules/", "*.log", "build/out", "**/tmp"].map(String::from);
        for hit in [
            "node_modules",
            "a/node_modules",
            "a/x.log",
            "build/out",
            "b/tmp",
            ".git",
        ] {
            assert!(ignored(Path::new(hit), &list), "{hit}");
        }
        for miss in ["src", "x.logs", "a/build/out", "out"] {
            assert!(!ignored(Path::new(miss), &list), "{miss}");
        }
    }
    #[test]
    fn find_changes() {
        let at = |n| (SystemTime::UNIX_EPOCH + Duration::from_secs(n), 1);
        let old = Index::from([
            ("a".into(), at(1)),
            ("b".into(), at(1)),
            ("c".into(), at(1)),
        ]);
        let new = Index::from([
            ("a".into(), at(1)),
            ("b".into(), at(2)),
            ("d".into(), at(1)),
        ]);
        let (changed, removed) = diff(&old, &new);
        assert_eq!(changed, [PathBuf::from("b"), "d".into()]);
        assert_eq!(removed, [PathBuf::from("c")]);
    }
}

//! Downloaded layers and build steps that survive a single pull or build.
use super::*;

const LAYERS: u64 = 5 * 1024 * 1024 * 1024;

pub fn dir() -> PathBuf {
    Path::new(ROOT).join("cache")
}
fn guard(name: &str) -> Result<File> {
    mkdir(&dir())?;
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir().join(name))?)
}
/// Several pulls may share the layer cache. Pruning needs it alone.
pub fn layers() -> Result<(File, PathBuf)> {
    let lock = guard("layers.lock")?;
    lock.lock_shared()?;
    let path = dir().join("layers");
    mkdir(&path)?;
    Ok((lock, path))
}
/// A build may already hold the catalog lock. Never wait behind a prune here.
pub fn try_layers() -> Result<(File, PathBuf)> {
    let lock = guard("layers.lock")?;
    lock.try_lock_shared()?;
    Ok((lock, dir().join("layers/sha256")))
}
/// Builds can overlap. Mount cache eviction requires exclusive ownership.
pub fn build_lease() -> Result<File> {
    let lock = guard("build.lock")?;
    lock.lock_shared()?;
    Ok(lock)
}
pub fn prune_builds() -> Result<u64> {
    let lock = guard("build.lock")?;
    lock.try_lock().context("Build in progress")?;
    let path = dir().join("mounts");
    if !path.try_exists()? {
        return Ok(0);
    }
    ensure!(fs::symlink_metadata(&path)?.is_dir(), "Invalid build cache");
    let bytes = system::allocated(std::slice::from_ref(&path))?;
    fs::remove_dir_all(path)?;
    Ok(bytes)
}
fn excess(mut files: Vec<(std::time::SystemTime, u64, PathBuf)>, limit: u64) -> Vec<PathBuf> {
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut out = vec![];
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        total -= len;
        out.push(path);
    }
    out
}
fn trim(limit: u64) -> Result<()> {
    let base = dir().join("layers/sha256");
    if !base.is_dir() {
        return Ok(());
    }
    let mut files = vec![];
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let m = entry.metadata()?;
        if m.is_file() {
            files.push((m.modified()?, m.len(), entry.path()));
        }
    }
    for path in excess(files, limit) {
        fs::remove_file(path)?;
    }
    Ok(())
}
/// Mark the layers of one image as recently used and drop the oldest others.
pub fn used(lock: File, blobs: &[String]) -> Result<()> {
    for hash in blobs {
        if identity::full_id(hash)
            && let Ok(f) = File::open(dir().join("layers/sha256").join(hash))
        {
            f.set_modified(std::time::SystemTime::now())?;
        }
    }
    drop(lock);
    let lock = guard("layers.lock")?;
    if lock.try_lock().is_ok() {
        trim(LAYERS)?;
    }
    Ok(())
}
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [] => {
            for name in ["layers", "mounts"] {
                let path = dir().join(name);
                let mut size = 0;
                if path.is_dir() {
                    let out = Command::new("/usr/bin/du")
                        .args(["-s", "--block-size=1", "--"])
                        .arg(path)
                        .output()?;
                    size = String::from_utf8(out.stdout)?
                        .split_whitespace()
                        .next()
                        .context("Missing cache size")?
                        .parse::<u64>()?;
                }
                println!("{}", json!({"Cache":name,"Bytes":size}));
            }
        }
        [op] if op == "prune-builds" => println!("{}", prune_builds()?),
        [op] if op == "prune" => {
            prune_builds()?;
            let lock = guard("layers.lock")?;
            lock.lock()?;
            trim(0)?;
        }
        _ => anyhow::bail!("Expected cache or cache prune"),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oldest_layers_go_first() {
        let at = |s| std::time::UNIX_EPOCH + Duration::from_secs(s);
        let files = vec![
            (at(3), 5, "new".into()),
            (at(1), 5, "old".into()),
            (at(2), 5, "mid".into()),
        ];
        assert_eq!(excess(files.clone(), 10), [PathBuf::from("old")]);
        assert!(excess(files.clone(), 15).is_empty());
        assert_eq!(excess(files, 0).len(), 3);
    }
}

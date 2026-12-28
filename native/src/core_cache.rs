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
    let mut bytes = 0;
    for name in ["mounts", "steps"] {
        let path = dir().join(name);
        if path.try_exists()? {
            ensure!(fs::symlink_metadata(&path)?.is_dir(), "Invalid build cache");
            bytes += system::allocated(std::slice::from_ref(&path))?;
            fs::remove_dir_all(path)?;
        }
    }
    write(&dir().join("generation"), &json!(random_id()?))?;
    Ok(bytes)
}
pub(super) fn generation() -> Result<Value> {
    let path = dir().join("generation");
    if path.try_exists()? {
        read(&path)
    } else {
        Ok(Value::Null)
    }
}

/// Build leases exclude prune. Atomic directory replacement also allows a
/// later successful build to repair an unreadable or damaged checkpoint.
pub(super) fn publish_steps(pending: &Path) -> Result<()> {
    if !pending.try_exists()? {
        return Ok(());
    }
    let base = dir().join("steps");
    mkdir(&base)?;
    for item in fs::read_dir(pending)? {
        let item = item?;
        if !item.file_name().to_str().is_some_and(identity::full_id) {
            continue;
        }
        let dest = base.join(item.file_name());
        if let Err(e) = fs::rename(item.path(), &dest) {
            if !dest.is_dir() {
                return Err(e.into());
            }
            migrate_image::exchange(&dest, &item.path())?;
        }
    }
    Ok(())
}

pub(super) fn trim_steps() -> Result<()> {
    let lock = guard("build.lock")?;
    let base = dir().join("steps");
    if lock.try_lock().is_err() || !base.is_dir() {
        return Ok(());
    }
    let mut files = vec![];
    for item in fs::read_dir(base)? {
        let entry = item?;
        if entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(identity::full_id)
        {
            let path = entry.path();
            let size = read(&path.join("layer")).and_then(|desc| {
                let blob = path.join("blobs/sha256").join(image::digest(&desc)?);
                Ok(fs::symlink_metadata(blob)?.len())
            });
            match size {
                Ok(bytes) => files.push((entry.metadata()?.modified()?, bytes, path)),
                Err(_) => fs::remove_dir_all(path)?,
            }
        }
    }
    for path in excess(files, LAYERS) {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}
fn excess(mut files: Vec<(std::time::SystemTime, u64, PathBuf)>, limit: u64) -> Vec<PathBuf> {
    files.sort();
    let mut total: u128 = files.iter().map(|f| u128::from(f.1)).sum();
    let mut out = vec![];
    for (_, len, path) in files {
        if total <= u128::from(limit) {
            break;
        }
        total -= u128::from(len);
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
            use std::io::Write;
            let mut rows = Vec::new();
            for name in ["layers", "mounts", "steps"] {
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
                writeln!(rows, "{}", json!({"Cache":name,"Bytes":size}))?;
            }
            std::io::stdout().write_all(&rows)?;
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

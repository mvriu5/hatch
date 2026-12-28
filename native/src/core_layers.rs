//! Unpacked image layers, shared by every image with the same base. A layer is
//! stored in overlay format and named after its chain ID, which covers its
//! verified content and everything below it.
use super::*;
use std::{
    collections::BTreeSet,
    ffi::{CString, OsStr},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, chown},
    },
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[path = "core_extract.rs"]
mod extract;
pub(crate) use extract::{flatten, unpack_context};

pub const LAYERS: &str = "/var/lib/hatch/core/layers";
/// The kernel accepts one page of mount options.
const DEPTH: usize = 100;
const OPAQUE: &std::ffi::CStr = c"trusted.overlay.opaque";

/// The content differs from what the image promises. Never work around this.
#[derive(Debug)]
pub struct Mismatch;
impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Layer digest mismatch")
    }
}
impl std::error::Error for Mismatch {}

fn guard() -> Result<File> {
    mkdir(Path::new(LAYERS))?;
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(Path::new(LAYERS).join(".lock"))?)
}
/// Keep new layers until their image is stored.
pub fn hold() -> Result<File> {
    let lock = guard()?;
    lock.lock_shared()?;
    Ok(lock)
}
fn valid(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}
/// Layer names of an image from bottom to top. None for a flattened image.
pub fn of(image: &Path) -> Result<Option<Vec<String>>> {
    let path = image.join("layers");
    if !path.try_exists()? {
        return Ok(None);
    }
    let names: Vec<String> = serde_json::from_value(read(&path)?)?;
    ensure!(
        !names.is_empty() && names.iter().all(|n| valid(n)),
        "Invalid image layers"
    );
    Ok(Some(names))
}
fn hash(desc: &Value) -> Result<&str> {
    desc.as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| identity::full_id(h))
        .context("Expected SHA-256 digest")
}
fn chain(diffs: &[&str]) -> Result<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for diff in diffs {
        let id = match out.last() {
            None => (*diff).to_owned(),
            Some(below) => compose::sha(format!("sha256:{below} sha256:{diff}").as_bytes())?,
        };
        out.push(id);
    }
    out.iter_mut().for_each(|id| id.truncate(32));
    Ok(out)
}
/// A new top layer must still fit within the kernel's overlay mount options.
pub(super) fn check_base(names: &[String], diffs: &[Value]) -> Result<()> {
    ensure!(
        !names.is_empty() && names.len() < DEPTH && diffs.len() == names.len(),
        "Unsupported base depth"
    );
    let ids = diffs.iter().map(hash).collect::<Result<Vec<_>>>()?;
    ensure!(names == chain(&ids)?, "Base layer IDs changed");
    Ok(())
}
fn cstring(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}
fn set_opaque(dir: &Path) -> Result<()> {
    let path = cstring(dir)?;
    // SAFETY: both strings are NUL-terminated and the value has one byte.
    let rc = unsafe { libc::lsetxattr(path.as_ptr(), OPAQUE.as_ptr(), c"y".as_ptr().cast(), 1, 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
fn is_opaque(dir: &Path) -> Result<bool> {
    let path = cstring(dir)?;
    // SAFETY: a zero-sized query only returns the length of the attribute.
    Ok(unsafe { libc::lgetxattr(path.as_ptr(), OPAQUE.as_ptr(), std::ptr::null_mut(), 0) } > 0)
}
/// Hide a name of the layers below.
fn whiteout(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        // The layer also brings its own replacement.
        Ok(m) if m.is_dir() => return set_opaque(path),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let path = cstring(path)?;
    // SAFETY: the path is a NUL-terminated string.
    if unsafe { libc::mknod(path.as_ptr(), libc::S_IFCHR, 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
/// Archives may omit parent directories. They keep the owner and mode of the
/// layers below instead of hiding them behind defaults.
fn inherit(dir: &Path, rel: &Path, below: &[PathBuf]) -> Result<()> {
    'layers: for layer in below {
        let mut path = layer.clone();
        let mut hidden = false;
        for part in rel.components() {
            hidden |= is_opaque(&path)?;
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.file_type().is_char_device() && m.rdev() == 0 => return Ok(()),
                Ok(_) => anyhow::bail!("Directory {} replaces a link", rel.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && hidden => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue 'layers,
                Err(e) => return Err(e.into()),
            }
        }
        let m = fs::metadata(&path)?;
        chown(dir, Some(m.uid()), Some(m.gid()))?;
        fs::set_permissions(dir, m.permissions())?;
        return Ok(());
    }
    Ok(())
}
fn convert(
    root: &Path,
    rel: &Path,
    listed: &extract::Directories,
    below: &[PathBuf],
) -> Result<()> {
    let dir = root.join(rel);
    let mut hidden = vec![];
    let mut opaque = false;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(target) = name.as_bytes().strip_prefix(b".wh.") {
            fs::remove_file(entry.path())?;
            if target == b".wh..opq" {
                opaque = true;
            } else if !target.starts_with(b".wh.") {
                ensure!(!matches!(target, b"" | b"." | b".."), "Invalid whiteout");
                hidden.push(dir.join(OsStr::from_bytes(target)));
            }
        } else if entry.file_type()?.is_dir() {
            convert(root, &rel.join(name), listed, below)?;
        }
    }
    for path in hidden {
        whiteout(&path)?;
    }
    if !listed.contains(rel) {
        inherit(&dir, rel, below)?;
    }
    if opaque {
        set_opaque(&dir)?;
    }
    Ok(())
}
/// Unpack the missing layers of an image. The caller keeps `hold` alive.
pub fn unpack(source: &Path, manifest: &Value, conf: &Value) -> Result<Vec<String>> {
    let layers = manifest["layers"].as_array().context("Missing layers")?;
    let diffs = conf["rootfs"]["diff_ids"]
        .as_array()
        .context("Missing layer digests")?
        .iter()
        .map(hash)
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        !layers.is_empty() && layers.len() == diffs.len() && layers.len() <= DEPTH,
        "Unsupported number of layers"
    );
    let names = chain(&diffs)?;
    let base = Path::new(LAYERS);
    let missing = (0..names.len())
        .filter(|i| !base.join(&names[*i]).is_dir())
        .collect::<Vec<_>>();
    let next = AtomicUsize::new(0);
    let ready = Mutex::new(std::collections::BTreeMap::new());
    std::thread::scope(|scope| {
        let work = || -> Result<()> {
            while let Some(i) = missing.get(next.fetch_add(1, Ordering::Relaxed)) {
                let stage = Stage::new(LAYERS)?;
                let result = extract::extract(source, &layers[*i], diffs[*i], &stage.0);
                if result.is_err() {
                    // Do not begin further layers after a failure.
                    next.store(missing.len(), Ordering::Relaxed);
                }
                let dirs = result?;
                ready.lock().unwrap().insert(*i, (stage, dirs));
            }
            Ok(())
        };
        (0..missing.len().min(4))
            .map(|_| scope.spawn(work))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|j| {
                j.join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Layer thread failed")))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<()>>()
    })?;
    // Bottom first, because a layer may inherit from those below it.
    for (i, (stage, list)) in ready.into_inner().unwrap() {
        let below = names[..i]
            .iter()
            .rev()
            .map(|n| base.join(n))
            .collect::<Vec<_>>();
        let root = stage.0.join("fs");

        convert(&root, Path::new(""), &list, &below)?;
        list.finish(&root)?;
        overlay::fix_root(&root)?;
        let dest = base.join(&names[i]);
        // Another import may have finished the same layer first.
        if let Err(e) = fs::rename(&root, &dest)
            && !dest.is_dir()
        {
            return Err(e.into());
        }
    }
    Ok(names)
}
/// Restore exactly one private, uncompressed OCI checkpoint. Extract into
/// an empty stage, and expose nothing until the whole tar digest matches.
pub(super) fn restore(source: &Path, stage: &Path, desc: &Value) -> Result<()> {
    ensure!(
        desc["mediaType"] == "application/vnd.oci.image.layer.v1.tar",
        "Invalid checkpoint type"
    );
    let id = image::digest(desc)?;
    let meta = fs::symlink_metadata(source.join("blobs/sha256").join(id))?;
    ensure!(
        meta.is_file() && desc["size"] == meta.len(),
        "Invalid checkpoint size"
    );
    extract::extract(source, desc, id, stage)?.finish(&stage.join("fs"))
}

/// Delete layers without an image. The caller holds the catalog lock.
pub(super) fn collect(retired: &mut Vec<Stage>) -> Result<()> {
    if !Path::new(LAYERS).is_dir() {
        return Ok(());
    }
    // A running import still needs its layers. The next removal tries again.
    let lock = guard()?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let mut used = BTreeSet::new();
    for image in dirs(IMAGES)? {
        used.extend(of(&image)?.into_iter().flatten());
    }
    for entry in fs::read_dir(LAYERS)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir()
            && (valid(&name) && !used.contains(&name) || name.starts_with(".tmp-"))
        {
            let trash = Stage(Path::new(LAYERS).join(format!(".tmp-{}", random_id()?)));
            fs::rename(entry.path(), &trash.0)?;
            retired.push(trash);
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chain_covers_everything_below() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let one = chain(&[&a, &b]).unwrap();
        assert_eq!(one[0], a[..32]);
        assert_ne!(one[1], chain(&[&b, &b]).unwrap()[1]);
        assert_ne!(one[1], b[..32]);
        assert!(one.iter().all(|n| valid(n)));
        assert!(!valid("../../etc"));
    }
}

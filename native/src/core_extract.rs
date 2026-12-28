//! Native OCI extraction. No archive-provided name is passed to an unpacker.
//! Every extraction starts in an empty, private stage owned by the worker.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, BufReader},
    os::unix::{
        fs::{PermissionsExt, lchown, symlink},
        io::{AsRawFd, FromRawFd},
    },
    path::Component,
};

struct Hashed<R> {
    reader: R,
    digest: Sha256,
}
impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buf)?;
        self.digest.update(&buf[..count]);
        Ok(count)
    }
}
impl<R: Read> Hashed<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            digest: Sha256::new(),
        }
    }
    fn finish(mut self, expected: &str) -> Result<()> {
        // The tar reader stops before the final padding. Include all of it
        // and finish decoding to check the stream checksum as well.
        io::copy(&mut self, &mut io::sink())?;
        if format!("{:x}", self.digest.finalize()) != expected {
            return Err(Mismatch.into());
        }
        Ok(())
    }
}

fn relative(raw: &Path) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for (depth, part) in raw.components().enumerate() {
        ensure!(depth < 128, "Image path too deep");
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => (),
            _ => anyhow::bail!("Invalid image path {}", raw.display()),
        }
    }
    Ok(path)
}

// Only directories already checked or created in this private stage are
// permitted as parents. In particular, never follow an archive symlink.
fn parents(root: &Path, rel: &Path, checked: &mut HashSet<PathBuf>) -> Result<()> {
    // Extraction only adds entries with create-new semantics. A checked
    // directory cannot be replaced by a later archive symlink.
    if rel.as_os_str().is_empty() || checked.contains(rel) {
        return Ok(());
    }
    let mut dir = root.to_owned();
    for part in rel.components() {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(m) => ensure!(m.is_dir(), "Non-directory in image path {}", rel.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&dir)?;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    checked.insert(rel.to_owned());
    Ok(())
}

struct Attrs {
    uid: u32,
    gid: u32,
    mode: u32,
    modified: i64,
    nanos: i64,
    xattrs: Vec<(CString, Vec<u8>)>,
}

// PAX timestamps are signed decimal seconds. Keep nanoseconds without
// floating point rounding, including times between -1s and the epoch.
fn pax_time(value: &str) -> Result<(i64, i64)> {
    let (sec, frac) = value.split_once('.').unwrap_or((value, ""));
    ensure!(
        frac.bytes().all(|b| b.is_ascii_digit()),
        "Invalid PAX mtime"
    );
    let mut seconds: i64 = sec.parse()?;
    let mut nanos = frac
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0i64, |n, digit| n * 10 + i64::from(digit - b'0'));
    if value.starts_with('-') && nanos != 0 {
        seconds = seconds.checked_sub(1).context("PAX mtime out of range")?;
        nanos = 1_000_000_000 - nanos;
    }
    Ok((seconds, nanos))
}

impl Attrs {
    fn read<R: Read>(item: &mut tar::Entry<'_, R>) -> Result<Self> {
        let h = item.header();
        let mut meta = Self {
            uid: h.uid()?.try_into()?,
            gid: h.gid()?.try_into()?,
            mode: h.mode()? & 0o7777,
            modified: h.mtime()?.try_into()?,
            nanos: 0,
            xattrs: vec![],
        };
        ensure!(
            meta.uid != u32::MAX && meta.gid != u32::MAX,
            "Invalid layer ownership"
        );
        for ext in item.pax_extensions()?.into_iter().flatten() {
            let ext = ext?;
            if ext.key_bytes() == b"mtime" {
                (meta.modified, meta.nanos) = pax_time(ext.value()?)?;
            }
            if let Some(key) = ext.key_bytes().strip_prefix(b"SCHILY.xattr.")
                && (key == b"security.capability"
                    || key.starts_with(b"user.") && !key.starts_with(b"user.overlay."))
            {
                meta.xattrs
                    .push((CString::new(key)?, ext.value_bytes().to_vec()));
            }
        }
        Ok(meta)
    }
    fn set(&self, path: &Path, link: bool) -> Result<()> {
        lchown(path, Some(self.uid), Some(self.gid))?;
        if !link {
            fs::set_permissions(path, fs::Permissions::from_mode(self.mode))?;
        }
        let name = cstring(path)?;
        let times = [libc::timespec {
            tv_sec: self.modified,
            tv_nsec: self.nanos,
        }; 2];
        // SAFETY: name and the two timestamps remain valid for the call.
        if unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        for (key, value) in &self.xattrs {
            // SAFETY: both C strings and the indicated byte slice are live.
            if unsafe {
                libc::lsetxattr(
                    name.as_ptr(),
                    key.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            } != 0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
}
pub(super) struct Directories(BTreeMap<PathBuf, Attrs>);
impl Directories {
    pub(super) fn contains(&self, rel: &Path) -> bool {
        self.0.contains_key(rel)
    }
    pub(super) fn finish(&self, root: &Path) -> Result<()> {
        for (rel, meta) in self.0.iter().rev() {
            meta.set(&root.join(rel), false)?;
        }
        Ok(())
    }
}

fn unpack_tar(reader: impl Read, root: &Path) -> Result<Directories> {
    let mut dirs = BTreeMap::new();
    let mut links = vec![];
    let mut checked = HashSet::new();
    let mut archive = tar::Archive::new(reader);
    for item in archive.entries()? {
        let mut item = item?;
        let kind = item.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let rel = relative(&item.path()?)?;
        ensure!(
            kind.is_dir() || rel.file_name().is_some(),
            "Invalid image root"
        );
        if let Some(name) = rel
            .file_name()
            .and_then(|s| s.as_bytes().strip_prefix(b".wh."))
        {
            ensure!(
                kind.is_file() && item.size() == 0 && !matches!(name, b"" | b"." | b".."),
                "Invalid image whiteout"
            );
        }
        if kind.is_dir() {
            parents(root, &rel, &mut checked)?;
            dirs.insert(rel, Attrs::read(&mut item)?);
            continue;
        }
        parents(root, rel.parent().unwrap(), &mut checked)?;
        let path = root.join(&rel);
        if kind.is_hard_link() {
            let to = relative(&item.link_name()?.context("Missing hard link target")?)?;
            links.push((path, to));
            continue;
        }
        let meta = Attrs::read(&mut item)?;
        if kind.is_symlink() {
            symlink(
                item.link_name()?.context("Missing symbolic link target")?,
                &path,
            )?;
        } else if kind.is_file() {
            let mut out = File::create_new(&path)?;
            ensure!(
                io::copy(&mut item, &mut out)? == item.size(),
                "Truncated image entry"
            );
        } else {
            anyhow::bail!("Unsupported special image entry {}", rel.display());
        }
        meta.set(&path, kind.is_symlink())?;
    }
    for (path, to) in links {
        parents(
            root,
            to.parent().context("Invalid hard link")?,
            &mut checked,
        )?;
        let source = root.join(to);
        ensure!(
            fs::symlink_metadata(&source)?.is_file(),
            "Invalid hard link target"
        );
        fs::hard_link(source, path)?;
    }
    Ok(Directories(dirs))
}

/// Stage a local ADD archive privately, using the same per-entry path and
/// link checks as OCI imports. ADD never interprets whiteout filenames.
pub(crate) fn unpack_context(reader: impl Read, root: &Path) -> Result<()> {
    fs::create_dir(root)?;
    unpack_tar(reader, root)?.finish(root)
}

pub(super) fn extract(
    source: &Path,
    layer: &Value,
    diff: &str,
    stage: &Path,
) -> Result<Directories> {
    let blob = hash(&layer["digest"])?;
    let file = File::open(source.join("blobs/sha256").join(blob))?;
    let mut compressed = Hashed::new(BufReader::with_capacity(256 * 1024, file));
    let media = layer["mediaType"]
        .as_str()
        .context("Missing layer media type")?;
    let root = stage.join("fs");
    fs::create_dir(&root)?;
    if media.ends_with("tar") {
        // An uncompressed blob and its DiffID cover exactly the same bytes.
        if diff != blob {
            return Err(Mismatch.into());
        }
        let dirs = unpack_tar(&mut compressed, &root)?;
        compressed.finish(blob)?;
        return Ok(dirs);
    }
    let stream: Box<dyn Read + '_> = if media.ends_with("gzip") {
        Box::new(flate2::read::MultiGzDecoder::new(&mut compressed))
    } else if media.ends_with("zstd") {
        Box::new(ruzstd::decoding::StreamingDecoder::new(&mut compressed)?)
    } else {
        anyhow::bail!("Unsupported layer format {media}")
    };
    let mut plain = Hashed::new(BufReader::with_capacity(128 * 1024, stream));
    let dirs = unpack_tar(&mut plain, &root)?;
    plain.finish(diff)?;
    compressed.finish(blob)?;
    Ok(dirs)
}

// Flattening is rare. The upper layer can add a child to a symlink from a
// lower layer. Resolve it with kernel-enforced image-root semantics, retaining
// a stable handle even if another entry replaces a directory in this layer.
fn rooted_dir(root: &File, rel: &Path) -> Result<File> {
    let name = cstring(if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    })?;
    // SAFETY: zero is a valid initial value for the open_how fields.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_RDONLY) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: all arguments remain live through the syscall. A successful
    // call returns a fresh, owned descriptor.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            name.as_ptr(),
            &how,
            size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn remove(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn merge(root: &File, rel: &Path, source: &Path, dirs: &Directories) -> Result<()> {
    let handle = rooted_dir(root, rel)?;
    let dest = PathBuf::from(format!("/proc/self/fd/{}/.", handle.as_raw_fd()));
    let mut entries = vec![];
    for entry in fs::read_dir(source)? {
        let item = entry?;
        let name = item.file_name();
        if let Some(target) = name.as_bytes().strip_prefix(b".wh.") {
            // Only remove lower files, regardless of the order in the archive.
            if target == b".wh..opq" {
                for old in fs::read_dir(&dest)? {
                    remove(&old?.path())?;
                }
            } else {
                ensure!(!matches!(target, b"" | b"." | b".."), "Invalid whiteout");
                remove(&dest.join(OsStr::from_bytes(target)))?;
            }
        } else {
            entries.push(item);
        }
    }
    for item in entries {
        let name = item.file_name();
        let path = dest.join(&name);
        if item.file_type()?.is_dir() {
            let child = rel.join(&name);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() || (m.is_symlink() && !dirs.contains(&child)) => (),
                Ok(_) => {
                    remove(&path)?;
                    fs::create_dir(&path)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(e) => return Err(e.into()),
            }
            merge(root, &child, &item.path(), dirs)?;
        } else {
            remove(&path)?;
            fs::rename(item.path(), path)?;
        }
    }
    if let Some(meta) = dirs.0.get(rel) {
        meta.set(&dest, false)?;
    }
    Ok(())
}

pub(crate) fn flatten(root: &Path, source: &Path, manifest: &Value, conf: &Value) -> Result<()> {
    let layers = manifest["layers"].as_array().context("Missing layers")?;
    let diffs = conf["rootfs"]["diff_ids"]
        .as_array()
        .context("Missing layer digests")?;
    ensure!(layers.len() == diffs.len(), "Inconsistent layer count");
    fs::create_dir(root)?;
    let handle = File::open(root)?;
    for (layer, diff) in layers.iter().zip(diffs) {
        let stage = Stage::new(ROOT)?;
        let dirs = extract(source, layer, hash(diff)?, &stage.0)?;
        merge(&handle, Path::new(""), &stage.0.join("fs"), &dirs)?;
    }
    overlay::fix_root(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn pax_timestamp_precision() -> Result<()> {
        assert_eq!(pax_time("1734894000.123456789")?, (1734894000, 123456789));
        assert_eq!(pax_time("-0.25")?, (-1, 750000000));
        assert_eq!(pax_time("123")?, (123, 0));
        assert!(pax_time("1.3x").is_err());
        assert!(pax_time("-9223372036854775808.1").is_err());
        Ok(())
    }
    fn tar(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, kind, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(0o755);
            header.set_mtime(978307200);
            header.set_uid(unsafe { libc::geteuid() }.into());
            header.set_gid(unsafe { libc::getegid() }.into());
            let data = if kind.is_file() {
                content.as_bytes()
            } else {
                if kind.is_symlink() || kind.is_hard_link() {
                    header.set_link_name(content).unwrap();
                }
                &[][..]
            };
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, name, data).unwrap();
        }
        tar.into_inner().unwrap()
    }
    use tar::EntryType::{Directory, Link, Regular, Symlink};

    #[test]
    fn rejects_escape_and_special_files() -> Result<()> {
        assert!(relative(Path::new("/root")).is_err());
        assert!(relative(Path::new("a/../b")).is_err());
        for (kind, target) in [(Regular, ""), (Link, "dir/missing")] {
            let stage = Stage::new("/tmp")?;
            let data = tar(&[
                ("dir", Symlink, "../"),
                (
                    if kind.is_file() { "dir/escape" } else { "file" },
                    kind,
                    target,
                ),
            ]);
            assert!(unpack_tar(data.as_slice(), &stage.0).is_err());
        }
        for name in [".wh..", ".wh...", ".wh."] {
            let stage = Stage::new("/tmp")?;
            let data = tar(&[(name, Regular, "")]);
            assert!(unpack_tar(data.as_slice(), &stage.0).is_err());
        }
        let stage = Stage::new("/tmp")?;
        assert!(
            unpack_tar(
                tar(&[("device", tar::EntryType::Char, "")]).as_slice(),
                &stage.0
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn compressed_and_plain_digests_are_checked() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let raw = tar(&[
            ("a\nb", Directory, ""),
            ("a\nb/file", Regular, "test"),
            ("hard", Link, "a\nb/file"),
        ]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw)?;
        let bytes = gz.finish()?;
        let blobs = stage.0.join("blobs/sha256");
        fs::create_dir_all(&blobs)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let diff = format!("{:x}", Sha256::digest(&raw));
        let wrong = "0".repeat(64);
        for (blob, plain, valid) in [
            (&digest, &diff, true),
            (&wrong, &diff, false),
            (&digest, &wrong, false),
        ] {
            fs::write(blobs.join(blob), &bytes)?;
            let dest = Stage::new("/tmp")?;
            let layer = json!({"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":format!("sha256:{blob}")});
            let result = extract(&stage.0, &layer, plain, &dest.0);
            if valid {
                let dirs = result?;
                let root = dest.0.join("fs");
                dirs.finish(&root)?;
                assert!(dirs.contains(Path::new("a\nb")));
                assert_eq!(
                    fs::metadata(root.join("hard"))?.ino(),
                    fs::metadata(root.join("a\nb/file"))?.ino()
                );
                assert_eq!(fs::metadata(root.join("a\nb"))?.mtime(), 978307200);
            } else {
                assert!(result.is_err_and(|e| e.is::<Mismatch>()));
            }
        }
        Ok(())
    }

    #[test]
    fn flattened_whiteouts_and_rooted_lower_symlink() -> Result<()> {
        let dest = Stage::new("/tmp")?;
        let handle = File::open(&dest.0)?;
        for data in [
            tar(&[
                ("app/old", Regular, "remove"),
                ("alias", Symlink, "/app"),
                ("nested/hidden", Regular, ""),
                ("replace", Regular, ""),
            ]),
            tar(&[
                ("app/.wh.old", Regular, ""),
                ("alias/new", Regular, "new"),
                ("nested/keep", Regular, ""),
                ("nested/.wh..wh..opq", Regular, ""),
                ("replace", Regular, "new"),
                (".wh.replace", Regular, ""),
            ]),
        ] {
            let stage = Stage::new("/tmp")?;
            let dirs = unpack_tar(data.as_slice(), &stage.0)?;
            merge(&handle, Path::new(""), &stage.0, &dirs)?;
        }
        assert!(!dest.0.join("app/old").exists());
        assert!(!dest.0.join("nested/hidden").exists());
        assert!(dest.0.join("nested/keep").exists());
        assert_eq!(fs::read(dest.0.join("app/new"))?, b"new");
        assert_eq!(fs::read(dest.0.join("replace"))?, b"new");
        Ok(())
    }
}

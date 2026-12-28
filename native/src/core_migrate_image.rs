//! Convert legacy Core images lazily. Image directory IDs and public metadata
//! stay stable. A new layer tree is published only after it is complete.
use super::*;
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};

/// Directory names are generated hex IDs below the fixed Core path, so their
/// mountinfo fields need no unescaping. Never retire a nested bind mount.
fn unmapped(dir: &Path) -> Result<()> {
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    ensure!(
        !mounts
            .lines()
            .filter_map(|line| line.split_ascii_whitespace().nth(4))
            .any(|mount| Path::new(mount).starts_with(dir)),
        "Image contains a mount"
    );
    Ok(())
}

fn check_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut extra = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let ty = entry.file_type()?;
        if name == "rootfs" {
            ensure!(ty.is_dir(), "Invalid legacy root");
        } else {
            ensure!(
                ty.is_file() && name != "layers" && name != "migrated-oci",
                "Unexpected legacy image entry"
            );
            if name != "image" && name != "spec" {
                extra.push(entry.path());
            }
        }
    }
    Ok(extra)
}

pub(super) fn exchange(old: &Path, new: &Path) -> Result<()> {
    let old = CString::new(old.as_os_str().as_bytes())?;
    let new = CString::new(new.as_os_str().as_bytes())?;
    // SAFETY: both paths are live NUL-terminated strings. There is no
    // non-atomic fallback on filesystems that cannot exchange directories.
    if unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// The caller may continue with the existing flat image if migration fails.
/// Core roots are immutable. Concurrent retag, deletion and container creation
/// are permitted during the expensive export. Revalidate before publication.
pub(super) fn automatic(reference: &str) -> Result<bool> {
    let guard = catalog_read()?;
    let dir = image::find(reference)?;
    if layers::of(&dir)?.is_some() {
        return Ok(false);
    }
    let id = dir
        .file_name()
        .and_then(|x| x.to_str())
        .context("Invalid image directory")?;
    let source = File::open(&dir)?;
    // Concurrent first builds share one conversion. Wait only on the
    // selected image and never hold the catalog while waiting.
    if source.try_lock().is_err() {
        drop(guard);
        source.lock_shared()?;
        return Ok(false);
    }
    if overlay::users(id)? {
        return Ok(false);
    }
    drop(guard);
    let original = source.metadata()?;
    check_files(&dir)?;
    unmapped(&dir)?;

    let _hold = layers::hold()?;
    let stage = Stage::new(IMAGES)?;
    image::convert_flat(&dir, &stage.0)?;
    ensure!(
        layers::of(&stage.0)?.is_some(),
        "Conversion produced no layers"
    );

    let _guard = catalog()?;
    let current = fs::symlink_metadata(&dir)?;
    if original.dev() != current.dev()
        || original.ino() != current.ino()
        || image::find(reference)? != dir
        || overlay::users(id)?
    {
        return Ok(false);
    }
    for name in ["image", "spec"] {
        ensure!(
            fs::read(dir.join(name))? == fs::read(stage.0.join(name))?,
            "Image metadata changed during conversion"
        );
    }
    // Include a native-build key written while conversion was in progress.
    // Linking retains ownership, mode, timestamps and any other metadata.
    for file in check_files(&dir)? {
        fs::hard_link(
            &file,
            stage
                .0
                .join(file.file_name().context("Invalid metadata path")?),
        )?;
    }
    unmapped(&dir)?;
    exchange(&dir, &stage.0)?;
    // _guard drops before stage removes the retired legacy filesystem.
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_exchange_keeps_source_and_success_retires_old_tree() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let src = tmp.0.join("old");
        fs::create_dir(&src)?;
        fs::create_dir(src.join("rootfs"))?;
        fs::write(src.join("native-build"), b"key")?;
        assert!(exchange(&src, &tmp.0.join("missing")).is_err());
        assert!(src.join("rootfs").is_dir());
        {
            let staged = Stage::new(tmp.0.to_str().unwrap())?;
            fs::write(staged.0.join("layers"), b"new")?;
            fs::hard_link(&check_files(&src)?[0], staged.0.join("native-build"))?;
            exchange(&src, &staged.0)?;
            assert!(staged.0.join("rootfs").is_dir());
        }
        assert_eq!(fs::read(src.join("layers"))?, b"new");
        assert_eq!(fs::read(src.join("native-build"))?, b"key");
        Ok(())
    }

    #[test]
    fn never_replace_unknown_data_or_follow_metadata_links() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        fs::create_dir(tmp.0.join("extra"))?;
        assert!(check_files(&tmp.0).is_err());
        fs::remove_dir(tmp.0.join("extra"))?;
        std::os::unix::fs::symlink("/tmp", tmp.0.join("spec"))?;
        assert!(check_files(&tmp.0).is_err());
        Ok(())
    }
}

//! Offline compatibility with the old on-disk layout. No daemon or CLI calls.
use super::*;

const OLD: &str = "/var/lib/hatch/nerdctl/1935db59";

fn local(base: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        name.len() <= 255
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "Invalid source volume"
    );
    let data = base.join(name).join("_data");
    ensure!(
        data.is_dir() && data.canonicalize()? == data,
        "Expected local volume data without symlinks"
    );
    Ok(data)
}

fn copy(source: &Path, base: &Path, name: &str) -> Result<()> {
    ensure!(identity::routable_name(name), "Invalid target name");
    let target = base.join(name);
    ensure!(!target.try_exists()?, "Target already exists");
    let stage = Stage::new(base.to_str().context("Invalid target directory")?)?;
    check(
        Command::new("/usr/bin/cp")
            .args(["-a", "--one-file-system", "--reflink=auto", "--"])
            .arg(source)
            .arg(stage.0.join("data")),
    )?;
    // Do not replace even an empty directory created concurrently by a non-Hatch tool.
    check(
        Command::new("/usr/bin/mv")
            .args(["-T", "--no-clobber", "--"])
            .arg(&stage.0)
            .arg(&target),
    )?;
    ensure!(!stage.0.try_exists()?, "Volume appeared during copy");
    Ok(())
}

pub(super) fn run(args: &[String]) -> Result<()> {
    let src = Path::new(OLD).join("volumes/hatch");
    let dest = Path::new(ROOT).join("volumes");
    match args {
        [op] if op == "plan" => {
            let mut volumes = vec![];
            if src.try_exists()? {
                for ent in fs::read_dir(&src)? {
                    let ent = ent?;
                    if !ent.file_type()?.is_dir() {
                        continue;
                    }
                    let n = ent
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("Invalid name"))?;
                    volumes.push(json!({"Name":n,"Local":local(&src,&n).is_ok(),"NameInUse":dest.join(&n).try_exists()?}));
                }
            }
            let count = dirs(&format!("{OLD}/containers/hatch"))?.len();
            println!(
                "{}",
                json!({"ContainersToRecreate":count,"Volumes":volumes})
            );
        }
        [op, old, name, confirm] if op == "volume" && confirm == "--offline" => {
            let data = local(&src, old)?;
            let _lock = catalog()?;
            mkdir(&dest)?;
            copy(&data, &dest, name)?;
            println!("{name}");
        }
        _ => anyhow::bail!(
            "Use migrate plan or migrate volume OLD NEW --offline after stopping all writers"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_copy_without_overwrite() -> Result<()> {
        let t = Stage::new("/tmp")?;
        let src = t.0.join("original/_data");
        fs::create_dir_all(&src)?;
        fs::write(src.join("value"), b"first")?;
        std::os::unix::fs::symlink(t.0.join("original"), t.0.join("alias"))?;
        assert!(local(&t.0, "alias").is_err());
        assert!(local(&t.0, "../original").is_err());
        copy(&local(&t.0, "original")?, &t.0, "fresh")?;
        fs::write(src.join("value"), b"second")?;
        assert!(copy(&src, &t.0, "fresh").is_err());
        assert_eq!(fs::read(t.0.join("fresh/data/value"))?, b"first");
        Ok(())
    }
}

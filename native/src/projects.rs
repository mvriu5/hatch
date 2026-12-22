use super::*;
use std::fs;
const STORE: &str = "/var/lib/hatch/backups";
fn valid(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.len() < 128
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "Invalid resource name"
    );
    Ok(s)
}
fn save(mount: &str, snap: &str) -> Result<()> {
    let path = format!("{STORE}/{}.tar", valid(snap)?);
    let temp = format!("{path}.partial");
    let file = fs::File::create_new(&temp)?;
    let result = check(
        Command::new("/usr/bin/tar")
            .args(["-C", mount, "-cf", "-", "."])
            .stdout(file),
    );
    let complete = result.and_then(|_| Ok(fs::hard_link(&temp, &path)?));
    let _ = fs::remove_file(temp);
    complete
}
pub fn core_run(a: &[String]) -> Result<()> {
    let args = a.iter().map(String::as_str).collect::<Vec<_>>();
    if args.as_slice() == ["snapshots"] {
        return run(a);
    }
    let source = |n: &str| -> Result<String> {
        valid(n)?;
        let path = Path::new("/var/lib/hatch/core/volumes")
            .join(n)
            .join("data");
        ensure!(
            path.is_dir() && path.canonicalize()? == path,
            "Invalid Core volume"
        );
        Ok(path.to_str().unwrap().to_string())
    };
    let load = |snap: &str, new: &str| -> Result<()> {
        let path = format!("{STORE}/{}.tar", valid(snap)?);
        ensure!(Path::new(&path).is_file(), "Snapshot missing");
        core::restore_volume(new, Path::new(&path))
    };
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(STORE)?;
    match args.as_slice() {
        ["backup", n, snap] => save(&source(n)?, snap),
        ["restore", snap, n] => load(snap, n),
        ["clone", n, new] => {
            let snap = format!("core-clone-{}", std::process::id());
            save(&source(n)?, &snap)?;
            let result = load(&snap, new);
            fs::remove_file(format!("{STORE}/{snap}.tar"))?;
            result
        }
        _ => anyhow::bail!(
            "Expected backup VOLUME SNAPSHOT | restore SNAPSHOT NEW_VOLUME | clone VOLUME NEW_VOLUME | snapshots"
        ),
    }
}
pub fn run(a: &[String]) -> Result<()> {
    let args = a.iter().map(String::as_str).collect::<Vec<_>>();
    if matches!(args[0], "backup" | "restore" | "snapshots" | "clone") {
        fs::create_dir_all(STORE)?;
        let mut perms = fs::metadata(STORE)?.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        fs::set_permissions(STORE, perms)?;
    }
    if let [verb @ ("fork" | "sleep" | "wake"), project] = args.as_slice() {
        let mut a: Vec<String> = vec!["-p".into(), valid(project)?.into()];
        match *verb {
            "fork" => a.extend(["up".into(), "-d".into()]),
            "sleep" => a.push("stop".into()),
            _ => a.push("start".into()),
        }
        return check(Command::new("/proc/self/exe").arg("compose").args(a));
    }
    match args.as_slice() {
        ["builder", "start"] => check(
            Command::new("/usr/bin/systemd-run")
                .env("PATH", BINPATH)
                .args([
                    "--unit=hatch-buildkit",
                    "--collect",
                    "--property=RuntimeDirectory=hatch-buildkit",
                    "--property=RuntimeDirectoryMode=0700",
                    &format!("--setenv=PATH={BINPATH}"),
                    core::builder::tool("buildkitd")?
                        .get_program()
                        .to_str()
                        .context("Invalid tool path")?,
                    "--root=/var/lib/hatch/buildkit-oci",
                    &format!("--addr={BUILDKIT}"),
                    "--containerd-worker=false",
                    "--oci-worker=true",
                    "--oci-worker-binary",
                    isolated::CRUN,
                    "--oci-worker-snapshotter=native",
                ]),
        ),
        ["builder", action @ ("status" | "stop")] => {
            check(Command::new("/usr/bin/systemctl").args([
                *action,
                "hatch-buildkit.service",
                "--no-pager",
            ]))
        }
        ["snapshots"] => {
            for entry in fs::read_dir(STORE)? {
                let e = entry?;
                println!(
                    "{} {}",
                    e.metadata()?.len(),
                    e.file_name().to_string_lossy()
                );
            }
            Ok(())
        }
        ["rebuild", service] => core::compose::rebuild(valid(service)?),
        _ => anyhow::bail!("Check hatch native help"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        for s in ["", "../etc", "/tmp", "..", "--all", "a b"] {
            assert!(valid(s).is_err());
        }
        assert!(valid("data-v1").is_ok());
    }
}

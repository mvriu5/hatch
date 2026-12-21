use super::*;
use std::{fs, process::Stdio};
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
fn volume(name: &str) -> Result<String> {
    let output = nerd().args(["volume", "inspect", valid(name)?]).output()?;
    ensure!(output.status.success(), "Volume not found");
    let data: Value = serde_json::from_slice(&output.stdout)?;
    let path = data[0]["Mountpoint"]
        .as_str()
        .context("Volume path missing")?;
    let dir = fs::canonicalize(path)?;
    ensure!(
        dir.starts_with("/var/lib/hatch/nerdctl") && dir.ends_with("_data"),
        "Only local Hatch volumes supported"
    );
    Ok(dir.to_str().context("Invalid volume path")?.into())
}
fn backup(name: &str, snap: &str) -> Result<()> {
    let mount = volume(name)?;
    let path = format!("{STORE}/{}.tar", valid(snap)?);
    let temp = format!("{path}.partial");
    let file = fs::File::create_new(&temp)?;
    let result = check(
        Command::new("/usr/bin/tar")
            .args(["-C", &mount, "-cf", "-", "."])
            .stdout(file),
    );
    let complete = result.and_then(|_| Ok(fs::hard_link(&temp, &path)?));
    let _ = fs::remove_file(temp);
    complete
}
fn restore(snap: &str, new: &str) -> Result<()> {
    let path = format!("{STORE}/{}.tar", valid(snap)?);
    ensure!(Path::new(&path).is_file(), "Snapshot missing");
    let new = valid(new)?;
    let list = nerd().args(["volume", "ls", "-q"]).output()?;
    ensure!(
        list.status.success()
            && !String::from_utf8_lossy(&list.stdout)
                .lines()
                .any(|line| line == new),
        "Destination already exists or listing failed"
    );
    check(nerd().args(["volume", "create", new]))?;
    let dest = volume(new)?;
    ensure!(
        fs::read_dir(&dest)?.next().is_none(),
        "Destination must be empty"
    );
    check(Command::new("/usr/bin/tar").args(["--keep-old-files", "-C", &dest, "-xf", &path]))
}
pub fn run(a: &[String]) -> Result<()> {
    let args = a.iter().map(String::as_str).collect::<Vec<_>>();
    if matches!(args[0], "backup" | "restore" | "snapshots" | "clone") {
        fs::create_dir_all(STORE)?;
        let mut perms = fs::metadata(STORE)?.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        fs::set_permissions(STORE, perms)?;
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
                    &format!("{TOOLS}/bin/buildkitd"),
                    "--root=/var/lib/hatch/buildkit",
                    &format!("--addr={BUILDKIT}"),
                    "--oci-worker=false",
                    "--containerd-worker=true",
                    "--containerd-worker-addr=/run/containerd/containerd.sock",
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
        ["backup", vol, snap] => backup(vol, snap),
        ["restore", snap, vol] => restore(snap, vol),
        ["clone", src, dst] => {
            let snap = format!("clone-{}", std::process::id());
            backup(src, &snap)?;
            let result = restore(&snap, dst);
            fs::remove_file(format!("{STORE}/{snap}.tar"))?;
            result
        }
        ["fork", project] => check(nerd().args(["compose", "-p", valid(project)?, "up", "-d"])),
        ["sleep", project] => check(nerd().args(["compose", "-p", valid(project)?, "stop"])),
        ["wake", project] => check(nerd().args(["compose", "-p", valid(project)?, "start"])),
        ["rebuild", service] => {
            check(nerd().args(["compose", "up", "-d", "--build", valid(service)?]))
        }
        ["import-docker", image] => {
            ensure!(
                !image.starts_with('-') && image.contains('/'),
                "Use a fully qualified image reference"
            );
            let mut export = Command::new("/usr/bin/ctr")
                .args([
                    "-n",
                    "moby",
                    "images",
                    "export",
                    "--platform",
                    "linux/amd64",
                    "-",
                    image,
                ])
                .stdout(Stdio::piped())
                .spawn()?;
            let load = check(nerd().arg("load").stdin(export.stdout.take().unwrap()));
            ensure!(export.wait()?.success(), "Image export failed");
            load
        }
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

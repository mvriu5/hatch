//! Synchronous, disposable, network-disabled jobs (including Diffy volume tools).
//! Only stage a single archive file. Never bind the Windows source into the guest.
use super::*;
struct Archive {
    file: File,
    input: bool,
}
fn archive(value: &str) -> Result<Archive> {
    let (path, mode) = value
        .strip_prefix("type=bind,source=")
        .and_then(|s| s.split_once(",target=/archive.tar"))
        .context("Only a single archive transfer is supported")?;
    ensure!(matches!(mode, "" | ",readonly"), "Unsupported file mount");
    let input = !mode.is_empty();
    let path = Path::new(path);
    ensure!(
        path.starts_with("/mnt") && path.canonicalize()? == path && path.is_file(),
        "Expected a regular Windows archive file"
    );
    let file = OpenOptions::new()
        .read(input)
        .write(!input)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file() && (input || file.metadata()?.len() == 0),
        "Export requires an empty file"
    );
    Ok(Archive { file, input })
}
pub fn run(args: &[String]) -> Result<()> {
    let mut it = args.iter().peekable();
    let mut create = vec![];
    let mut transfer = None;
    let mut entry = None;
    let mut pids = None;
    let mut pull = false;
    while it.peek().is_some_and(|s| s.starts_with('-')) {
        let flag = it.next().unwrap().as_str();
        match flag {
            "--pull=missing" => pull = true,
            "--pull=never"
            | "--network=none"
            | "--read-only"
            | "--cap-drop=ALL"
            | "--security-opt=no-new-privileges" => {}
            "-v" | "--volume" | "-e" | "--env" | "--memory" => create.extend([
                flag.to_owned(),
                it.next().context("Missing argument")?.clone(),
            ]),
            "--mount" => {
                let m = it.next().context("Expected a mount")?;
                if let Some(v) = m.strip_prefix("type=volume,source=") {
                    let (name, opts) = v
                        .split_once(",target=/data,")
                        .context("Expected /data mount")?;
                    let ro = match opts {
                        "volume-nocopy" => "rw",
                        "volume-nocopy,readonly" | "readonly,volume-nocopy" => "ro",
                        _ => anyhow::bail!("Unsupported mount options"),
                    };
                    ensure!(identity::routable_name(name), "Invalid volume");
                    create.extend(["-v".into(), format!("{name}:/data:{ro}")]);
                } else {
                    ensure!(transfer.is_none(), "Only one archive");
                    transfer = Some(archive(m)?);
                }
            }
            f if f.starts_with("--memory=") => {
                create.extend(["--memory".into(), f[9..].to_string()])
            }
            f if f.starts_with("--entrypoint=") => entry = Some(f[13..].to_owned()),
            f if f.starts_with("--pids-limit=") => {
                let limit = f[13..].parse::<u32>()?;
                ensure!(limit > 0, "Invalid PID limit");
                pids = Some(limit)
            }
            _ => anyhow::bail!("Unsupported job option {flag}"),
        }
    }
    let img = it.next().context("Expected image")?;
    if pull && image::find(img).is_err() {
        image::pull(img)?
    }
    create.push(img.clone());
    let command = it.cloned().collect::<Vec<_>>();
    create.extend(command.clone());
    let id = image::create_for(&create, None)?;
    let dir = Path::new(BASE).join(&id);
    let outcome = (|| -> Result<()> {
        let _guard = lock(&dir)?;
        let config = dir.join("config.json");
        let mut spec = read(&config)?;
        if let Some(e) = entry {
            ensure!(e.starts_with('/'), "Use an absolute entrypoint");
            spec["process"]["args"] = json!(std::iter::once(e).chain(command).collect::<Vec<_>>());
        }
        if let Some(n) = pids {
            spec["linux"]["resources"]["pids"]["limit"] = json!(n)
        }
        let tmp = dir.join("archive.tar");
        if let Some(a) = &mut transfer {
            overlay::with(&dir, || {
                Ok(File::create_new(dir.join("rootfs/archive.tar"))?)
            })?;
            let mut stage = File::create_new(&tmp)?;
            if a.input {
                std::io::copy(&mut a.file, &mut stage)?;
            }
            let mode = if a.input { "ro" } else { "rw" };
            spec["mounts"].as_array_mut().context("Missing mounts")?.push(json!({"source":tmp,"type":"bind","destination":"/archive.tar","options":["bind","noexec","nodev","nosuid",mode]}));
        }
        write(&config, &spec)?;
        mkdir(Path::new(LIVE))?;
        let mut run = crun();
        run.current_dir(&dir).args(["run", &id]);
        overlay::attach(&mut run, &dir)?;
        check(&mut run)?;
        if let Some(a) = &mut transfer
            && !a.input
        {
            std::io::copy(&mut File::open(tmp)?, &mut a.file)?;
        }
        Ok(())
    })();
    let cleanup = mutate("rm", &id);
    outcome.and(cleanup)
}

//! Named resources for trusted Core workloads. Changes are serialized by catalog().
use super::*;
#[path = "core_bridge.rs"]
pub mod bridge;

const VOLUME: &str = "volume";
const NETWORK: &str = "network";

fn base(kind: &str) -> PathBuf {
    Path::new(ROOT).join(format!("{kind}s"))
}
fn valid(name: &str) -> bool {
    identity::routable_name(name)
}
fn resource(kind: &str, name: &str) -> Result<PathBuf> {
    ensure!(valid(name), "Use a resource name starting with core-");
    Ok(base(kind).join(name))
}
fn ip(args: &[&str]) -> Result<()> {
    check(Command::new("/usr/sbin/ip").args(args))
}
fn net_id(dir: &Path) -> Result<String> {
    let id = fs::read_to_string(dir.join("id"))?;
    ensure!(identity::full_id(&id), "Invalid network identity");
    Ok(format!("hatch-{id}"))
}
fn net_path(id: &str) -> PathBuf {
    Path::new("/run/netns").join(id)
}
fn ensure_network(dir: &Path) -> Result<PathBuf> {
    let id = net_id(dir)?;
    let path = net_path(&id);
    if !path.try_exists()? {
        ip(&["netns", "add", &id])?;
        if let Err(e) = ip(&["-n", &id, "link", "set", "lo", "up"]) {
            let _ = ip(&["netns", "delete", &id]);
            return Err(e);
        }
    }
    Ok(path)
}
pub fn prepare(dir: &Path) -> Result<()> {
    // Named namespaces disappear at WSL shutdown.
    if dir.join("network").try_exists()? {
        let name = fs::read_to_string(dir.join("network"))?;
        let network = resource(NETWORK, &name)?;
        if dir.join("bridge").try_exists()? {
            bridge::prepare(dir, &network)?;
        } else {
            let _lock = catalog()?;
            ensure_network(&network)?;
        }
    }
    Ok(())
}
pub fn mounts(meta: &Value) -> &[Value] {
    meta["Mounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}
/// Whether a container belongs to a network.
pub fn uses(meta: &Value, net: &str) -> bool {
    meta["NetworkMode"] == net
        || meta["SecondaryNetwork"] == net
        || meta["Networks"]
            .as_array()
            .is_some_and(|l| l.iter().any(|n| n["Name"] == net))
}
fn references(kind: &str, name: &str) -> Result<Vec<String>> {
    let mut refs = vec![];
    for (_, m) in entries(BASE, "meta")? {
        if (kind == NETWORK && uses(&m, name))
            || (kind == VOLUME && mounts(&m).iter().any(|v| v["Name"] == name))
        {
            refs.push(m["id"].as_str().context("Invalid container")?.to_string());
        }
    }
    Ok(refs)
}
pub(super) fn names(kind: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    if base(kind).try_exists()? {
        for entry in fs::read_dir(base(kind))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid(&name) && entry.file_type()?.is_dir() {
                out.push(name)
            }
        }
    }
    out.sort();
    Ok(out)
}
pub(super) fn info(kind: &str, name: &str) -> Result<Value> {
    let dir = resource(kind, name)?;
    ensure!(dir.is_dir(), "Unknown Core {kind} {name}");
    let refs = references(kind, name)?;
    Ok(if kind == NETWORK {
        let mut pools = vec![];
        if dir.join("bridge").exists() {
            let subnet = bridge::subnet(&dir)?;
            pools.push(json!({"Subnet":format!("10.89.{subnet}.0/24")}));
            if dir.join("ipv6").exists() {
                pools.push(json!({"Subnet":format!("{}/64",bridge::ula(subnet,0))}));
            }
        }
        json!({"Name":name,"EnableIPv6":dir.join("ipv6").exists(),"OutboundUDP":dir.join("udp").exists(),"IPAM":{"Config":pools},"Id":net_id(&dir)?,"Driver":if dir.join("bridge").exists(){"bridge"}else{"hatch-loopback"},"Internal":!dir.join("egress").exists(),"Containers":refs})
    } else {
        let usage = Command::new("/usr/bin/du")
            .args(["--summarize", "--one-file-system", "--block-size=1", "--"])
            .arg(dir.join("data"))
            .output()?;
        let size = if usage.status.success() {
            let count = std::str::from_utf8(&usage.stdout)?
                .split_whitespace()
                .next()
                .context("Missing volume usage")?
                .parse::<u64>()?;
            format!("{count}B")
        } else {
            "N/A".to_owned()
        };
        json!({"Name":name,"Size":size,"Driver":"hatch-core","Mountpoint":dir.join("data"),"Scope":"local","Links":refs.len().to_string(),"Containers":refs})
    })
}
pub fn run(kind: &str, args: &[String]) -> Result<()> {
    let _lock = catalog()?;
    mkdir(&base(kind))?;
    match args {
        [op, options @ .., name] if kind == NETWORK && op == "create" && !options.is_empty() => {
            let mut driver = None;
            let mut subnet = None;
            let mut ipv6 = false;
            let mut udp = false;
            let mut it = options.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "-d" | "--driver" if driver.is_none() => {
                        driver = Some(it.next().context("Missing driver")?.as_str())
                    }
                    "--subnet" if subnet.is_none() => {
                        subnet = Some(it.next().context("Missing subnet")?.as_str())
                    }
                    "--ipv6" if !ipv6 => ipv6 = true,
                    "--udp" if !udp => udp = true,
                    _ => anyhow::bail!("Unsupported or duplicate network option {flag}"),
                }
            }
            let driver = driver.unwrap_or("bridge");
            ensure!(
                matches!(driver, "bridge" | "outbound"),
                "Expected bridge or outbound"
            );
            ensure!(
                !udp || driver == "outbound",
                "Use --driver outbound for UDP egress"
            );
            let dest = resource(kind, name)?;
            ensure!(!dest.try_exists()?, "Resource already exists");
            let stage = Stage::new(base(kind).to_str().unwrap())?;
            fs::write(stage.0.join("id"), random_id()?)?;
            fs::write(stage.0.join("bridge"), "1")?;
            for (enabled, key) in [
                (driver == "outbound", "egress"),
                (ipv6, "ipv6"),
                (udp, "udp"),
            ] {
                if enabled {
                    fs::write(stage.0.join(key), "1")?;
                }
            }
            if let Some(subnet) = subnet {
                let n = subnet
                    .strip_prefix("10.89.")
                    .and_then(|s| s.strip_suffix(".0/24"))
                    .and_then(|s| s.parse::<u8>().ok())
                    .context("Use a subnet such as 10.89.1.0/24")?;
                fs::write(stage.0.join("subnet"), n.to_string())?;
            }
            fs::rename(&stage.0, dest)?;
            println!("{name}");
        }
        [op] | [op, _] if op == "ls" && (args.len() == 1 || args[1] == "-q") => {
            for name in names(kind)? {
                println!("{name}")
            }
        }
        [op, flag, fmt, name] if op == "inspect" && flag == "--format" && kind == VOLUME => {
            let data = info(kind, name)?;
            println!(
                "{}",
                fmt.replace("{{.Name}}", name).replace(
                    "{{.Mountpoint}}",
                    data["Mountpoint"].as_str().unwrap_or_default()
                )
            );
        }
        [op, name] if op == "inspect" => println!("{}", json!([info(kind, name)?])),
        [op, name] if op == "create" => {
            let dest = resource(kind, name)?;
            ensure!(!dest.try_exists()?, "Resource already exists");
            let stage = Stage::new(base(kind).to_str().unwrap())?;
            if kind == NETWORK {
                fs::write(stage.0.join("id"), random_id()?)?;
            } else {
                fs::create_dir(stage.0.join("data"))?;
            }
            fs::rename(&stage.0, &dest)?;
            println!("{name}");
        }
        [op, name] if op == "rm" => {
            let dir = resource(kind, name)?;
            ensure!(references(kind, name)?.is_empty(), "Resource in use");
            if kind == NETWORK {
                let id = net_id(&dir)?;
                if net_path(&id).try_exists()? {
                    ip(&["netns", "delete", &id])?
                }
            }
            let trash = Stage(base(kind).join(format!(".removed-{}", random_id()?)));
            fs::rename(dir, &trash.0)?;
            fs::remove_dir_all(&trash.0)?;
            println!("{name}");
        }
        _ => anyhow::bail!("Expected create NAME | inspect NAME | ls | rm NAME"),
    }
    Ok(())
}
/// Split NAME:/dest[:mode] or /source:/dest[:mode], including C:\source:/dest.
pub fn split(raw: &str) -> Result<(&str, &str, bool)> {
    let drive =
        raw.as_bytes().get(1) == Some(&b':') && matches!(raw.as_bytes().get(2), Some(b'/' | b'\\'));
    let skip = if drive { 2 } else { 0 };
    let at = raw[skip..]
        .find(':')
        .context("Use NAME:/destination[:ro]")?
        + skip;
    let (dest, mode) = raw[at + 1..]
        .split_once(':')
        .unwrap_or((&raw[at + 1..], "rw"));
    let mut writable = true;
    for option in mode.split(',') {
        match option {
            "ro" => writable = false,
            // Consistency hints of Docker Desktop have no effect on Linux.
            "rw" | "z" | "cached" | "delegated" | "consistent" => {}
            _ => anyhow::bail!("Expected ro or rw"),
        }
    }
    Ok((&raw[..at], dest, writable))
}
/// Host directories that would expose the runtime or the whole system.
fn host_source(raw: &str) -> Result<PathBuf> {
    let path = compose::path_arg(raw)?
        .canonicalize()
        .with_context(|| format!("Bind source {raw} missing"))?;
    ensure!(
        path != Path::new("/")
            && ![
                "/proc",
                "/sys",
                "/dev",
                "/run",
                "/boot",
                "/etc",
                "/var/lib/hatch"
            ]
            .iter()
            .any(|p| path.starts_with(p) || Path::new(p).starts_with(&path)),
        "Protected bind source {raw}"
    );
    Ok(path)
}
fn target(root: &Path, dest: &str, bind: bool, file: bool) -> Result<()> {
    let mut path = root.to_path_buf();
    let tail = dest
        .strip_prefix('/')
        .context("Absolute volume destination required")?;
    // Projects often mount single configuration files below /etc or /usr.
    let protected = match tail.split('/').next() {
        Some("proc" | "sys" | "dev") => true,
        Some("run" | "etc" | "bin" | "sbin" | "lib" | "lib64" | "usr") => {
            !bind || !tail.contains('/')
        }
        _ => false,
    };
    ensure!(!protected, "Protected destination");
    let count = tail.split('/').count();
    for (i, part) in tail.split('/').enumerate() {
        let leaf = file && i + 1 == count;
        ensure!(
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "Invalid volume destination"
        );
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if leaf => ensure!(meta.is_file(), "Destination must be a regular file"),
            Ok(meta) => ensure!(meta.is_dir(), "Destination must be a real directory"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && leaf => {
                File::create_new(&path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&path)?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
pub fn attach(
    id: &str,
    stage: &Path,
    spec: &mut Value,
    nets: &[&str],
    vols: &[&str],
    tmpfs: &[&str],
) -> Result<Vec<Value>> {
    let root = stage.join("rootfs");
    let mut result: Vec<Value> = vec![];
    let mut mounts = vec![];
    for t in tmpfs {
        let (dest, options) = t.split_once(':').unwrap_or((t, ""));
        let mut list = vec!["nosuid".to_owned(), "nodev".into()];
        for o in options.split(',').filter(|o| !o.is_empty()) {
            ensure!(
                matches!(o, "rw" | "ro" | "noexec" | "exec")
                    || o.split_once('=').is_some_and(|(k, v)| matches!(
                        k,
                        "size" | "mode" | "uid" | "gid"
                    ) && v
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric())),
                "Unsupported tmpfs option {o}"
            );
            list.push(o.into());
        }
        mounts.push((
            dest.to_owned(),
            true,
            false,
            json!({"destination":dest,"type":"tmpfs","source":"tmpfs","options":list}),
        ));
    }
    for v in vols {
        let (source, dest, writable) = split(v)?;
        let mode = if writable { "rw" } else { "ro" };
        let bind = !valid(source);
        let (src, options) = if bind {
            let src = host_source(source)?;
            (src, json!(["bind", "nosuid", "nodev", mode]))
        } else {
            let src = resource(VOLUME, source)?.join("data");
            ensure!(src.is_dir(), "Create the named volume first");
            // Let a service user write to a new volume like in the image itself.
            if fs::read_dir(&src)?.next().is_none()
                && let Some(tail) = dest.strip_prefix('/')
                && let Ok(meta) =
                    overlay::with(stage, || Ok(fs::symlink_metadata(root.join(tail))?))
                && meta.is_dir()
            {
                use std::os::unix::fs::MetadataExt;
                std::os::unix::fs::chown(&src, Some(meta.uid()), Some(meta.gid()))?;
                fs::set_permissions(&src, meta.permissions())?;
            }
            (src, json!(["bind", "nosuid", "nodev", "noexec", mode]))
        };
        let file = src.is_file();
        result.push(json!({"Type":if bind{"bind"}else{"volume"},"Name":if bind{Value::Null}else{json!(source)},"Source":src,"Destination":dest,"Driver":if bind{""}else{"hatch-core"},"Mode":mode,"RW":writable}));
        mounts.push((
            dest.to_owned(),
            bind,
            file,
            json!({"destination":dest,"type":"bind","source":src,"options":options}),
        ));
    }
    // A parent has to be mounted before anything nested below it.
    mounts.sort_by_key(|m| m.0.matches('/').count());
    for (i, m) in mounts.iter().enumerate() {
        ensure!(
            !mounts[..i].iter().any(|o| o.0 == m.0),
            "Duplicate mount destination {}",
            m.0
        );
    }
    if !mounts.is_empty() {
        overlay::with(stage, || {
            for (dest, bind, file, _) in &mounts {
                target(&root, dest, *bind, *file)?;
            }
            Ok(())
        })?;
    }
    spec["mounts"]
        .as_array_mut()
        .context("Missing mounts")?
        .extend(mounts.into_iter().map(|m| m.3));
    if let Some(net) = nets.first() {
        let network = resource(NETWORK, net)?;
        let path = if network.join("bridge").try_exists()? {
            let list = nets
                .iter()
                .map(|n| {
                    let dir = resource(NETWORK, n)?;
                    ensure!(dir.join("bridge").try_exists()?, "Network {n} is no bridge");
                    Ok((*n, dir))
                })
                .collect::<Result<Vec<_>>>()?;
            bridge::allocate(stage, &list, id)?
        } else {
            ensure!(nets.len() == 1, "Only bridge networks can be combined");
            ensure_network(&network)?
        };
        let ns = spec["linux"]["namespaces"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|v| v["type"] == "network")
            .context("Missing network namespace")?;
        ns["path"] = json!(path);
        fs::write(stage.join("network"), net)?;
    }
    if stage.join("egress").try_exists()? {
        spec["mounts"].as_array_mut().unwrap().push(json!({"source":Path::new(BASE).join(id).join("egress"),"destination":"/etc/resolv.conf","type":"bind","options":["bind","ro","nosuid","nodev","noexec"]}));
    }
    Ok(result)
}
pub fn inventory(args: &[String]) -> Result<bool> {
    if args == ["network", "ls", "--format", "{{json .}}"] {
        for n in names(NETWORK)? {
            let mut item = info(NETWORK, &n)?;
            item["ID"] = item["Id"].clone();
            println!("{item}");
        }
        return Ok(true);
    }
    if args == ["system", "df", "-v", "--format", "{{json .}}"] {
        let mut df = json!({"Volumes":[]});
        if df["Volumes"].is_null() {
            df["Volumes"] = json!([])
        }
        let list = df["Volumes"]
            .as_array_mut()
            .context("Invalid volume list")?;
        for n in names(VOLUME)? {
            if !list.iter().any(|v| v["Name"] == n) {
                list.push(info(VOLUME, &n)?);
            }
        }
        println!("{df}");
        return Ok(true);
    }
    if let [kind, op, n] = args
        && matches!(kind.as_str(), NETWORK | VOLUME)
        && op == "inspect"
        && valid(n)
        && resource(kind, n)?.is_dir()
    {
        run(kind, &args[1..])?;
        return Ok(true);
    }
    Ok(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_paths() {
        for v in ["../x", "core-../x", "/tmp", "core-a:b"] {
            assert!(!valid(v))
        }
        for d in [
            "/proc",
            "/sys/fs",
            "/dev/null",
            "/../x",
            "/",
            "relative",
            "/etc/passwd",
        ] {
            assert!(target(Path::new("/"), d, false, false).is_err())
        }
        for d in ["/proc/x", "/dev/null", "/etc", "/usr", "/../x"] {
            assert!(target(Path::new("/"), d, true, true).is_err())
        }
        for s in ["/", "/etc/passwd", "/run", "/var/lib", "/proc/self"] {
            assert!(host_source(s).is_err())
        }
    }
    #[test]
    fn mount_syntax() {
        assert_eq!(split("data:/x").unwrap(), ("data", "/x", true));
        assert_eq!(split("/a:/x:ro").unwrap(), ("/a", "/x", false));
        assert_eq!(
            split("C:\\src:/x:ro,cached").unwrap(),
            ("C:\\src", "/x", false)
        );
        assert!(split("data").is_err());
        assert!(split("data:/x:exec").is_err());
    }
}

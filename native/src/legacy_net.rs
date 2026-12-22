//! Execute the CNI conflist already assigned to a stored Hatch container.
//! Keep a journal of successful ADDs for reverse-order cleanup on failure.
use super::*;
use std::{fs, io::Write, os::unix::fs::DirBuilderExt, process::Stdio};
const LIVE: &str = "/run/hatch-cni";
const HOSTS: &str = "/var/lib/hatch/nerdctl/1935db59/etchosts/hatch";
pub fn networks() -> Result<Vec<Value>> {
    let mut out = vec![];
    for dir in ["/var/lib/hatch/cni/hatch", "/var/lib/hatch/cni"] {
        if !Path::new(dir).exists() {
            continue;
        }
        for e in fs::read_dir(dir)? {
            let e = e?;
            if e.file_type()?.is_file() && e.path().extension().is_some_and(|s| s == "conflist") {
                out.push(serde_json::from_slice(&fs::read(e.path())?)?);
            }
        }
    }
    Ok(out)
}
fn invoke(id: &str, ns: &str, iface: &str, cfg: &Value, op: &str) -> Result<Value> {
    let kind = cfg["type"].as_str().context("Missing plugin type")?;
    ensure!(
        matches!(
            kind,
            "loopback" | "bridge" | "portmap" | "firewall" | "tuning" | "bandwidth"
        ),
        "Unsupported CNI plugin {kind}"
    );
    let path = format!("{TOOLS}/libexec/cni");
    let mut child = Command::new(format!("{path}/{kind}"))
        .env("CNI_COMMAND", op)
        .env("CNI_CONTAINERID", id)
        .env("CNI_NETNS", ns)
        .env("CNI_IFNAME", iface)
        .env("CNI_PATH", path)
        .env("CNI_ARGS", "IgnoreUnknown=1")
        .env("PATH", BINPATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let sent = child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(cfg)?);
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "CNI {op} {kind}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    sent?;
    if op == "DEL" {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}
fn cleanup(id: &str, steps: &[Value]) -> Result<()> {
    let mut error = None;
    for step in steps.iter().rev() {
        if let Err(e) = invoke(
            id,
            "",
            step["iface"].as_str().context("Bad CNI journal")?,
            &step["config"],
            "DEL",
        ) {
            error = Some(e);
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    Ok(())
}
fn journal(id: &str, steps: &[Value], ips: &Value, names: &[&str]) -> Result<()> {
    let dir = Path::new(LIVE);
    let tmp = dir.join(format!(".{id}"));
    fs::write(
        &tmp,
        serde_json::to_vec(&json!({"steps":steps,"ips":ips,"names":names}))?,
    )?;
    fs::rename(tmp, dir.join(id))?;
    Ok(())
}
fn hosts() -> Result<()> {
    let mut peers = vec![];
    for e in fs::read_dir(LIVE)? {
        let e = e?;
        let id = e.file_name().to_string_lossy().to_string();
        if identity::full_id(&id) {
            peers.push((id, serde_json::from_slice::<Value>(&fs::read(e.path())?)?));
        }
    }
    for (id, me) in &peers {
        let path = Path::new(HOSTS).join(id).join("hosts");
        if !path.is_file() {
            continue;
        }
        let mut text = String::from(
            "127.0.0.1 localhost localhost.localdomain\n::1 localhost ip6-localhost\n",
        );
        for net in me["ips"].as_object().context("Missing CNI IPs")?.keys() {
            for (_, peer) in &peers {
                if let Some(ip) = peer["ips"][net].as_str() {
                    let names = peer["names"]
                        .as_array()
                        .context("Missing aliases")?
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    text.push_str(&format!("{ip} {}\n", names.join(" ")));
                }
            }
        }
        let meta: Value = serde_json::from_slice(&fs::read(path.with_file_name("meta.json"))?)?;
        if let Some(extra) = meta["ExtraHosts"].as_object() {
            for (k, v) in extra {
                if let Some(ip) = v.as_str() {
                    text.push_str(&format!("{ip} {k}\n"))
                }
            }
        }
        // Update the existing bind-mounted inode.
        fs::write(path, text)?;
    }
    Ok(())
}
pub fn hook(state: &Value, id: &str, release: bool) -> Result<()> {
    let a = &state["annotations"];
    let nets: Vec<String> =
        serde_json::from_str(a["nerdctl/networks"].as_str().context("Missing network")?)?;
    if nets.len() == 1 && (nets[0] == "host" || nets[0].starts_with("container:")) {
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(LIVE)?;
    let guard = fs::File::open(LIVE)?;
    guard.lock()?;
    let path = Path::new(LIVE).join(id);
    if path.try_exists()? {
        let saved: Value = serde_json::from_slice(&fs::read(&path)?)?;
        cleanup(
            id,
            saved["steps"].as_array().context("Missing CNI journal")?,
        )?;
        fs::remove_file(&path)?;
        hosts()?;
    }
    if release {
        return Ok(());
    }
    let pid = state["pid"]
        .as_u64()
        .filter(|n| *n > 1)
        .context("Missing runtime PID")?;
    let ns = format!("/proc/{pid}/ns/net");
    ensure!(
        fs::read_link(&ns)? != fs::read_link("/proc/self/ns/net")?,
        "Expected private network namespace"
    );
    let conf: Value = serde_json::from_slice(&fs::read(
        Path::new(fast::ROOT).join(id).join("network-config.json"),
    )?)?;
    let mut ports = vec![];
    for p in conf["portMappings"].as_array().into_iter().flatten() {
        ports.push(json!({"hostPort":p["HostPort"],"containerPort":p["ContainerPort"],"hostIP":p["HostIP"],"protocol":p["Protocol"]}));
    }
    let configs = networks()?;
    let names = [
        "nerdctl/name",
        "nerdctl/hostname",
        "com.docker.compose.service",
    ]
    .iter()
    .filter_map(|k| a[*k].as_str())
    .filter(|s| isolated::valid_name(s))
    .collect::<Vec<_>>();
    let mut ips = json!({});
    let mut steps = vec![];
    let result = (|| -> Result<()> {
        check(Command::new("/usr/bin/nsenter").args([
            &format!("--net={ns}"),
            "--",
            "/usr/sbin/ip",
            "link",
            "set",
            "lo",
            "up",
        ]))?;
        for (i, net) in nets.iter().enumerate() {
            let c = configs
                .iter()
                .find(|v| v["name"] == *net)
                .context("Missing CNI network")?;
            let iface = format!("eth{i}");
            let mut prev = None;
            for plugin in c["plugins"].as_array().context("Invalid network list")? {
                let mut cfg = plugin.clone();
                cfg["name"] = json!(net);
                cfg["cniVersion"] = c["cniVersion"].clone();
                if let Some(v) = prev.take() {
                    cfg["prevResult"] = v;
                }
                if i == 0 && cfg["capabilities"]["portMappings"] == true {
                    cfg["runtimeConfig"] = json!({"portMappings":ports});
                }
                let reply = invoke(id, &ns, &iface, &cfg, "ADD")?;
                steps.push(json!({"iface":iface,"config":cfg}));
                if let Some(ip) = reply["ips"][0]["address"]
                    .as_str()
                    .and_then(|s| s.split('/').next())
                {
                    ips[net] = json!(ip)
                }
                journal(id, &steps, &ips, &names)?;
                prev = Some(reply);
            }
        }
        hosts()
    })();
    if result.is_err() && cleanup(id, &steps).is_ok() {
        let _ = fs::remove_file(path);
        let _ = hosts();
    }
    result
}

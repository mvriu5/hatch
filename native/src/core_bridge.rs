//! A bridge lives in a dedicated namespace. The host routing table and
//! firewall stay untouched. Only explicitly published TCP ports cross it.
use super::*;
#[path = "core_egress.rs"]
pub mod egress;
use std::{
    net::{Ipv4Addr, TcpListener},
    os::fd::AsRawFd,
};

pub fn port(raw: &str) -> Result<(u16, u16)> {
    let raw = raw.strip_prefix("127.0.0.1:").unwrap_or(raw);
    let raw = raw.strip_suffix("/tcp").unwrap_or(raw);
    let (host, guest) = raw.split_once(':').context("Expected HOST:CONTAINER")?;
    let pair = (host.parse()?, guest.parse()?);
    ensure!(pair.0 > 0 && pair.1 > 0, "Port zero is not supported");
    Ok(pair)
}
fn endpoint(id: &str) -> String {
    format!("hatch-ep-{id}")
}
/// Networks of one project use different subnets, so a service can join several.
pub fn subnet(dir: &Path) -> Result<u8> {
    let path = dir.join("subnet");
    if !path.try_exists()? {
        return Ok(0);
    }
    Ok(fs::read_to_string(path)?.trim().parse()?)
}
/// Every bridge of a container with its address there.
pub fn addresses(meta: &Value) -> Vec<(&str, &str)> {
    let own = [
        (&meta["NetworkMode"], &meta["IPAddress"]),
        (&meta["SecondaryNetwork"], &meta["SecondaryAddress"]),
    ];
    let extra = meta["Networks"].as_array().into_iter().flatten();
    own.into_iter()
        .chain(extra.map(|e| (&e["Name"], &e["IPAddress"])))
        .filter_map(|(net, ip)| Some((net.as_str()?, ip.as_str().filter(|s| !s.is_empty())?)))
        .collect()
}
pub fn allocate(stage: &Path, nets: &[(&str, PathBuf)], id: &str) -> Result<PathBuf> {
    let mut links = vec![];
    let mut subnets = vec![];
    let mut outgoing = false;
    for (net, dir) in nets {
        let mut used = [false; 256];
        for other in references(NETWORK, net)? {
            let peer = read(&Path::new(BASE).join(other).join("meta"))?;
            let ip = addresses(&peer)
                .into_iter()
                .find(|(name, _)| name == net)
                .context("Missing bridge address")?
                .1
                .parse::<Ipv4Addr>()?;
            used[ip.octets()[3] as usize] = true;
        }
        let slot = (2..255).find(|n| !used[*n]).context("Bridge is full")?;
        let subnet = subnet(dir)?;
        ensure!(
            !subnets.contains(&subnet),
            "Networks share the subnet 10.89.{subnet}.0/24"
        );
        subnets.push(subnet);
        links.push(
            json!({"Name":net,"switch":net_id(dir)?,"address":format!("10.89.{subnet}.{slot}")}),
        );
        outgoing |= dir.join("egress").try_exists()?;
    }
    let first = links.remove(0);
    write(
        &stage.join("bridge"),
        &json!({"switch":first["switch"],"address":first["address"],"extra":links}),
    )?;
    if outgoing {
        fs::write(
            stage.join("egress"),
            "nameserver 127.0.0.11\noptions timeout:3 attempts:2\n",
        )?;
    }
    Ok(net_path(&endpoint(id)))
}
fn mac(addr: Ipv4Addr) -> String {
    let [a, b, c, d] = addr.octets();
    format!("02:42:{a:02x}:{b:02x}:{c:02x}:{d:02x}")
}
/// Feed several commands to one process instead of starting one for each.
fn feed(cmd: &mut Command, input: &str) -> Result<()> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    let mut pipe = child.stdin.take().context("Missing input")?;
    let sent = std::io::Write::write_all(&mut pipe, input.as_bytes());
    drop(pipe);
    let status = child.wait()?;
    ensure!(status.success(), "Network setup failed: {status}");
    Ok(sent?)
}
fn batch(ns: &str, input: &str) -> Result<()> {
    feed(
        Command::new("/usr/sbin/ip").args(["-n", ns, "-batch", "-"]),
        input,
    )
}
/// The first command prepares /run/netns, which must not happen twice at once.
fn add_namespace(name: &str) -> Result<()> {
    let guard = File::create(Path::new(LIVE).join("netns.lock"))?;
    guard.lock()?;
    ip(&["netns", "add", name])
}
fn switch(network: &Path) -> Result<()> {
    // Containers of one network may start at the same time.
    let guard = File::open(network)?;
    guard.lock()?;
    let sw = net_id(network)?;
    if !net_path(&sw).try_exists()? {
        add_namespace(&sw)?;
        if let Err(e) = batch(&sw, "link add br0 type bridge\nlink set br0 up\n") {
            let _ = ip(&["netns", "delete", &sw]);
            return Err(e);
        }
    }
    Ok(())
}
struct Link {
    network: PathBuf,
    address: Ipv4Addr,
}
fn links(dir: &Path, network: &Path) -> Result<Vec<Link>> {
    let data = read(&dir.join("bridge"))?;
    ensure!(data["switch"] == net_id(network)?, "Network changed");
    let mut out = vec![Link {
        network: network.to_owned(),
        address: data["address"].as_str().context("Missing IP")?.parse()?,
    }];
    for extra in data["extra"].as_array().into_iter().flatten() {
        let network = resource(NETWORK, extra["Name"].as_str().context("Missing network")?)?;
        ensure!(extra["switch"] == net_id(&network)?, "Network changed");
        out.push(Link {
            network,
            address: extra["address"].as_str().context("Missing IP")?.parse()?,
        });
    }
    // Imported containers keep their second network in the metadata.
    let m = read(&dir.join("meta"))?;
    if let Some(other) = m["SecondaryNetwork"].as_str() {
        out.push(Link {
            network: resource(NETWORK, other)?,
            address: m["SecondaryAddress"]
                .as_str()
                .context("Missing secondary address")?
                .parse()?,
        });
    }
    Ok(out)
}
fn connect(ns: &str, id: &str, links: &[Link], egress: bool) -> Result<()> {
    let peer = format!("v{}", &id[..13]);
    let mut text = "link set lo up\n".to_owned();
    for (i, link) in links.iter().enumerate() {
        // Create the peer in the bridge namespace. Moving it there later costs
        // tens of milliseconds. A replacement may reuse the address. Neighbors
        // keep reaching it because the hardware address follows the IP.
        text.push_str(&format!(
            "link add eth{i} address {} type veth peer name {peer} netns {}\naddr add {}/24 dev eth{i}\nlink set eth{i} up\n",
            mac(link.address),
            net_id(&link.network)?,
            link.address
        ));
    }
    if egress {
        text.push_str("route add default dev lo\n");
    }
    batch(ns, &text)?;
    for link in links {
        batch(
            &net_id(&link.network)?,
            &format!("link set {peer} master br0 up\n"),
        )?;
    }
    if egress {
        egress::redirect(ns)?;
    }
    Ok(())
}
/// The caller holds the lock of this container. Its metadata keeps the
/// network from being removed, so no other container has to wait.
pub fn prepare(dir: &Path, network: &Path) -> Result<()> {
    let id = dir
        .file_name()
        .unwrap()
        .to_str()
        .context("Invalid endpoint")?;
    ensure!(identity::full_id(id), "Invalid ID");
    let links = links(dir, network)?;
    for link in &links {
        switch(&link.network)?;
    }
    let ns = endpoint(id);
    if !net_path(&ns).try_exists()? {
        add_namespace(&ns)?;
        let egress = dir.join("egress").try_exists()?;
        if let Err(e) = connect(&ns, id, &links, egress) {
            let _ = ip(&["netns", "delete", &ns]);
            return Err(e);
        }
    }
    Ok(())
}
pub fn detach(dir: &Path, id: &str) -> Result<()> {
    let ns = endpoint(id);
    if dir.join("bridge").try_exists()? && net_path(&ns).try_exists()? {
        ip(&["netns", "delete", &ns])?;
    }
    Ok(())
}
pub fn display(m: &Value) -> String {
    m["Publish"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| format!("127.0.0.1:{}->{}/tcp", p[0], p[1]))
        .collect::<Vec<_>>()
        .join(", ")
}
pub struct Proxy(
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
);
impl Proxy {
    pub fn stop(self) {
        let _ = self.0.send(());
        let _ = self.1.join();
    }
}
pub fn publish(dir: &Path, id: &str) -> Result<Option<Proxy>> {
    if !dir.join("bridge").try_exists()? {
        return Ok(None);
    }
    let ports: Vec<(u16, u16)> =
        serde_json::from_value(read(&dir.join("meta"))?["Publish"].clone())?;
    if ports.is_empty() {
        return Ok(None);
    }
    let mut sockets = Vec::new();
    for (host, guest) in ports {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, host))
            .with_context(|| format!("Cannot bind 127.0.0.1:{host}"))?;
        socket.set_nonblocking(true)?;
        sockets.push((socket, guest));
    }
    let file = File::open(net_path(&endpoint(id)))?;
    let (ready, rx) = std::sync::mpsc::sync_channel(1);
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        // SAFETY: this owned FD remains open during setns. Only this dedicated
        // thread changes namespace. Accepted sockets retain the host namespace.
        if unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
            let _ = ready.send(Err(std::io::Error::last_os_error()));
            return;
        }
        let result = || -> std::io::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                for (socket, port) in sockets {
                    let listener = tokio::net::TcpListener::from_std(socket)?;
                    tokio::spawn(relay(listener, port));
                }
                let _ = ready.send(Ok(()));
                let _ = shutdown.await;
                Ok(())
            })
        };
        if let Err(e) = result() {
            eprintln!("Core proxy: {e}")
        }
    });
    rx.recv_timeout(Duration::from_secs(2))??;
    Ok(Some(Proxy(stop, thread)))
}
// Do not replay any payload. Retry only a refused TCP handshake while
// the container's server is binding after start or restart.
async fn dial(port: u16) -> std::io::Result<tokio::net::TcpStream> {
    let start = Instant::now();
    loop {
        match tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    && start.elapsed() < Duration::from_secs(2) =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            result => return result,
        }
    }
}
async fn relay(listener: tokio::net::TcpListener, port: u16) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        let Ok(permit) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok((mut from, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Ok(Ok(mut to)) = tokio::time::timeout(Duration::from_secs(5), dial(port)).await {
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            }
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_hardware_address() {
        assert_eq!(mac(Ipv4Addr::new(10, 89, 0, 17)), "02:42:0a:59:00:11");
    }
    #[test]
    fn local_only() {
        assert_eq!(port("127.0.0.1:8080:80/tcp").unwrap(), (8080, 80));
        for bad in ["0.0.0.0:8080:80", "80:0", "1:65536", "80:53/udp", "80"] {
            assert!(port(bad).is_err())
        }
    }
}

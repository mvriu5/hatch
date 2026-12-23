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
pub fn allocate(stage: &Path, dir: &Path, net: &str, id: &str) -> Result<PathBuf> {
    let mut used = [false; 256];
    for other in references(NETWORK, net)? {
        let peer = read(&Path::new(BASE).join(other).join("meta"))?;
        let ip = peer["IPAddress"]
            .as_str()
            .context("Missing bridge address")?
            .parse::<Ipv4Addr>()?;
        used[ip.octets()[3] as usize] = true;
    }
    let slot = (2..255).find(|n| !used[*n]).context("Bridge is full")?;
    let addr = format!("10.89.0.{slot}");
    write(
        &stage.join("bridge"),
        &json!({"switch":net_id(dir)?,"address":addr}),
    )?;
    if dir.join("egress").try_exists()? {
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
fn setup_link(ns: &str, sw: &str, ip_addr: &str, id: &str, iface: &str) -> Result<()> {
    let peer = format!("v{}", &id[..13]);
    ip(&["-n", ns, "link", "set", "lo", "up"])?;
    // A replacement may reuse the address. Neighbors keep reaching it because
    // the hardware address follows the IP instead of being random.
    let mac = mac(ip_addr.parse()?);
    ip(&[
        "-n", ns, "link", "add", iface, "address", &mac, "type", "veth", "peer", "name", &peer,
    ])?;
    ip(&["-n", ns, "link", "set", &peer, "netns", sw])?;
    ip(&["-n", sw, "link", "set", &peer, "master", "br0", "up"])?;
    ip(&[
        "-n",
        ns,
        "addr",
        "add",
        &format!("{ip_addr}/24"),
        "dev",
        iface,
    ])?;
    ip(&["-n", ns, "link", "set", iface, "up"])
}
fn switch(sw: &str) -> Result<()> {
    if !net_path(sw).try_exists()? {
        ip(&["netns", "add", sw])?;
        let init = ip(&["-n", sw, "link", "add", "br0", "type", "bridge"])
            .and_then(|_| ip(&["-n", sw, "link", "set", "br0", "up"]));
        if let Err(e) = init {
            let _ = ip(&["netns", "delete", sw]);
            return Err(e);
        }
    }

    Ok(())
}
pub fn prepare(dir: &Path, network: &Path) -> Result<()> {
    let id = dir
        .file_name()
        .unwrap()
        .to_str()
        .context("Invalid endpoint")?;
    ensure!(identity::full_id(id), "Invalid ID");
    let sw = net_id(network)?;
    let data = read(&dir.join("bridge"))?;
    ensure!(data["switch"] == sw, "Network changed");
    let addr = data["address"].as_str().context("Missing IP")?;
    let ns = endpoint(id);
    switch(&sw)?;
    if !net_path(&ns).try_exists()? {
        ip(&["netns", "add", &ns])?;
        if let Err(e) = setup_link(&ns, &sw, addr, id, "eth0").and_then(|_| {
            let m = read(&dir.join("meta"))?;
            if let Some(other) = m["SecondaryNetwork"].as_str() {
                let second = net_id(&resource(NETWORK, other)?)?;
                switch(&second)?;
                setup_link(
                    &ns,
                    &second,
                    m["SecondaryAddress"]
                        .as_str()
                        .context("Missing secondary address")?,
                    id,
                    "eth1",
                )?;
            }
            if dir.join("egress").try_exists()? {
                egress::setup(&ns)
            } else {
                Ok(())
            }
        }) {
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

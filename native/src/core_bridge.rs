//! A bridge lives in a dedicated namespace. The host routing table and
//! firewall stay untouched. Only explicitly published loopback ports cross it.
use super::*;
#[path = "core_egress.rs"]
pub mod egress;
#[path = "core_bridge_windows.rs"]
pub mod windows;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket},
    os::fd::AsRawFd,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Port {
    pub host: u16,
    pub guest: u16,
    udp: bool,
    v6: bool,
}
impl Port {
    pub fn key(self) -> (u16, bool, bool) {
        (self.host, self.udp, self.v6)
    }
    fn ip(self) -> IpAddr {
        if self.v6 {
            Ipv6Addr::LOCALHOST.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        }
    }
    pub fn metadata(self) -> Value {
        json!([
            self.host,
            self.guest,
            if self.udp { "udp" } else { "tcp" },
            self.ip()
        ])
    }
    fn stored(p: &Value) -> Result<Self> {
        ensure!(
            matches!(p.as_array().map(Vec::len), Some(2 | 4)),
            "Invalid binding"
        );
        let host = serde_json::from_value::<u16>(p[0].clone())?;
        let guest = serde_json::from_value::<u16>(p[1].clone())?;
        ensure!(host > 0 && guest > 0, "Port zero is not supported");
        let udp = match &p[2] {
            Value::Null => false,
            v if v == "tcp" => false,
            v if v == "udp" => true,
            _ => anyhow::bail!("Invalid protocol"),
        };
        let v6 = match &p[3] {
            Value::Null => false,
            v if v == "127.0.0.1" => false,
            v if v == "::1" => true,
            _ => anyhow::bail!("Invalid loopback address"),
        };
        Ok(Self {
            host,
            guest,
            udp,
            v6,
        })
    }
}
pub fn port(raw: &str) -> Result<Port> {
    let (raw, protocol) = raw.split_once('/').unwrap_or((raw, "tcp"));
    ensure!(matches!(protocol, "tcp" | "udp"), "Expected tcp or udp");
    let v6 = raw.starts_with("[::1]:");
    let raw = raw
        .strip_prefix("[::1]:")
        .or_else(|| raw.strip_prefix("127.0.0.1:"))
        .unwrap_or(raw);
    let (host, guest) = raw.split_once(':').context("Expected HOST:CONTAINER")?;
    ensure!(
        [host, guest]
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_digit())),
        "Only loopback port mappings are supported"
    );
    let (host, guest) = (host.parse()?, guest.parse()?);
    ensure!(host > 0 && guest > 0, "Port zero is not supported");
    Ok(Port {
        host,
        guest,
        udp: protocol == "udp",
        v6,
    })
}
pub fn host_ip(p: &Value) -> &str {
    p[3].as_str().unwrap_or("127.0.0.1")
}
pub fn display_ip(p: &Value) -> &str {
    if host_ip(p) == "::1" {
        "[::1]"
    } else {
        "127.0.0.1"
    }
}
pub fn protocol(p: &Value) -> &str {
    p[2].as_str().unwrap_or("tcp")
}
pub fn ipv6_of(meta: &Value, net: &str) -> Option<String> {
    let link = if meta["NetworkMode"] == net {
        meta
    } else {
        meta["Networks"]
            .as_array()?
            .iter()
            .find(|v| v["Name"] == net)?
    };
    link["GlobalIPv6Address"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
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
    let mut egress6 = None;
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
        let outbound = dir.join("egress").try_exists()?;
        let address6 = if dir.join("ipv6").try_exists()? {
            let ip = ula(subnet, slot as u8).to_string();
            fs::write(stage.join("ipv6"), "1")?;
            if outbound && egress6.is_none() {
                egress6 = Some(ip.clone());
            }
            Some(ip)
        } else {
            None
        };
        if outbound && dir.join("udp").try_exists()? {
            fs::write(stage.join("udp"), "1")?;
        }
        links.push(json!({"Name":net,"switch":net_id(dir)?,"address":format!("10.89.{subnet}.{slot}"),"address6": address6}));
        outgoing |= outbound;
    }
    let first = links.remove(0);
    write(
        &stage.join("bridge"),
        &json!({"switch":first["switch"],"address":first["address"],"address6":first["address6"],"extra":links}),
    )?;
    if let Some(ip) = egress6 {
        fs::write(stage.join("egress6"), ip)?;
    }
    if outgoing {
        fs::write(
            stage.join("egress"),
            "nameserver 127.0.0.11\noptions timeout:3 attempts:2\n",
        )?;
    }
    Ok(net_path(&endpoint(id)))
}
pub fn ula(subnet: u8, slot: u8) -> Ipv6Addr {
    Ipv6Addr::new(0xfd89, 0x6861, 0x7463, subnet.into(), 0, 0, 0, slot.into())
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
fn connect(ns: &str, id: &str, links: &[Link], dir: &Path) -> Result<()> {
    let egress = dir.join("egress").try_exists()?;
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
        if link.network.join("ipv6").try_exists()? {
            let [_, _, subnet, slot] = link.address.octets();
            text.push_str(&format!(
                "addr add {}/64 dev eth{i} nodad\n",
                ula(subnet, slot)
            ));
        }
    }
    if egress {
        text.push_str("route add default dev lo\n");
        if dir.join("egress6").try_exists()? {
            text.push_str("route add ::/0 dev lo\n");
        }
    }
    batch(ns, &text)?;
    for link in links {
        batch(
            &net_id(&link.network)?,
            &format!("link set {peer} master br0 up\n"),
        )?;
    }
    if egress {
        egress::redirect(ns, dir)?;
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
        if let Err(e) = connect(&ns, id, &links, dir) {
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
        .map(|p| format!("{}:{}->{}/{}", display_ip(p), p[0], p[1], protocol(p)))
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
    let meta = read(&dir.join("meta"))?;
    let ports = meta["Publish"].as_array().context("Missing port list")?;
    if ports.is_empty() {
        return Ok(None);
    }
    enum Bound {
        Tcp(TcpListener, Option<windows::Published>),
        Udp(UdpSocket),
    }
    let mut sockets = Vec::new();
    for data in ports {
        let p = Port::stored(data)?;
        let addr = SocketAddr::new(p.ip(), p.host);
        let bound = if p.udp {
            let socket =
                UdpSocket::bind(addr).with_context(|| format!("Cannot bind {addr}/udp"))?;
            socket.set_nonblocking(true)?;
            Bound::Udp(socket)
        } else {
            let socket =
                TcpListener::bind(addr).with_context(|| format!("Cannot bind {addr}/tcp"))?;
            socket.set_nonblocking(true)?;
            // Only advertise a port after acquiring its real loopback listener.
            // Linux networking stays available if the Windows helper is absent.
            let local = (!p.v6)
                .then(|| windows::Published::bind(p.host).ok())
                .flatten();
            Bound::Tcp(socket, local)
        };
        sockets.push((bound, SocketAddr::new(p.ip(), p.guest)));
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
                    match socket {
                        Bound::Tcp(listener, local) => {
                            if let Some(local) = local {
                                tokio::spawn(local.serve(port));
                            }
                            tokio::spawn(relay(tokio::net::TcpListener::from_std(listener)?, port))
                        }
                        Bound::Udp(udp) => {
                            tokio::spawn(udp_relay(tokio::net::UdpSocket::from_std(udp)?, port))
                        }
                    };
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
async fn dial(port: SocketAddr) -> std::io::Result<tokio::net::TcpStream> {
    let start = Instant::now();
    let mut retry_ms = 1;
    let mut attempts = 0;
    loop {
        attempts += 1;
        match tokio::net::TcpStream::connect(port).await {
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    && start.elapsed() < Duration::from_secs(2) =>
            {
                // A newly launched listener is often only a few milliseconds away.
                tokio::time::sleep(Duration::from_millis(retry_ms)).await;
                if start.elapsed() >= Duration::from_millis(16) {
                    retry_ms = (retry_ms * 2).min(25);
                }
            }
            result => {
                if let Ok(stream) = &result {
                    let _ = stream.set_nodelay(true);
                }
                if std::env::var_os("HATCH_TRACE_NETWORK").is_some() {
                    eprintln!(
                        "network guest_connect_us={} attempts={attempts} connected={}",
                        start.elapsed().as_micros(),
                        result.is_ok()
                    );
                }
                return result;
            }
        }
    }
}
async fn relay(listener: tokio::net::TcpListener, port: SocketAddr) {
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
                let _ = from.set_nodelay(true);
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            }
        });
    }
}
// One connected socket in the guest per host peer. Never send a reply to
// anyone other than its originating loopback client. Polling is bounded by
// the peer limit, and inactive reply sockets expire with the session.
async fn udp_relay(socket: tokio::net::UdpSocket, guest: SocketAddr) {
    use std::{collections::HashMap, sync::Arc};
    use tokio::net::UdpSocket;
    let socket = Arc::new(socket);
    let mut clients: HashMap<SocketAddr, (Arc<UdpSocket>, Instant, tokio::task::JoinHandle<()>)> =
        HashMap::new();
    let mut sweep = tokio::time::interval(Duration::from_secs(2));
    let mut buf = vec![0u8; 65536];
    loop {
        tokio::select! {
            _=sweep.tick()=>{
                clients.retain(|_,(_,last,task)|{
                    if last.elapsed()>=Duration::from_secs(30) || task.is_finished(){task.abort();false}else{true}
                });
            },
            message=socket.recv_from(&mut buf)=>{
                let Ok((n,peer))=message else {tokio::time::sleep(Duration::from_millis(50)).await; continue};
                if !peer.ip().is_loopback(){continue;}
                let room=clients.len()<128;
                let (upstream,last,_) = match clients.entry(peer){
                    std::collections::hash_map::Entry::Occupied(entry)=>entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry)=>{
                        if !room {continue;}
                        let Ok(s)=UdpSocket::bind(SocketAddr::new(guest.ip(),0)).await else {continue;};
                        if s.connect(guest).await.is_err() {continue;}
                        let s=Arc::new(s);
                        let incoming=s.clone();
                        let response=socket.clone();
                        let task=tokio::spawn(async move{
                            let mut chunk=vec![0u8;65536];
                            loop {
                                match incoming.recv(&mut chunk).await {
                                    Ok(n)=>{let _=response.send_to(&chunk[..n],peer).await;},
                                    Err(e) if e.kind()==std::io::ErrorKind::ConnectionRefused=>continue,
                                    Err(_)=>return,
                                }
                            }
                        });
                        entry.insert((s,Instant::now(),task))
                    }
                };
                *last=Instant::now();
                let _=upstream.send(&buf[..n]).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn refused_handshake_retries_without_probing_the_application() -> Result<()> {
        use tokio::{
            io::AsyncReadExt,
            time::{sleep, timeout},
        };
        let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
        let connect = tokio::spawn(dial(addr));
        sleep(Duration::from_millis(10)).await;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let socket = timeout(Duration::from_secs(3), connect).await???;
        assert!(socket.nodelay()?);
        drop(socket);
        let (mut peer, _) = listener.accept().await?;
        let mut bytes = vec![];
        peer.read_to_end(&mut bytes).await?;
        assert!(bytes.is_empty());
        Ok(())
    }
    #[test]
    fn stable_hardware_address() {
        assert_eq!(mac(Ipv4Addr::new(10, 89, 0, 17)), "02:42:0a:59:00:11");
    }
    #[test]
    fn protocol_and_host_are_independent() -> Result<()> {
        let mut keys = std::collections::BTreeSet::new();
        for raw in [
            "8080:80",
            "8080:80/udp",
            "[::1]:8080:80",
            "[::1]:8080:80/udp",
        ] {
            let p = port(raw)?;
            assert!(keys.insert(p.key()));
            assert_eq!(p, Port::stored(&p.metadata())?);
        }
        assert_eq!(Port::stored(&json!([8080, 80]))?, port("8080:80")?);
        assert_eq!(
            display(&json!({"Publish":[[80,40],[80,44,"udp","::1"]]})),
            "127.0.0.1:80->40/tcp, [::1]:80->44/udp"
        );
        assert!(Port::stored(&json!([80, 40, "tcp", "0.0.0.0"])).is_err());
        Ok(())
    }
    #[test]
    fn ula_is_scoped_to_each_link() {
        assert_eq!(ula(17, 42).to_string(), "fd89:6861:7463:11::2a");
        let m = json!({"NetworkMode":"one","GlobalIPv6Address":"fd89:6861:7463::2","Networks":[{"Name":"two","GlobalIPv6Address":"fd89:6861:7463:1::3"}]});
        assert_eq!(ipv6_of(&m, "one"), Some(ula(0, 2).to_string()));
        assert_eq!(ipv6_of(&m, "two"), Some(ula(1, 3).to_string()));
        assert_eq!(ipv6_of(&m, "three"), None);
    }
    #[test]
    fn local_only() {
        assert_eq!(
            port("127.0.0.1:8080:80/tcp").unwrap().key(),
            (8080, false, false)
        );
        for bad in [
            "0.0.0.0:8080:80",
            "80:0",
            "1:65536",
            "80:53/sctp",
            "[::]:80:53",
            "80",
        ] {
            assert!(port(bad).is_err())
        }
    }
}

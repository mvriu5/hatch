//! Sockets are bound inside the endpoint. Only the relay opens host sockets.
//! No interface, NAT rule or forwarding sysctl is installed on the host.
use super::*;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::unix::fs::OpenOptionsExt;
use tokio::io::{Interest, unix::AsyncFd};
use tokio::net::{TcpStream, UdpSocket as AsyncUdp};
use tokio::time::timeout;

fn v6_enabled(dir: &Path) -> Result<bool> {
    Ok(dir.join("egress6").try_exists()? && dir.join("ipv6").try_exists()?)
}
const TCP_RULES: &str = "*nat\n\
        -A OUTPUT -d 127.0.0.0/8 -j RETURN\n\
        -A OUTPUT -d 10.90.0.0/24 -j RETURN\n\
        -A OUTPUT -d 10.89.0.0/16 -j RETURN\n\
        -A OUTPUT -p tcp -j REDIRECT --to-ports 15001\n\
        COMMIT\n";

/// The calling build thread keeps only the namespace handle. No network
/// object is named, mounted or routed on the host, even across parallel RUNs.
pub fn build_network() -> Result<(File, Proxy)> {
    let ns = std::thread::spawn(|| -> Result<File> {
        // SAFETY: only this short-lived thread and its new children enter the
        // private namespace. A failed unshare aborts before any network setup.
        if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        feed(
            Command::new("/usr/sbin/ip").args(["-batch", "-"]),
            "link set lo up\naddr add 10.90.0.2/32 dev lo\nroute add default dev lo src 10.90.0.2\n",
        )?;
        feed(
            Command::new("/usr/sbin/iptables-restore").args(["-w", "3", "-n"]),
            TCP_RULES,
        )?;
        Ok(File::open("/proc/thread-self/ns/net")?)
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Build namespace thread failed"))??;
    let relay = start(ns.try_clone()?, false, None)?;
    Ok((ns, relay))
}

pub fn redirect(ns: &str, dir: &Path) -> Result<()> {
    if v6_enabled(dir)? {
        feed(
            Command::new("/usr/sbin/ip").args([
                "netns",
                "exec",
                ns,
                "/usr/sbin/ip6tables-restore",
                "-w",
                "3",
                "-n",
            ]),
            "*nat\n-A OUTPUT -d 2000::/3 -p tcp -j REDIRECT --to-ports 15001\nCOMMIT\n",
        )?;
    }
    let rules = TCP_RULES;
    feed(
        Command::new("/usr/sbin/ip").args([
            "netns",
            "exec",
            ns,
            "/usr/sbin/iptables-restore",
            "-w",
            "3",
            "-n",
        ]),
        rules,
    )
}
fn permitted(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && a != 0
        && a < 224
        && !(a == 100 && (64..128).contains(&b))
        && !(a == 192 && ((b == 0 && matches!(c, 0 | 2)) || (b == 88 && c == 99)))
        && !(a == 198 && (matches!(b, 18 | 19) || (b == 51 && c == 100)))
        && !(a == 203 && b == 0 && c == 113)
        && ip != Ipv4Addr::new(168, 63, 129, 16)
}
fn original(stream: &TcpStream) -> Option<SocketAddrV4> {
    let mut addr = libc::sockaddr_in {
        sin_family: 0,
        sin_port: 0,
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
    // SAFETY: fd remains borrowed, both output buffers are writable and sized.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_IP,
            80,
            std::ptr::from_mut(&mut addr).cast(),
            &mut len,
        )
    };
    let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
    let port = u16::from_be(addr.sin_port);
    (rc == 0
        && len as usize == std::mem::size_of_val(&addr)
        && addr.sin_family as i32 == libc::AF_INET
        && port != 0
        && permitted(ip))
    .then_some(SocketAddrV4::new(ip, port))
}
fn public6(ip: Ipv6Addr) -> bool {
    let [first, second, third, ..] = ip.segments();
    (0x2000..0x4000).contains(&first)
        && !(first == 0x2001 && (second <= 0x1ff || second == 0xdb8))
        && !(first == 0x3fff && second < 0x1000)
        && first != 0x2002
        && [first, second, third] != [0x2620, 0x4f, 0x8000]
}
fn original6(stream: &TcpStream) -> Option<SocketAddr> {
    // SAFETY: the IPv6 address is a plain C record, initialized to zeros.
    let mut addr: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
    // SAFETY: output buffers and the borrowed stream are live for the syscall.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_IPV6,
            80,
            std::ptr::from_mut(&mut addr).cast(),
            &mut len,
        )
    };
    let ip = Ipv6Addr::from(addr.sin6_addr.s6_addr);
    let port = u16::from_be(addr.sin6_port);
    (rc == 0
        && len as usize == std::mem::size_of_val(&addr)
        && addr.sin6_family as i32 == libc::AF_INET6
        && port > 0
        && public6(ip))
    .then_some(SocketAddr::new(ip.into(), port))
}
async fn tcp(listener: tokio::net::TcpListener, v6: bool) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok((mut client, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Some(dst) = (if v6 {
            original6(&client)
        } else {
            original(&client).map(SocketAddr::V4)
        }) else {
            continue;
        };
        tokio::spawn(async move {
            let _slot = slot;
            if let Ok(Ok(mut server)) =
                timeout(Duration::from_secs(10), TcpStream::connect(dst)).await
            {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        });
    }
}
async fn dns(socket: AsyncUdp, resolver: Ipv4Addr) {
    let socket = std::sync::Arc::new(socket);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(32));
    let mut buf = [0u8; 4096];
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok((n, source)) = socket.recv_from(&mut buf).await else {
            return;
        };
        if !source.ip().is_loopback() || n < 12 || buf[2] & 0xf8 != 0 || buf[4..6] != [0, 1] {
            continue;
        }
        let query = buf[..n].to_vec();
        let reply = socket.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = timeout(Duration::from_secs(4), async {
                let upstream = AsyncUdp::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
                upstream.connect((resolver, 53)).await?;
                upstream.send(&query).await?;
                let mut data = [0; 4096];
                let n = upstream.recv(&mut data).await?;
                if n >= 12 && data[..2] == query[..2] && data[2] & 128 != 0 {
                    reply.send_to(&data[..n], source).await?;
                }
                Ok::<_, std::io::Error>(())
            })
            .await;
        });
    }
}
pub fn launch(dir: &Path, id: &str) -> Result<Option<Proxy>> {
    if !dir.join("egress").try_exists()? {
        return Ok(None);
    }
    // Read the resolver in start(), before entering the endpoint.
    let file = File::open(net_path(&endpoint(id)))?;
    let v6 = v6_enabled(dir)?;
    let udp_sources = if dir.join("udp").try_exists()? {
        let meta = read(&dir.join("meta"))?;
        // Grants are scoped per bridge. An IPv4-only UDP grant and a
        // separate IPv6 TCP grant must never combine into IPv6 UDP access.
        let mut v4 = None;
        let mut v6ip = None;
        for (net, ip) in addresses(&meta) {
            let path = resource(NETWORK, net)?;
            if !path.join("egress").try_exists()? || !path.join("udp").try_exists()? {
                continue;
            }
            v4.get_or_insert(ip.parse::<Ipv4Addr>()?);
            if v6 && v6ip.is_none() && path.join("ipv6").try_exists()? {
                v6ip = ipv6_of(&meta, net)
                    .map(|s| s.parse::<Ipv6Addr>())
                    .transpose()?;
            }
        }
        Some((id, v4.context("No source for UDP relay")?, v6ip))
    } else {
        None
    };
    Ok(Some(start(file, v6, udp_sources)?))
}
fn start(
    file: File,
    v6: bool,
    udp_sources: Option<(&str, Ipv4Addr, Option<Ipv6Addr>)>,
) -> Result<Proxy> {
    let resolver = fs::read_to_string("/etc/resolv.conf")?
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? != "nameserver" {
                return None;
            }
            parts.next()?.parse::<Ipv4Addr>().ok()
        })
        .context("No IPv4 DNS resolver")?;
    let datagram_egress = udp_sources.is_some();
    let (listener, udp, tcp6, tunnel) = std::thread::spawn(move || -> Result<_> {
        // SAFETY: only this temporary thread switches namespaces, using an owned descriptor.
        if unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 15001))?;
        let udp = UdpSocket::bind(("127.0.0.11", 53))?;
        listener.set_nonblocking(true)?;
        udp.set_nonblocking(true)?;
        let tcp6 = if v6 {
            let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 15001))?;
            listener.set_nonblocking(true)?;
            Some(listener)
        } else {
            None
        };
        let tunnel = datagram_egress.then(tun).transpose()?;
        Ok((listener, udp, tcp6, tunnel))
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Endpoint socket thread failed"))??;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let guard = rt.enter();
    let tcp6 = tcp6.map(tokio::net::TcpListener::from_std).transpose()?;
    let path = if let (Some(tunnel), Some((id, v4, v6))) = (tunnel, udp_sources) {
        // More specific bridge and local routes still win. Every route below
        // disappears with the transient device when this monitor exits.
        let mut input = format!(
            "link set hatchudp mtu 65535 up\nroute add 0.0.0.0/1 dev hatchudp src {v4}\nroute add 128.0.0.0/1 dev hatchudp src {v4}\n"
        );
        if let Some(ip) = v6 {
            input.push_str(&format!("route add 2000::/3 dev hatchudp src {ip}\n"));
        }
        batch(&endpoint(id), &input)?;
        // SAFETY: this descriptor is nonblocking and owned by AsyncFd until dropped.
        Some((unsafe { AsyncFd::register(tunnel) }?, v4, v6))
    } else {
        None
    };
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let udp = AsyncUdp::from_std(udp)?;
    drop(guard);
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = std::thread::spawn(move || {
        rt.block_on(async {
            tokio::spawn(tcp(listener, false));
            if let Some(listener) = tcp6 {
                tokio::spawn(tcp(listener, true));
            }
            if let Some((fd, v4, v6)) = path {
                tokio::spawn(datagrams(fd, v4, v6));
            }
            tokio::spawn(dns(udp, resolver));
            let _ = rx.await;
        })
    });
    Ok(Proxy(stop, task))
}
// Only the endpoint thread can create this nonpersistent TUN. Never forward
// IP packets on the host: terminate each flow in a bounded, connected socket.
fn tun() -> Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/net/tun")
        .context("UDP egress needs /dev/net/tun")?;
    // SAFETY: an all-zero ifreq has a NUL-terminated name and zero flags.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in req.ifr_name.iter_mut().zip(b"hatchudp") {
        *to = *from as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI | libc::IFF_TUN_EXCL) as i16;
    // SAFETY: the ioctl borrows a writable ifreq for the duration of the call.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &mut req) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct Flow {
    local: SocketAddr,
    remote: SocketAddr,
}

fn parse(packet: &[u8], v4: Ipv4Addr, v6: Option<Ipv6Addr>) -> Option<(Flow, &[u8])> {
    let (src, dst, len): (IpAddr, IpAddr, usize) = match packet.first()? {
        0x45 if packet.len() >= 28
            && packet[9] == 17
            && packet[6] & 0x3f == 0
            && packet[7] == 0
            && usize::from(u16::from_be_bytes([packet[2], packet[3]])) == packet.len() =>
        {
            let dest = Ipv4Addr::from(<[u8; 4]>::try_from(&packet[16..20]).ok()?);
            if packet[12..16] != v4.octets() || !permitted(dest) {
                return None;
            }
            (v4.into(), dest.into(), 20)
        }
        0x60..=0x6f
            if packet.len() >= 48
                && packet[6] == 17
                && usize::from(u16::from_be_bytes([packet[4], packet[5]])) + 40 == packet.len() =>
        {
            let dest = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).ok()?);
            if packet[8..24] != v6?.octets() || !public6(dest) {
                return None;
            }
            (v6?.into(), dest.into(), 40)
        }
        _ => return None,
    };
    let udp = &packet[len..];
    let from = u16::from_be_bytes([udp[0], udp[1]]);
    let to = u16::from_be_bytes([udp[2], udp[3]]);
    if from == 0 || to == 0 || usize::from(u16::from_be_bytes([udp[4], udp[5]])) != udp.len() {
        return None;
    }
    Some((
        Flow {
            local: SocketAddr::new(src, from),
            remote: SocketAddr::new(dst, to),
        },
        &udp[8..],
    ))
}

fn checksum(data: &[u8], mut sum: u32) -> [u8; 2] {
    for pair in data.chunks(2) {
        sum += u32::from(u16::from_be_bytes([
            pair[0],
            pair.get(1).copied().unwrap_or(0),
        ]));
    }
    while sum > 65535 {
        sum = (sum & 65535) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

// Synthesize replies only inside the originating endpoint. The kernel
// accepts packets from the exact remote peer on a connected UDP socket.
fn response(flow: Flow, data: &[u8]) -> Option<Vec<u8>> {
    let len = if flow.local.is_ipv4() { 20 } else { 40 };
    let size = u16::try_from(data.len() + len + 8).ok()?;
    let udp_size = size - len as u16;
    let mut out = vec![0; usize::from(size)];
    let pseudo = match (flow.remote.ip(), flow.local.ip()) {
        (IpAddr::V4(from), IpAddr::V4(to)) => {
            out[0] = 0x45;
            out[2..4].copy_from_slice(&size.to_be_bytes());
            out[8] = 64;
            out[9] = 17;
            out[12..16].copy_from_slice(&from.octets());
            out[16..20].copy_from_slice(&to.octets());
            let c = checksum(&out[..20], 0);
            out[10..12].copy_from_slice(&c);
            12
        }
        (IpAddr::V6(from), IpAddr::V6(to)) => {
            out[0] = 0x60;
            out[4..6].copy_from_slice(&udp_size.to_be_bytes());
            out[6] = 17;
            out[7] = 64;
            out[8..24].copy_from_slice(&from.octets());
            out[24..40].copy_from_slice(&to.octets());
            8
        }
        _ => return None,
    };
    out[len..len + 2].copy_from_slice(&flow.remote.port().to_be_bytes());
    out[len + 2..len + 4].copy_from_slice(&flow.local.port().to_be_bytes());
    out[len + 4..len + 6].copy_from_slice(&udp_size.to_be_bytes());
    out[len + 8..].copy_from_slice(data);
    let c = checksum(&out[pseudo..], 17 + u32::from(udp_size));
    out[len + 6..len + 8].copy_from_slice(if c == [0, 0] { &[255, 255] } else { &c });
    Some(out)
}

async fn datagrams(fd: AsyncFd<File>, v4: Ipv4Addr, v6: Option<Ipv6Addr>) {
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::mpsc;
    let fd = Arc::new(fd);
    let mut flows: HashMap<Flow, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut buf = vec![0; 65535];
    loop {
        let Ok(n) = fd
            .async_io(Interest::READABLE, |mut f| f.read(&mut buf))
            .await
        else {
            return;
        };
        if n == 0 {
            return;
        }
        let Some((flow, payload)) = parse(&buf[..n], v4, v6) else {
            continue;
        };
        if let Some(tx) = flows.get(&flow)
            && !tx.is_closed()
        {
            let _ = tx.try_send(payload.to_vec());
            continue;
        }
        flows.retain(|_, s| !s.is_closed());
        if flows.len() >= 64 {
            continue;
        }
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        let _ = tx.try_send(payload.to_vec());
        flows.insert(flow, tx);
        let fd = fd.clone();
        tokio::spawn(async move {
            let bind = if flow.remote.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let sock = AsyncUdp::bind(bind).await?;
            sock.connect(flow.remote).await?;
            let mut buf = vec![0; 65535];
            loop {
                tokio::select! {
                    _=tokio::time::sleep(Duration::from_secs(30))=>break,
                    msg=rx.recv()=>{
                        let Some(bytes)=msg else{break;};
                        sock.send(&bytes).await?;
                    }
                    res=sock.recv(&mut buf)=>{
                        if let Some(bytes)=response(flow,&buf[..res?]){
                            fd.async_io(Interest::WRITABLE, |mut f|f.write(&bytes)).await?;
                        }
                    }
                }
            }
            Ok::<(), io::Error>(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn datagram_roundtrip() {
        let v4 = Ipv4Addr::new(10, 89, 1, 2);
        let v6 = "fd89:6861:7463:1::2".parse::<Ipv6Addr>().unwrap();
        for (source, dest, offset) in [
            ("10.89.1.2:1234", "8.8.8.8:53", 12),
            ("[fd89:6861:7463:1::2]:1234", "[2606:4700:4700::1111]:53", 8),
        ] {
            let f = Flow {
                local: source.parse().unwrap(),
                remote: dest.parse().unwrap(),
            };
            let mut pkt = response(
                Flow {
                    remote: f.local,
                    local: f.remote,
                },
                b"hello",
            )
            .unwrap();
            assert_eq!(parse(&pkt, v4, Some(v6)), Some((f, b"hello".as_slice())));
            assert_eq!(checksum(&pkt[offset..], 17 + 13), [0, 0]);
            assert_eq!(parse(&pkt[..pkt.len() - 1], v4, Some(v6)), None);
            pkt[offset] = 1;
            assert_eq!(parse(&pkt, v4, Some(v6)), None);
        }
    }
    #[test]
    fn ipv6_public_only() {
        for ip in [
            "::1",
            "::",
            "::ffff:1.1.1.1",
            "fd00::1",
            "ff02::1",
            "64:ff9b::1",
            "fe80::1",
            "2002::1",
            "2001:db8::1",
            "2001::1",
            "3fff::1",
        ] {
            assert!(!public6(ip.parse().unwrap()));
        }
        assert!(public6("2606:4700:4700::1111".parse().unwrap()));
    }
    #[test]
    fn public_only() {
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "172.17.0.1",
            "100.64.0.1",
            "192.168.1.1",
            "10.1.1.1",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(!permitted(ip.parse().unwrap()))
        }
        assert!(permitted(Ipv4Addr::new(1, 1, 1, 1)));
    }
}

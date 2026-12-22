//! Sockets are bound inside the endpoint. Only the relay opens host sockets.
//! No interface, NAT rule or forwarding sysctl is installed on the host.
use super::*;
use std::net::{SocketAddrV4, UdpSocket};
use tokio::net::{TcpStream, UdpSocket as AsyncUdp};
use tokio::time::timeout;

pub fn setup(ns: &str) -> Result<()> {
    ip(&["-n", ns, "route", "add", "default", "dev", "lo"])?;
    for tail in [
        &["-d", "127.0.0.0/8", "-j", "RETURN"][..],
        &["-d", "10.90.0.0/24", "-j", "RETURN"],
        &["-d", "10.89.0.0/24", "-j", "RETURN"],
        &["-p", "tcp", "-j", "REDIRECT", "--to-ports", "15001"],
    ] {
        check(
            Command::new("/usr/sbin/ip")
                .args([
                    "netns",
                    "exec",
                    ns,
                    "/usr/sbin/iptables",
                    "-w",
                    "3",
                    "-t",
                    "nat",
                    "-A",
                    "OUTPUT",
                ])
                .args(tail),
        )?;
    }
    Ok(())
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
async fn tcp(listener: tokio::net::TcpListener) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok((mut client, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Some(dst) = original(&client) else {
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
    let file = File::open(net_path(&endpoint(id)))?;
    let (listener, udp) = std::thread::spawn(move || -> Result<_> {
        // SAFETY: only this temporary thread switches namespaces, using an owned descriptor.
        if unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 15001))?;
        let udp = UdpSocket::bind(("127.0.0.11", 53))?;
        listener.set_nonblocking(true)?;
        udp.set_nonblocking(true)?;
        Ok((listener, udp))
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Endpoint socket thread failed"))??;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let guard = rt.enter();
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let udp = AsyncUdp::from_std(udp)?;
    drop(guard);
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = std::thread::spawn(move || {
        rt.block_on(async {
            tokio::spawn(tcp(listener));
            tokio::spawn(dns(udp, resolver));
            let _ = rx.await;
        })
    });
    Ok(Some(Proxy(stop, task)))
}
#[cfg(test)]
mod tests {
    use super::*;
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

use anyhow::{Result, ensure};
use std::sync::Arc;
use std::{io, ptr};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::Semaphore;
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    },
};

pub(super) fn descriptor() -> Result<Vec<u16>> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // Use the process token directly, avoiding a whoami.exe subprocess.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut len = 0;
        let mut buf = [0usize; 128];
        let success = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if success == 0 {
            return Err(error.into());
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut raw = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut raw) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut n = 0;
        while *raw.add(n) != 0 {
            n += 1;
        }
        let sid = String::from_utf16(std::slice::from_raw_parts(raw, n));
        LocalFree(raw.cast());
        let sid = sid?;
        ensure!(sid.starts_with("S-1-"), "Invalid Windows SID");
        Ok(format!("D:P(A;;GA;;;{sid})\0").encode_utf16().collect())
    }
}
pub(super) fn listen(name: &str, first: bool, acl: &[u16]) -> io::Result<NamedPipeServer> {
    let mut sd = ptr::null_mut();
    // The OS copies the user-only ACL during CreateNamedPipe. The SDDL buffer
    // is NUL-terminated and the resulting descriptor must be freed with LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut sd,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let server = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, ptr::from_mut(&mut attrs).cast());
        LocalFree(sd);
        server
    }
}

#[derive(Clone, Copy)]
pub enum Endpoint {
    Core,
    #[cfg(feature = "docker-compat")]
    Docker,
}

impl Endpoint {
    fn name(self, distro: &str) -> String {
        match self {
            Self::Core if distro.eq_ignore_ascii_case("Ubuntu") => "hatch-core-api".into(),
            Self::Core => format!("hatch-core-api-{distro}"),
            #[cfg(feature = "docker-compat")]
            Self::Docker => "hatch-ubuntu".into(),
        }
    }
    async fn dial(self) -> Result<tokio::process::Child> {
        // CreateProcess can stall the single-threaded port and API reactor,
        // especially during WSL startup or while replenishing a spare.
        tokio::task::spawn_blocking(move || self.spawn_relay()).await?
    }

    fn spawn_relay(self) -> Result<tokio::process::Child> {
        match self {
            Self::Core => {
                use std::process::Stdio;
                Ok(super::linux()
                    .args([
                        "--cd",
                        "/",
                        "--exec",
                        &super::LINUX,
                        "--core-only",
                        "core",
                        "api",
                        "dial-stdio",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()?)
            }
            #[cfg(feature = "docker-compat")]
            Self::Docker => super::compat::dial(),
        }
    }
}

async fn transfer(
    client: NamedPipeServer,
    mut source: impl tokio::io::AsyncRead + Unpin,
    mut sink: impl tokio::io::AsyncWrite + Unpin,
) -> Result<()> {
    let (mut reader, mut writer) = tokio::io::split(client);
    // Named pipes have no TCP-style half-close. Do not wait for client EOF
    // after the HTTP server closed its side. Never replay a request.
    tokio::select! {
        rc=tokio::io::copy(&mut source,&mut writer)=>{rc?;},
        rc=tokio::io::copy(&mut reader,&mut sink)=>{rc?;},
    }
    Ok(())
}

// Keep a single unused Core relay ready during short bursts of CLI connections.
// Never reuse a stream that carried client data or retry a submitted request.
type SpareRequest = tokio::sync::oneshot::Sender<tokio::process::Child>;
type Spare = tokio::sync::oneshot::Receiver<tokio::process::Child>;
#[derive(Default)]
struct Standby(Option<tokio::sync::oneshot::Sender<SpareRequest>>);

impl Standby {
    fn take_and_refill(&mut self, endpoint: Endpoint) -> Option<Spare> {
        if !matches!(endpoint, Endpoint::Core) {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let previous = self.0.replace(tx);
        tokio::spawn(async move {
            // Child::wait closes stdin even when a competing select branch wins.
            // Leave both pipes untouched until handoff and check liveness there.
            if let Ok(child) = endpoint.dial().await {
                tokio::select! {
                    Ok(reply) = rx => { let _ = reply.send(child); }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
                }
            }
        });
        let (request, ready) = tokio::sync::oneshot::channel();
        previous?.send(request).ok()?;
        Some(ready)
    }
}

async fn relay(client: NamedPipeServer, endpoint: Endpoint, spare: Option<Spare>) -> Result<()> {
    let start = std::env::var_os("HATCH_TRACE_NETWORK").map(|_| std::time::Instant::now());
    let ready = match spare {
        Some(rx) => rx.await.ok(),
        None => None,
    };
    let (mut child, reused) = match ready {
        Some(mut proc) => {
            if proc.try_wait()?.is_some() {
                (endpoint.dial().await?, false)
            } else {
                (proc, true)
            }
        }
        None => (endpoint.dial().await?, false),
    };
    if let Some(start) = start {
        eprintln!(
            "network pipe_child_handoff_us={} spare={reused}",
            start.elapsed().as_micros()
        );
    }
    let source = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Missing relay stdout"))?;
    let sink = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Missing relay stdin"))?;
    // Closing the client always drops this connection's WSL relay. The
    // private Linux API service and other connections keep running.
    transfer(client, source, sink).await
}

pub async fn serve(endpoint: Endpoint) -> Result<()> {
    let name = endpoint.name(&super::DISTRO);
    let path = format!(r"\\.\pipe\{name}");
    let acl = descriptor()?;
    let mut listener = listen(&path, true, &acl)?;
    if matches!(endpoint, Endpoint::Core) {
        tokio::spawn(super::ports::run());
    }
    let mut standby = Standby::default();
    let slots = Arc::new(Semaphore::new(32));
    println!("npipe:////./pipe/{name} | Press Ctrl+C to stop");
    loop {
        let permit = tokio::select! {
            result=tokio::signal::ctrl_c()=>{result?;return Ok(())},
            permit=slots.clone().acquire_owned()=>permit?,
        };
        tokio::select! {
            result=tokio::signal::ctrl_c()=>{result?;return Ok(())},
            result=listener.connect()=>result?,
        }
        let client = std::mem::replace(&mut listener, listen(&path, false, &acl)?);
        let spare = standby.take_and_refill(endpoint);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = relay(client, endpoint, spare).await {
                eprintln!("Pipe: {err}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    #[test]
    fn core_and_compatibility_are_distinct() {
        assert_eq!(Endpoint::Core.name("ubuntu"), "hatch-core-api");
        assert_eq!(Endpoint::Core.name("Hatch"), "hatch-core-api-Hatch");
        #[cfg(feature = "docker-compat")]
        assert_eq!(Endpoint::Docker.name("Hatch"), "hatch-ubuntu");
    }

    #[tokio::test]
    async fn user_pipe_carries_multiple_exact_requests_and_large_responses() -> Result<()> {
        let name = format!(r"\\.\pipe\hatch-core-test-{}", std::process::id());
        let acl = descriptor()?;
        let server = listen(&name, true, &acl)?;
        assert!(listen(&name, true, &acl).is_err());
        let mut client = ClientOptions::new()
            .security_qos_flags(0x00100000)
            .open(&name)?;
        server.connect().await?;
        let (bridge, mut upstream) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(bridge);
        let relay = tokio::spawn(transfer(server, reader, writer));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for request in [
                "GET /_ping HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "GET /v1/containers HTTP/1.1\r\nHost: localhost\r\n\r\n",
            ] {
                client.write_all(request.as_bytes()).await?;
                let mut received = vec![0; request.len()];
                upstream.read_exact(&mut received).await?;
                assert_eq!(received, request.as_bytes());
                let mut bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 131072\r\n\r\n".to_vec();
                bytes.extend((0..131072).map(|i| i as u8));
                let mut reply = vec![0; bytes.len()];
                tokio::try_join!(upstream.write_all(&bytes), client.read_exact(&mut reply))?;
                assert_eq!(reply, bytes);
            }
            upstream.shutdown().await?;
            relay.await??;
            Ok::<(), anyhow::Error>(())
        })
        .await?
    }
}

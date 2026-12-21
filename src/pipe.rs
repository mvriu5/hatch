use anyhow::{Result, ensure};
use std::{io, process::Command, ptr, sync::Arc};
use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    sync::Semaphore,
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    },
};

const NAME: &str = r"\\.\pipe\hatch-ubuntu";

pub(super) fn descriptor() -> Result<Vec<u16>> {
    let out = Command::new(r"C:\Windows\System32\whoami.exe")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    let csv = String::from_utf8_lossy(&out.stdout);
    let sid = csv
        .trim()
        .rsplit(',')
        .next()
        .unwrap_or("")
        .trim_matches('"');
    ensure!(
        out.status.success()
            && sid.starts_with("S-1-")
            && sid[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-'),
        "Windows-SMissing ID"
    );
    Ok(format!("D:P(A;;GA;;;{sid})\0").encode_utf16().collect())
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

async fn relay(client: NamedPipeServer) -> Result<()> {
    let mut child = super::dial()?;
    let (mut reader, mut writer) = tokio::io::split(client);
    let mut source = child.stdout.take().unwrap();
    let mut sink = child.stdin.take().unwrap();
    // Named pipes have no TCP-style half-close. In particular, exec clients
    // wait for EOF from the daemon before they close their own input.
    tokio::select! {
        rc=tokio::io::copy(&mut source,&mut writer)=>{rc?;},
        rc=tokio::io::copy(&mut reader,&mut sink)=>{rc?;},
    }
    Ok(())
}

pub async fn serve() -> Result<()> {
    let acl = descriptor()?;
    let mut listener = listen(NAME, true, &acl)?;
    let slots = Arc::new(Semaphore::new(32));
    println!("npipe:////./pipe/hatch-ubuntu | Press Ctrl+C to stop");
    loop {
        tokio::select! {
        result=tokio::signal::ctrl_c()=>{result?;return Ok(())},
        result=listener.connect()=>result?,
        }
        let client = std::mem::replace(&mut listener, listen(NAME, false, &acl)?);
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(err) = relay(client).await {
                    eprintln!("Pipe: {err}");
                }
            });
        }
    }
}

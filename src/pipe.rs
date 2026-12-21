use anyhow::{Result, ensure};
use std::{io, ptr, sync::Arc};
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

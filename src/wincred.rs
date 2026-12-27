//! Optional Windows-only registry login. The secret crosses WSL only over a
//! private stdin pipe for one explicit fully qualified pull.
use super::*;
use std::{collections::BTreeMap, io::Read, ptr};
use tokio::io::AsyncWriteExt;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};

pub fn handles(args: &[String]) -> bool {
    matches!(args,[op,verb,..] if op=="auth" && matches!(verb.as_str(),"save"|"forget") || op=="pull" && verb=="--wincred")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn target(registry: &str) -> Result<Vec<u16>> {
    let host = if let Some((host, port)) = registry.split_once(':') {
        ensure!(
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|v| v != 0),
            "Invalid registry port"
        );
        host
    } else {
        registry
    };
    ensure!(
        host.len() <= 253
            && (host.contains('.') || host == "localhost")
            && host.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            }),
        "Use a lowercase registry hostname, optionally followed by :PORT"
    );
    Ok(wide(&format!("Hatch:registry:{registry}")))
}

fn encode(registry: &str, user: &str, input: impl Read) -> Result<Vec<u8>> {
    ensure!(
        !user.is_empty()
            && !user.contains(':')
            && user.len() <= 256
            && !user.chars().any(char::is_control),
        "Invalid username"
    );
    let mut input = input.take(u64::from(CRED_MAX_CREDENTIAL_BLOB_SIZE) + 1);
    let mut password = String::new();
    input
        .read_to_string(&mut password)
        .context("Expected UTF-8 password on stdin")?;
    ensure!(
        password.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        "Password exceeds Windows credential limit"
    );
    let password = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .unwrap_or(&password);
    ensure!(
        !password.is_empty() && !password.contains(['\0', '\r', '\n']),
        "Expected one password line on stdin"
    );
    let bytes = serde_json::to_vec(&BTreeMap::from([
        ("registry", registry),
        ("username", user),
        ("password", password),
    ]))?;
    ensure!(
        bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        "Credential exceeds Windows credential limit"
    );
    Ok(bytes)
}

fn save(registry: &str, user: &str) -> Result<()> {
    let mut name = target(registry)?;
    ensure!(
        !std::io::IsTerminal::is_terminal(&std::io::stdin()),
        "Pipe the password on stdin to avoid terminal echo"
    );
    let mut data = encode(registry, user, std::io::stdin().lock())?;
    let mut username = wide(user);
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: name.as_mut_ptr(),
        CredentialBlobSize: data.len() as u32,
        CredentialBlob: data.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: username.as_mut_ptr(),
        ..Default::default()
    };
    // All three buffers outlive the synchronous call. Only this user's
    // generic credential for the exact Hatch target is updated.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(std::io::Error::last_os_error()).context("Could not save Windows credential");
    }
    Ok(())
}

fn fetch(registry: &str) -> Result<Vec<u8>> {
    let name = target(registry)?;
    let mut credential = ptr::null_mut();
    // CredReadW returns one allocation including its blob. Copy the data
    // before releasing it, and never hold a raw OS pointer across an await.
    let data = unsafe {
        if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) == 0 {
            return Err(std::io::Error::last_os_error()).context("Windows credential unavailable. Use hatch auth save REGISTRY USER --password-stdin");
        }
        let item = &*credential;
        let bytes = if item.CredentialBlob.is_null()
            || item.CredentialBlobSize > CRED_MAX_CREDENTIAL_BLOB_SIZE
        {
            Vec::new()
        } else {
            std::slice::from_raw_parts(item.CredentialBlob, item.CredentialBlobSize as usize)
                .to_vec()
        };
        CredFree(credential.cast());
        bytes
    };
    ensure!(!data.is_empty(), "Invalid Windows credential");
    Ok(data)
}

async fn pull(image: &str) -> Result<()> {
    let (registry, repo) = image.split_once('/').context("Expected REGISTRY/IMAGE")?;
    ensure!(!repo.is_empty(), "Expected REGISTRY/IMAGE");
    let mut data = fetch(registry)?;
    data.push(b'\n');
    let mut child = core_worker()
        .args(["core", "pull", "--wincred", image])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .context("Missing worker input")?
        .write_all(&data)
        .await?;
    let code = child.wait().await?;
    ensure!(code.success(), "Authenticated pull failed ({code})");
    Ok(())
}

pub async fn run(args: &[String]) -> Result<()> {
    match args {
        [op, verb, registry, user, flag]
            if op == "auth" && verb == "save" && flag == "--password-stdin" =>
        {
            save(registry, user)
        }
        [op, verb, registry] if op == "auth" && verb == "forget" => {
            let name = target(registry)?;
            // The target is NUL-terminated and remains live for this call.
            if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
                return Err(std::io::Error::last_os_error())
                    .context("Could not forget Windows credential");
            }
            Ok(())
        }
        [op, flag, image] if op == "pull" && flag == "--wincred" => pull(image).await,
        _ => bail!(
            "Expected auth save REGISTRY USER --password-stdin | auth forget REGISTRY | pull --wincred REGISTRY/IMAGE"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_scope() {
        for host in ["ghcr.io", "localhost:5000", "registry.local:443"] {
            assert!(target(host).is_ok());
        }
        for bad in [
            "",
            "busybox",
            "a/b.com",
            "example.org@other.example",
            "x.io:0",
            "a..b",
            "a.b\0",
            "https://ghcr.io",
        ] {
            assert!(target(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn private_wire_format() {
        let bytes = encode("ghcr.io", "dev", b" example \r\n".as_slice()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"registry":"ghcr.io","username":"dev","password":" example "})
        );
        for bad in ["", "a\nb", "a\0b", &"x".repeat(2561)] {
            assert!(encode("ghcr.io", "dev", bad.as_bytes()).is_err());
        }
    }
}

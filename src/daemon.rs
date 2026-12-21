use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::sync::{Mutex, Semaphore};
const NAME: &str = r"\\.\pipe\wsl-inventory-v1";
const LIMIT: usize = 16 * 1024 * 1024;

fn port(p: &Value) -> String {
    let inner = p["PrivatePort"].as_u64().unwrap_or_default();
    let proto = p["Type"].as_str().unwrap_or("tcp");
    let Some(public) = p["PublicPort"].as_u64() else {
        return format!("{inner}/{proto}");
    };
    let ip = p["IP"].as_str().unwrap_or("");
    let prefix = if ip.contains(':') {
        format!("[{ip}]:")
    } else if ip.is_empty() {
        String::new()
    } else {
        format!("{ip}:")
    };
    format!("{prefix}{public}->{inner}/{proto}")
}

fn row(c: &Value) -> Result<Value> {
    let data = |key: &str| c[key].as_str().unwrap_or("");
    let label = |key: &str| c["Labels"][key].as_str().unwrap_or("");
    let ports = c["Ports"]
        .as_array()
        .into_iter()
        .flatten()
        .map(port)
        .collect::<Vec<_>>()
        .join(", ");
    let name = c["Names"][0]
        .as_str()
        .context("Missing container name")?
        .trim_start_matches('/');
    Ok(
        json!({"ID":id(c)?,"Names":name,"Status":data("Status"),"State":data("State"),
    "Image":data("Image"),"Ports":ports,"Project":label("com.docker.compose.project"),
    "Folder":label("com.docker.compose.project.working_dir"),"Service":label("com.docker.compose.service")}),
    )
}

struct Session {
    docker: Engine,
    runtime: runtime::Runtime,
}
impl Session {
    async fn open() -> Result<Self> {
        let ((docker, _), mut runtime) =
            tokio::try_join!(Engine::connect(), runtime::Runtime::connect())?;
        runtime.ids().await?;
        Ok(Self { docker, runtime })
    }
    async fn request(&mut self, cmd: &str) -> Result<Value> {
        match cmd {
            "inventory" => {
                let raw = self
                    .docker
                    .request("GET", "/containers/json?all=1", Value::Null)
                    .await?;
                let items = raw
                    .as_array()
                    .context("Missing container list")?
                    .iter()
                    .map(row)
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"version":1,"source":"Ubuntu","items":items}))
            }
            "running" => Ok(json!({"ids":self.runtime.ids().await?})),
            _ => {
                let key = cmd.strip_prefix("start ").context("Unknown command")?;
                ensure!(
                    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Expected a full container ID"
                );
                self.docker.action("start", key).await?;
                Ok(json!({"started":key}))
            }
        }
    }
}

async fn process(
    mut pipe: NamedPipeServer,
    session: Arc<Mutex<Option<Session>>>,
    stop: tokio::sync::mpsc::Sender<()>,
) -> Result<()> {
    let mut buf = Vec::new();
    loop {
        let byte = pipe.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        ensure!(buf.len() < 96, "Request too long");
        buf.push(byte);
    }
    let cmd = std::str::from_utf8(&buf)?;
    let result = if cmd == "shutdown" {
        json!({"stopped":true})
    } else {
        let mut guard = session.lock().await;
        // Never replay a write after a lost response. Reconnect on next request.
        let mut active = match guard.take() {
            Some(s) => s,
            None => Session::open().await?,
        };
        match active.request(cmd).await {
            Ok(value) => {
                *guard = Some(active);
                value
            }
            Err(e) => json!({"error":e.to_string()}),
        }
    };
    let raw = serde_json::to_vec(&result)?;
    ensure!(raw.len() <= LIMIT, "Response too large");
    pipe.write_u32_le(raw.len() as u32).await?;
    pipe.write_all(&raw).await?;
    // Wait for the client to consume the reply before dropping the pipe.
    let _ = timeout(Duration::from_secs(2), pipe.read_u8()).await;
    if cmd == "shutdown" {
        let _ = stop.send(()).await;
    }
    Ok(())
}

pub async fn serve() -> Result<()> {
    let acl = pipe::descriptor()?;
    let mut listener = pipe::listen(NAME, true, &acl)?;
    let shared = Arc::new(Mutex::new(Some(
        timeout(Duration::from_secs(40), Session::open()).await??,
    )));
    let slots = Arc::new(Semaphore::new(12));
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    loop {
        tokio::select! {
            _=rx.recv()=>return Ok(()),
            _=tokio::signal::ctrl_c()=>return Ok(()),
            result=listener.connect()=>result?,
        }
        let stream = std::mem::replace(&mut listener, pipe::listen(NAME, false, &acl)?);
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let state = shared.clone();
            let notify = tx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = timeout(Duration::from_secs(35), process(stream, state, notify)).await;
            });
        }
    }
}
pub async fn client(args: &[String]) -> Result<()> {
    let cmd = args.join(" ");
    ensure!(!cmd.contains(['\r', '\n']), "Invalid command");
    let mut stream = ClientOptions::new()
        .security_qos_flags(0x00100000)
        .open(NAME)?;
    let response = timeout(Duration::from_secs(40), async {
        stream.write_all(format!("{cmd}\n").as_bytes()).await?;
        let len = stream.read_u32_le().await? as usize;
        ensure!(len <= LIMIT, "Invalid response");
        let mut data = vec![0; len];
        stream.read_exact(&mut data).await?;
        Ok::<Value, anyhow::Error>(serde_json::from_slice(&data)?)
    })
    .await??;
    if let Some(e) = response["error"].as_str() {
        bail!("{e}")
    }
    if cmd == "running" {
        for key in response["ids"].as_array().context("Missing IDs")? {
            println!("{}", key.as_str().context("Missing ID")?);
        }
    } else {
        println!("{response}")
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn minimal_inventory() {
        let item=row(&json!({"Id":"a".repeat(64),"Names":["/web"],"Command":"private","Labels":{"secret":"x","com.docker.compose.project":"demo"},"Ports":[{"IP":"::","PublicPort":9000,"PrivatePort":80,"Type":"tcp"}]})).unwrap();
        assert_eq!(item["Names"], "web");
        assert_eq!(item["Project"], "demo");
        assert_eq!(item["Ports"], "[::]:9000->80/tcp");
        assert!(item.get("Labels").is_none() && item.get("Command").is_none());
        assert!(row(&json!({})).is_err());
    }
}

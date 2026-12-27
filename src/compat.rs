use super::*;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use identity::id;
use tokio::{io, time::sleep};
const LABEL: &str = "io.mvriu5.hatch.managed";
const API: &str = "/v1.44";

fn managed(labels: &Value) -> bool {
    // Keep containers created by the original Diffy preview accessible.
    labels[LABEL] == "1" || labels["io.rust-engine.managed"] == "1"
}

pub(crate) fn dial() -> Result<Child> {
    Ok(Command::new(r"C:\Windows\System32\wsl.exe")
        .args([
            "-d",
            DISTRO.as_str(),
            "--cd",
            "~",
            "--exec",
            "/usr/bin/docker",
            "--host",
            "unix:///var/run/docker.sock",
            "system",
            "dial-stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?)
}

struct Engine {
    tx: http1::SendRequest<Full<Bytes>>,
    _worker: Child,
}

impl Engine {
    async fn open() -> Result<Self> {
        let mut worker = dial()?;
        let io = io::join(worker.stdout.take().unwrap(), worker.stdin.take().unwrap());
        let (tx, conn) = http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self {
            tx,
            _worker: worker,
        })
    }
    async fn request(&mut self, method: &str, path: &str, body: Value) -> Result<Value> {
        let bytes = if body.is_null() {
            vec![]
        } else {
            serde_json::to_vec(&body)?
        };
        let req = Request::builder()
            .method(method)
            .uri(format!("{API}{path}"))
            .header("Host", "localhost")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(bytes)))?;
        timeout(Duration::from_secs(30), async {
            let response = self.tx.send_request(req).await?;
            let status = response.status();
            let bytes = Limited::new(response.into_body(), 16 * 1024 * 1024)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_bytes();
            ensure!(
                status.is_success(),
                "{status} {}",
                String::from_utf8_lossy(&bytes)
            );
            if bytes.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(serde_json::from_slice(&bytes)?)
            }
        })
        .await?
    }
    async fn connect() -> Result<(Self, Value)> {
        let start = Instant::now();
        loop {
            let attempt = async {
                let mut e = Self::open().await?;
                let info = e.request("GET", "/info", Value::Null).await?;
                Ok::<_, anyhow::Error>((e, info))
            }
            .await;
            match attempt {
                Ok((e, i)) => {
                    verify(&i)?;
                    return Ok((e, i));
                }
                Err(err) if start.elapsed() >= Duration::from_secs(12) => {
                    return Err(err.context("Cannot reach Docker in WSL"));
                }
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        }
    }
    async fn owned(&mut self, name: &str) -> Result<String> {
        validate(name)?;
        let obj = self
            .request("GET", &format!("/containers/{name}/json"), Value::Null)
            .await?;
        ensure!(
            managed(&obj["Config"]["Labels"]),
            "This container is not managed by Hatch"
        );
        id(&obj)
    }
    async fn action(&mut self, op: &str, name: &str) -> Result<()> {
        let key = self.owned(name).await?;
        let path = format!("/containers/{key}");
        match op {
            "rm" => {
                self.request("DELETE", &path, Value::Null).await?;
            }
            "start" | "stop" => {
                self.request("POST", &format!("{path}/{op}"), Value::Null)
                    .await?;
            }
            _ => bail!("Unknown action"),
        }
        println!("{op} {key}");
        Ok(())
    }
    async fn run(&mut self, args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "run NAME IMAGE [COMMAND ...]");
        let name = &args[0];
        validate(name)?;
        let mut config = json!({"Image":args[1],"Labels":{(LABEL):"1"},"HostConfig":{"NetworkMode":"none","ReadonlyRootfs":true,"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges=true"]}});
        if args.len() > 2 {
            config["Cmd"] = json!(&args[2..]);
        }
        let created = self
            .request("POST", &format!("/containers/create?name={name}"), config)
            .await?;
        let key = id(&created)?;
        println!("created {key}");
        self.request("POST", &format!("/containers/{key}/start"), Value::Null)
            .await
            .context(
                "Start failed. Check hatch docker managed ps and remove the stopped container with hatch docker managed rm NAME.",
            )?;
        println!("started {name}");
        Ok(())
    }
}
fn validate(s: &str) -> Result<()> {
    ensure!(
        (2..=100).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "Invalid container name"
    );
    Ok(())
}
fn verify(v: &Value) -> Result<()> {
    ensure!(
        v["OSType"] == "linux"
            && v["ID"].as_str().is_some_and(|s| !s.is_empty())
            && v["Name"] != "docker-desktop"
            && !v["OperatingSystem"]
                .as_str()
                .unwrap_or("")
                .contains("Docker Desktop"),
        "Expected a standalone Linux backend"
    );
    Ok(())
}
pub async fn managed_command(args: &[String]) -> Result<()> {
    let op = args.first().map(String::as_str).unwrap_or_default();
    match (op, args.len()) {
        ("status" | "ps", 1) | ("start" | "stop" | "rm", 2) | ("run", 3..) => {}
        _ => bail!(
            "Expected docker managed status | ps | start NAME | stop NAME | rm NAME | run NAME IMAGE [COMMAND ...]"
        ),
    }
    let start = Instant::now();
    let (mut e, i) = Engine::connect().await?;
    match op {
        "status" => println!(
            "WSL | Docker {} | {} | {} running | {} ms",
            i["ServerVersion"],
            i["ID"],
            i["ContainersRunning"],
            start.elapsed().as_millis()
        ),

        "ps" => {
            let all = e
                .request("GET", "/containers/json?all=1", Value::Null)
                .await?;
            for c in all.as_array().context("Missing container list")? {
                if managed(&c["Labels"]) {
                    println!("{} {} {}", c["Names"][0], c["Image"], c["State"]);
                }
            }
        }
        "run" => e.run(&args[1..]).await?,
        _ => e.action(op, &args[1]).await?,
    }
    Ok(())
}
pub async fn bench() -> Result<()> {
    let (mut docker, _) = Engine::connect().await?;
    println!("round,docker_us,hatch_us,docker_count,hatch_count");
    for i in 0..=51 {
        let mut results = [(Vec::new(), 0), (Vec::new(), 0)];
        for index in [i % 2, 1 - i % 2] {
            let begin = Instant::now();
            let mut ids: Vec<String> = if index == 0 {
                docker
                    .request("GET", "/containers/json", Value::Null)
                    .await?
                    .as_array()
                    .context("Missing Docker container list")?
                    .iter()
                    .filter(|v| v["State"] == "running")
                    .map(id)
                    .collect::<Result<_>>()?
            } else {
                runtime::running_ids().await?
            };
            ids.sort();
            results[index] = (ids, begin.elapsed().as_micros());
        }
        if i > 0 {
            println!(
                "{i},{},{},{},{}",
                results[0].1,
                results[1].1,
                results[0].0.len(),
                results[1].0.len()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn management_labels() {
        assert!(managed(&json!({(LABEL):"1"})));
        assert!(managed(&json!({"io.rust-engine.managed":"1"})));
        assert!(!managed(&json!({(LABEL):"0"})));
        assert!(!managed(&Value::Null));
    }
    #[test]
    fn names() {
        for s in ["", "a", "/path", "a?force=1", "../x", "a b", "-v", "%00"] {
            assert!(validate(s).is_err())
        }
        assert!(validate("rust-test.1").is_ok());
    }
    #[test]
    fn ids() {
        assert!(id(&json!({"Id":"abc"})).is_err());
        assert!(id(&json!({"Id":"a".repeat(64)})).is_ok());
    }
    #[test]
    fn backend() {
        let mut v = json!({"OSType":"linux","ID":"test","Name":"ubuntu"});
        assert!(verify(&v).is_ok());
        v["OperatingSystem"] = json!("Docker Desktop");
        assert!(verify(&v).is_err());
    }
}

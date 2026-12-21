// Fixed WSL transport. No listener, shell interpolation or socket ACL changes.
// The RPC method, namespace and protobuf payload are selected in Rust.
use super::*;
use hyper::client::conn::http2;
use hyper_util::rt::TokioExecutor;
use prost::Message;
const RELAY: &str = r#"import socket,os,select,sys
s=socket.socket(socket.AF_UNIX)
s.connect('/run/containerd/containerd.sock')
while True:
 for f in select.select([0,s],[],[])[0]:
  b=os.read(0,65536) if f==0 else s.recv(65536)
  if not b: sys.exit()
  if f==0: s.sendall(b)
  else: sys.stdout.buffer.write(b); sys.stdout.buffer.flush()
"#;

// Wire-compatible subset of containerd.services.tasks.v1.ListTasksResponse
// and containerd.v1.types.Process. Omitted fields are skipped by prost.
#[derive(Message)]
struct Tasks {
    #[prost(message, repeated, tag = "1")]
    tasks: Vec<Task>,
}
#[derive(Message)]
struct Task {
    #[prost(string, tag = "2")]
    id: String,
    #[prost(uint32, tag = "3")]
    pid: u32,
    #[prost(int32, tag = "4")]
    state: i32,
}
fn decode(data: &[u8]) -> Result<Tasks> {
    ensure!(data.len() >= 5 && data[0] == 0, "Invalid gRPC frame");
    ensure!(
        u32::from_be_bytes(data[1..5].try_into()?) as usize == data.len() - 5,
        "Invalid gRPC message length"
    );
    Ok(Tasks::decode(&data[5..])?)
}
pub(super) struct Runtime {
    _relay: Child,
    tx: http2::SendRequest<Full<Bytes>>,
}
impl Runtime {
    pub(super) async fn ids(&mut self) -> Result<Vec<String>> {
        self.list()
            .await?
            .tasks
            .into_iter()
            .filter(|t| t.state == 2)
            .map(|t| id(&json!({"Id":t.id})))
            .collect()
    }
    pub(super) async fn connect() -> Result<Self> {
        let mut child = Command::new(r"C:\Windows\System32\wsl.exe")
            .args([
                "-d",
                "Ubuntu",
                "-u",
                "root",
                "--cd",
                "/",
                "--exec",
                "/usr/bin/python3",
                "-I",
                "-S",
                "-c",
                RELAY,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stream = io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let (tx, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self { _relay: child, tx })
    }
    async fn list(&mut self) -> Result<Tasks> {
        let req = Request::post("http://localhost/containerd.services.tasks.v1.Tasks/List")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("containerd-namespace", "moby")
            .body(Full::new(Bytes::from_static(&[0; 5])))?;
        let res = self.tx.send_request(req).await?;
        ensure!(
            res.status().is_success(),
            "containerd HTTP {}",
            res.status()
        );
        let (head, body) = res.into_parts();
        let collected = Limited::new(body, 8 * 1024 * 1024)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let meta = collected.trailers().unwrap_or(&head.headers);
        ensure!(
            meta.get("grpc-status").is_some_and(|v| v == "0"),
            "containerd: {:?}",
            meta.get("grpc-message")
        );
        decode(&collected.to_bytes())
    }
}
pub async fn show(running: bool, watch: bool) -> Result<()> {
    let mut runtime = Runtime::connect().await?;
    loop {
        let tasks = timeout(Duration::from_secs(15), runtime.list()).await??;
        if !running {
            println!("containerd / moby   ID   PID   STATUS");
        }
        for t in tasks.tasks {
            ensure!(!t.id.is_empty(), "Missing containerd task ID");
            if running {
                if t.state == 2 {
                    println!("{}", t.id);
                }
            } else {
                println!(
                    "{} {} {}",
                    t.id,
                    t.pid,
                    match t.state {
                        1 => "created",
                        2 => "running",
                        3 => "stopped",
                        4 => "paused",
                        5 => "pausing",
                        _ => "unknown",
                    }
                );
            }
        }
        if !watch {
            return Ok(());
        }
        tokio::select! {
          _=sleep(Duration::from_secs(2))=>{},
          result=tokio::signal::ctrl_c()=>{result?;return Ok(())}
        }
    }
}

pub async fn bench() -> Result<()> {
    let mut rt = Runtime::connect().await?;
    let (mut docker, _) = Engine::connect().await?;
    println!("round,docker_us,containerd_us,count");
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
                timeout(Duration::from_secs(10), rt.list())
                    .await??
                    .tasks
                    .into_iter()
                    .filter(|v| v.state == 2)
                    .map(|v| v.id)
                    .collect()
            };
            ids.sort();
            results[index] = (ids, begin.elapsed().as_micros());
        }
        ensure!(
            results[0].0 == results[1].0,
            "Running container IDs differ. Benchmark cancelled."
        );
        if i > 0 {
            println!(
                "{i},{},{},{}",
                results[0].1,
                results[1].1,
                results[0].0.len()
            );
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames() {
        assert!(decode(&[0; 5]).unwrap().tasks.is_empty());
        for bad in [&[0u8; 4][..], &[1, 0, 0, 0, 0], &[0, 0, 0, 0, 1]] {
            assert!(decode(bad).is_err());
        }
        let row = &decode(&[0, 0, 0, 0, 9, 10, 7, 18, 1, 97, 24, 42, 32, 2])
            .unwrap()
            .tasks[0];
        assert_eq!((&*row.id, row.pid, row.state), ("a", 42, 2));
    }
}

use super::*;
use crate::grpc::{Grpc, Tasks};
pub(super) struct Runtime {
    _relay: Child,
    tx: Grpc,
}
impl Runtime {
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
                "/opt/hatch/hatch-linux",
                "relay",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stream = io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        Ok(Self {
            _relay: child,
            tx: Grpc::connect(stream).await?,
        })
    }
    async fn list(&mut self) -> Result<Tasks> {
        self.tx.list("moby").await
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

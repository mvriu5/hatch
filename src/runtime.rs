use super::*;
struct Task {
    id: String,
    pid: u64,
    state: u64,
}
async fn list() -> Result<Vec<Task>> {
    let reply = timeout(Duration::from_secs(15), daemon::ask("tasks")).await??;
    reply["tasks"]
        .as_array()
        .context("Missing Hatch tasks")?
        .iter()
        .map(|t| {
            Ok(Task {
                id: t["id"].as_str().context("Missing task ID")?.into(),
                pid: t["pid"].as_u64().context("Missing PID")?,
                state: t["status"].as_u64().context("Missing task state")?,
            })
        })
        .collect()
}
pub async fn show(running: bool, watch: bool) -> Result<()> {
    loop {
        let tasks = list().await?;
        if !running {
            println!("Hatch Core   ID   PID   STATUS");
        }
        for t in tasks {
            ensure!(!t.id.is_empty(), "Missing Hatch task ID");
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
                list()
                    .await?
                    .into_iter()
                    .filter(|v| v.state == 2)
                    .map(|v| v.id)
                    .collect()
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

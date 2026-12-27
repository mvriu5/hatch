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
fn print_tasks(tasks: Vec<Task>) -> Result<()> {
    println!("Hatch Core   ID   PID   STATUS");
    for t in tasks {
        ensure!(identity::full_id(&t.id), "Invalid Hatch task ID");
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
    Ok(())
}
fn watched_tasks(snapshot: &Value) -> Result<Vec<Task>> {
    let mut tasks = vec![];
    for row in snapshot["items"]
        .as_array()
        .context("Missing Core inventory")?
    {
        let state = match row["State"].as_str() {
            Some("paused") => 4,
            Some("running") => 2,
            _ => continue,
        };
        tasks.push(Task {
            id: row["ID"].as_str().context("Missing ID")?.into(),
            pid: row["Pid"].as_u64().context("Missing PID")?,
            state,
        });
    }
    Ok(tasks)
}
pub async fn show(watch: bool) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    if !watch {
        return print_tasks(list().await?);
    }
    // Linux watches the catalog with inotify. Keep a separate stream so an
    // idle subscription never blocks the request/response command pipe.
    let mut process = core_worker()
        .arg("follow")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(process.stdout.take().context("Missing event stream")?).lines();
    loop {
        tokio::select! {
            next=lines.next_line()=>{
                let Some(line)=next? else {break};
                let snapshot:Value=serde_json::from_str(&line)?;
                print_tasks(watched_tasks(&snapshot)?)?;
            }
            result=tokio::signal::ctrl_c()=>{result?;return Ok(())}
        }
    }
    ensure!(process.wait().await?.success(), "Core event stream failed");
    Ok(())
}
#[test]
fn watch_reports_only_active_tasks() {
    let items = json!({"items":[{"State":"exited"},{"State":"running","ID":"a".repeat(64),"Pid":42},{"State":"paused","ID":"b".repeat(64),"Pid":43}]});
    let tasks = watched_tasks(&items).unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].pid, 42);
    assert_eq!(tasks[1].state, 4);
}
pub(super) async fn running_ids() -> Result<Vec<String>> {
    Ok(list()
        .await?
        .into_iter()
        .filter(|v| v.state == 2)
        .map(|v| v.id)
        .collect())
}
pub async fn bench() -> Result<()> {
    println!("round,hatch_us,hatch_count");
    for i in 0..=51 {
        let begin = Instant::now();
        let ids = running_ids().await?;
        if i > 0 {
            println!("{i},{},{}", begin.elapsed().as_micros(), ids.len());
        }
    }
    Ok(())
}

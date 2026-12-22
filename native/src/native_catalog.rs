//! Read the existing Hatch namespace over containerd's read-only list RPCs.
//! Never decode OCI specs (commands and environment can contain secrets).
use super::*;
use prost::Message;
use std::collections::HashMap;
#[derive(Message)]
struct Containers {
    #[prost(message, repeated, tag = "1")]
    items: Vec<Entry>,
}
#[derive(Message)]
struct Entry {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(map = "string,string", tag = "2")]
    labels: HashMap<String, String>,
    #[prost(string, tag = "3")]
    image: String,
}
fn ports(id: &str) -> String {
    let path = Path::new(fast::ROOT).join(id).join("network-config.json");
    let Some(data) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return String::new();
    };
    mappings(&data["portMappings"])
}
fn mappings(data: &Value) -> String {
    let mut groups = std::collections::BTreeMap::<_, Vec<(u64, u64)>>::new();
    for v in data.as_array().into_iter().flatten() {
        let (Some(host), Some(guest), Some(proto)) = (
            v["HostPort"].as_u64(),
            v["ContainerPort"].as_u64(),
            v["Protocol"].as_str(),
        ) else {
            continue;
        };
        let ip = v["HostIP"]
            .as_str()
            .filter(|v| !v.is_empty())
            .unwrap_or("0.0.0.0");
        if host <= 65535 && guest <= 65535 {
            groups.entry((ip, proto)).or_default().push((host, guest));
        }
    }
    let range = |a, b| {
        if a == b {
            format!("{a}")
        } else {
            format!("{a}-{b}")
        }
    };
    groups
        .into_iter()
        .map(|((ip, proto), mut ports)| {
            ports.sort_unstable();
            let mut ports = ports.into_iter().peekable();
            let mut parts = vec![];
            while let Some((a, b)) = ports.next() {
                let mut n = 0;
                while ports.next_if_eq(&(a + n + 1, b + n + 1)).is_some() {
                    n += 1;
                }
                parts.push(format!("{}->{}", range(a, a + n), range(b, b + n)));
            }
            let host = if ip.contains(':') {
                format!("[{ip}]")
            } else {
                ip.to_string()
            };
            format!("{host}:{}/{proto}", parts.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}
fn row(c: Entry, t: Option<&grpc::Task>) -> Result<Value> {
    ensure!(identity::full_id(&c.id), "Invalid container ID");
    let label = |k: &str| c.labels.get(k).map(String::as_str).unwrap_or_default();
    let (state, mut status) = match t.map(|v| v.state) {
        Some(2) => ("running", "Up".to_string()),
        Some(4 | 5) => ("paused", "Up (Paused)".to_string()),
        Some(3) => ("exited", format!("Exited ({})", t.unwrap().exit_code)),
        None if exited::status(&c.id).is_some() => (
            "exited",
            exited::status(&c.id).unwrap_or_else(|| "Exited".to_string()),
        ),
        Some(1) | None => ("created", "Created".to_string()),
        _ => ("unknown", "Unknown".to_string()),
    };
    if state == "running"
        && let Ok(v) = serde_json::from_str::<Value>(label("nerdctl/healthstate"))
        && let Some(health @ ("healthy" | "unhealthy" | "starting")) = v["Status"].as_str()
    {
        status.push_str(&format!(" ({health})"));
    }
    Ok(
        json!({"ID":c.id,"Names":label("nerdctl/name"),"Image":c.image,"State":state,"Status":status,"Ports":ports(&c.id),"Project":label("com.docker.compose.project"),"Folder":label("com.docker.compose.project.working_dir"),"Service":label("com.docker.compose.service")}),
    )
}
pub async fn rows(mut rpc: Grpc) -> Result<Vec<Value>> {
    let mut other = rpc.clone();
    let (records, tasks) = tokio::try_join!(
        rpc.hatch("containers.v1.Containers/List", &()),
        other.list("hatch")
    )?;
    let tasks = tasks
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect::<HashMap<_, _>>();
    let mut entries = Containers::decode(records)?.items;
    entries.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    entries
        .into_iter()
        .map(|c| {
            let task = tasks.get(c.id.as_str()).copied();
            row(c, task)
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact() {
        let m = |a, b| json!({"HostPort":a,"ContainerPort":b,"Protocol":"tcp"});
        assert_eq!(
            mappings(&json!([m(83, 3), m(81, 1), m(82, 2), m(88, 10)])),
            "0.0.0.0:81-83->1-3, 88->10/tcp"
        );
    }
    #[test]
    fn fields() {
        let mut e = Entry {
            id: "b".repeat(64),
            ..Default::default()
        };
        e.labels
            .insert("com.docker.compose.project".into(), "demo".into());
        e.labels.insert("private".into(), "secret".into());
        let r = row(
            e,
            Some(&grpc::Task {
                state: 3,
                exit_code: 137,
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(r["Project"], "demo");
        assert_eq!(r["Status"], "Exited (137)");
        assert!(!r.to_string().contains("secret"));
        assert!(row(Entry::default(), None).is_err());
    }
}

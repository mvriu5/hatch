use super::id;
use anyhow::{Context, Result};
use serde_json::{Value, json};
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

pub fn row(c: &Value) -> Result<Value> {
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

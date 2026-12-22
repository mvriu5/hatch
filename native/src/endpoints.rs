use super::*;
use std::{collections::BTreeSet, fs};
fn ports(table: &str) -> BTreeSet<u16> {
    table
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let (_, port) = cols.nth(1)?.rsplit_once(':')?;
            if cols.nth(1) != Some("0A") {
                return None;
            }
            u16::from_str_radix(port, 16).ok()
        })
        .collect()
}
pub async fn show() -> Result<()> {
    let host = fs::read_link("/proc/self/ns/net")?;
    let mut rows = vec![];
    for task in core::tasks()? {
        let pid = task["pid"].as_u64().context("No PID")?;
        let id = task["id"].as_str().context("No ID")?.to_owned();
        if pid == 0 {
            continue;
        }
        let base = format!("/proc/{}", pid);
        let Ok(ns) = fs::read_link(format!("{base}/ns/net")) else {
            continue;
        };
        if ns == host {
            continue;
        }
        let Ok(tcp) = fs::read_to_string(format!("{base}/net/tcp")) else {
            continue;
        };
        let mut listening = ports(&tcp);
        if let Ok(v6) = fs::read_to_string(format!("{base}/net/tcp6")) {
            listening.extend(ports(&v6));
        }
        if fs::read_link(format!("{base}/ns/net")).ok() == Some(ns) {
            rows.push((id, pid, listening));
        }
    }
    let current = core::tasks()?;
    let result = rows
        .into_iter()
        .filter(|(id, pid, _)| current.iter().any(|t| t["id"] == *id && t["pid"] == *pid))
        .map(|(id, _, tcp)| json!({"id":id,"tcp":tcp}))
        .collect::<Vec<_>>();
    println!("{}", json!(result));
    Ok(())
}
#[test]
fn only_listening() {
    assert_eq!(
        ports("sl local remote st\n0: 00000000:0050 a 0A\n1: a:01BB b 01\n2: a:0050 b 0A"),
        BTreeSet::from([80])
    );
}

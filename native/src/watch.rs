//! Poll one explicit project directory and batch edits into one Compose rebuild.
use super::*;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    time::{Duration, SystemTime},
};
type Index = BTreeMap<PathBuf, (SystemTime, u64)>;
fn scan(dir: &Path, data: &mut Index) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let e = entry?;
        if matches!(
            e.file_name().to_str(),
            Some(".git" | "target" | "node_modules" | ".next" | "dist" | ".venv")
        ) {
            continue;
        }
        let kind = e.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            scan(&e.path(), data)?;
        } else if kind.is_file() {
            let m = e.metadata()?;
            data.insert(e.path(), (m.modified()?, m.len()));
        }
        ensure!(
            data.len() <= 50000,
            "Watch a smaller directory (50,000 files maximum)"
        );
    }
    Ok(())
}
pub async fn run(a: &[String]) -> Result<()> {
    ensure!(
        a.len() == 2 && !a[0].starts_with('-') && !a[0].is_empty(),
        "watch SERVICE DIRECTORY"
    );
    let dir = fs::canonicalize(&a[1])?;
    ensure!(
        dir.starts_with(std::env::current_dir()?) && dir.parent().is_some(),
        "Select a project subdirectory"
    );
    let mut old = Index::new();
    scan(&dir, &mut old)?;
    println!("Watching {} files for {}", old.len(), a[0]);
    let mut changed = false;
    loop {
        tokio::select! {_=tokio::signal::ctrl_c()=>return Ok(()),_=tokio::time::sleep(Duration::from_secs(1))=>{}}
        let mut current = Index::new();
        scan(&dir, &mut current)?;
        if current != old {
            old = current;
            changed = true;
            continue;
        }
        if changed {
            changed = false;
            if let Err(error) = check(nerd().args(["compose", "up", "-d", "--build", &a[0]])) {
                eprintln!("Rebuild failed: {error}");
            }
        }
    }
}

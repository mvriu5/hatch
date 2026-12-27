//! Single-platform OCI tar transfer. Archive member names never become arbitrary host paths.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{Seek, Write};
use tokio::sync::mpsc;

const MAX_SIZE: u64 = 4 * 1024 * 1024 * 1024;
const MAX_META: u64 = 16 * 1024 * 1024;
static SLOTS: Semaphore = Semaphore::const_new(2);

fn regular(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "Expected a regular image blob");
    Ok(f)
}
fn metadata(path: &Path) -> Result<Value> {
    let file = regular(path)?;
    ensure!(file.metadata()?.len() <= MAX_META, "OCI metadata too large");
    Ok(serde_json::from_reader(file)?)
}
fn hash_file(mut file: File, id: &str) -> Result<()> {
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == id,
        "Incorrect blob digest"
    );
    Ok(())
}
fn blob_ids(manifest: &Value, hash: &str) -> Result<BTreeSet<String>> {
    let layers = manifest["layers"]
        .as_array()
        .context("Single-platform OCI manifest required")?;
    ensure!(layers.len() <= 512, "Too many layers");
    let mut ids = BTreeSet::from([hash.into(), image::digest(&manifest["config"])?.into()]);
    for layer in layers {
        ids.insert(image::digest(layer)?.into());
    }
    Ok(ids)
}
fn unpack(source: impl Read, stage: &Path) -> Result<(String, BTreeSet<String>)> {
    let blobs = stage.join("blobs/sha256");
    mkdir(&blobs)?;
    let mut remaining = MAX_SIZE;
    let mut archive = tar::Archive::new(source);
    for (i, entry) in archive.entries()?.raw(true).enumerate() {
        ensure!(i < 1024, "Too many tar members");
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        let name = name.strip_prefix(".").unwrap_or(&name);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            ensure!(
                entry.size() == 0
                    && matches!(
                        name.to_str(),
                        Some("" | "blobs" | "blobs/" | "blobs/sha256" | "blobs/sha256/")
                    ),
                "Unsupported OCI directory"
            );
            continue;
        }
        ensure!(kind.is_file(), "Only regular files in OCI archives");
        let size = entry.size();
        remaining = remaining.checked_sub(size).context("Archive too large")?;
        let dest = match name.to_str().context("Invalid OCI path")? {
            file @ ("index.json" | "oci-layout" | "manifest.json") => {
                ensure!(size <= MAX_META, "Metadata too large");
                stage.join(file)
            }
            file => {
                let hash = file
                    .strip_prefix("blobs/sha256/")
                    .filter(|s| identity::full_id(s))
                    .context("Unsupported OCI member")?;
                blobs.join(hash)
            }
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)?;
        ensure!(
            std::io::copy(&mut entry, &mut file)? == size,
            "Truncated tar member"
        );
    }
    ensure!(
        metadata(&stage.join("oci-layout"))?["imageLayoutVersion"] == "1.0.0",
        "Expected OCI layout 1.0.0"
    );
    let index = metadata(&stage.join("index.json"))?;
    let descriptors = index["manifests"]
        .as_array()
        .context("Missing manifest descriptor")?;
    ensure!(descriptors.len() == 1, "Expected one tagged image");
    let desc = &descriptors[0];
    let name = desc["annotations"]["org.opencontainers.image.ref.name"]
        .as_str()
        .context("Missing OCI tag")?;
    validate_tag(name)?;
    let hash = image::digest(desc)?;
    let manifest = metadata(&blobs.join(hash))?;
    let ids = blob_ids(&manifest, hash)?;
    for id in &ids {
        hash_file(regular(&blobs.join(id))?, id)?;
    }
    Ok((name.to_owned(), ids))
}

fn receive(mut rx: mpsc::Receiver<Option<Bytes>>, events: Events) -> Result<String> {
    mkdir(Path::new(ROOT))?;
    let stage = Stage::new(ROOT)?;
    let mut spool = File::options()
        .create_new(true)
        .write(true)
        .read(true)
        .mode(0o600)
        .open(stage.0.join("upload.tar"))?;
    while let Some(chunk) = rx.blocking_recv().context("Incomplete upload")? {
        spool.write_all(&chunk)?;
    }
    ensure!(
        spool.metadata()?.len().is_multiple_of(512),
        "Invalid tar length"
    );
    spool.rewind()?;
    let (name, ids) = unpack(spool, &stage.0)?;
    let (lock, cache) = cache::layers()?;
    let dest = cache.join("sha256");
    mkdir(&dest)?;
    for id in &ids {
        match fs::hard_link(stage.0.join("blobs/sha256").join(id), dest.join(id)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                hash_file(regular(&dest.join(id))?, id)?
            }
            Err(e) => return Err(e.into()),
        }
    }
    image::import(
        &name,
        Some((stage.0.to_str().context("Invalid OCI path")?, &name)),
    )?;
    events.add("load", &name);
    if let Err(e) = cache::used(lock, &ids.into_iter().collect::<Vec<_>>()) {
        eprintln!("Cache trim after load: {e}");
    }
    Ok(name)
}
fn upload_params(uri: &Uri) -> Result<()> {
    let pairs = query(uri.query());
    let mut q = params(&pairs)?;
    let _ = flag(&mut q, "quiet", false)?;
    platform(&mut q)?;
    checked(&q)
}
pub(in crate::core::api) async fn load(req: Request<Incoming>, events: Events) -> Reply {
    if let Err(e) = upload_params(req.uri()) {
        return error(400, &e.to_string());
    }
    let Ok(permit) = SLOTS.try_acquire() else {
        return error(429, "Too many transfers");
    };
    let (tx, rx) = mpsc::channel(8);
    let worker = tokio::task::spawn_blocking(move || {
        let _slot = permit;
        receive(rx, events)
    });
    let mut body = req.into_body();
    let mut left = MAX_SIZE;
    loop {
        match timeout(Duration::from_secs(30), body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(bytes) = frame.into_data() {
                    let Some(remaining) = left.checked_sub(bytes.len() as u64) else {
                        return error(413, "Archive larger than 4 GiB");
                    };
                    left = remaining;
                    if tx.send(Some(bytes)).await.is_err() {
                        break;
                    }
                }
            }
            Ok(None) => {
                let _ = tx.send(None).await;
                break;
            }
            _ => return error(400, "Incomplete upload"),
        }
    }
    drop(tx);
    match worker.await {
        Ok(Ok(name)) => reply(200, json!({"stream":format!("Loaded image: {name}\n")})),
        Ok(Err(e)) => error(400, &e.to_string()),
        Err(_) => error(500, "Image load failed"),
    }
}

fn append(
    out: &mut tar::Builder<impl Write>,
    name: &str,
    size: u64,
    data: impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(0o600);
    header.set_cksum();
    out.append_data(&mut header, name, data)?;
    Ok(())
}
fn export(target: impl Write, blobs: &Path, hash: &str, name: &str) -> Result<()> {
    let manifest = metadata(&blobs.join(hash))?;
    let ids = blob_ids(&manifest, hash)?;
    let layout = br#"{"imageLayoutVersion":"1.0.0"}"#;
    let index=json!({"schemaVersion":2,"manifests":[{"mediaType":manifest["mediaType"].as_str().unwrap_or("application/vnd.oci.image.manifest.v1+json"),"size":fs::metadata(blobs.join(hash))?.len(),"digest":format!("sha256:{hash}"),"platform":{"os":"linux","architecture":"amd64"},"annotations":{"org.opencontainers.image.ref.name":name}}]}).to_string();
    let mut archive = tar::Builder::new(target);
    append(
        &mut archive,
        "oci-layout",
        layout.len() as u64,
        layout.as_slice(),
    )?;
    append(
        &mut archive,
        "index.json",
        index.len() as u64,
        index.as_bytes(),
    )?;
    let mut total = 0;
    for id in ids {
        let file = regular(&blobs.join(&id)).context("Image blob missing from cache")?;
        let n = file.metadata()?.len();
        total += n;
        ensure!(
            total < MAX_SIZE - 1024 * 1024,
            "Image exceeds transfer limit"
        );
        hash_file(regular(&blobs.join(&id))?, &id)?;
        append(&mut archive, &format!("blobs/sha256/{id}"), n, file)?;
    }
    archive.finish()?;
    Ok(())
}
pub(super) fn save(key: &str) -> Result<Reply> {
    let Ok(permit) = SLOTS.try_acquire() else {
        return Ok(error(429, "Too many transfers"));
    };
    let Some((_, data)) = find_image(key)? else {
        return Ok(error(404, "No such image"));
    };
    let hash = data["manifest"]
        .as_str()
        .filter(|s| identity::full_id(s))
        .context("Missing image manifest")?;
    let name = data["ref"].as_str().context("Expected a tagged image")?;
    validate_tag(name)?;
    let stage = Stage::new(ROOT)?;
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .read(true)
        .mode(0o600)
        .open(stage.0.join("export.tar"))?;
    let (lock, cache) = cache::layers()?;
    export(&mut file, &cache.join("sha256"), hash, name)?;
    drop(lock);
    file.rewind()?;
    let (tx, mut response) = stream();
    response
        .headers_mut()
        .insert("content-type", "application/x-tar".parse()?);
    response
        .headers_mut()
        .insert("content-length", file.metadata()?.len().into());
    std::thread::Builder::new().spawn(move || {
        let _slot = permit;
        let _stage = stage;
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 || tx.blocking_send(Bytes::copy_from_slice(&buf[..n])).is_err() {
                break;
            }
        }
    })?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oci_round_trip_and_digest_check() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let config = b"{}";
        let id = format!("{:x}", Sha256::digest(config));
        fs::write(stage.0.join(&id), config)?;
        let manifest =
            json!({"schemaVersion":2,"config":{"digest":format!("sha256:{id}")},"layers":[]})
                .to_string();
        let hash = format!("{:x}", Sha256::digest(&manifest));
        fs::write(stage.0.join(&hash), manifest)?;
        let mut bytes = vec![];
        export(&mut bytes, &stage.0, &hash, "demo:v1")?;
        let dest = Stage::new("/tmp")?;
        assert_eq!(unpack(bytes.as_slice(), &dest.0)?.0, "demo:v1");
        fs::write(stage.0.join(&id), b"bad")?;
        assert!(export(vec![], &stage.0, &hash, "demo:v1").is_err());
        Ok(())
    }
    #[test]
    fn reject_non_blob_paths() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let mut bytes = vec![];
        {
            let mut tar = tar::Builder::new(&mut bytes);
            append(&mut tar, "blobs/sha256/not-a-hash", 0, &[][..])?;
            tar.finish()?;
        }
        assert!(unpack(bytes.as_slice(), &stage.0).is_err());
        Ok(())
    }
}

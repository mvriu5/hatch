//! Docker's legacy build endpoint. The request provides only a tar context.
//! No remote fetch of contexts, daemon selection or host paths via build options.
use super::*;
use std::{
    io::{Cursor, Write},
    path::Component,
    sync::LazyLock,
};

const MAX_TAR: usize = 32 * 1024 * 1024;
const MAX_FILES: usize = 8192;
static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));

fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().count() <= 64
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "Build paths must stay inside the uploaded context"
    );
    Ok(())
}

fn unpack(data: &[u8], dest: &Path) -> Result<()> {
    ensure!(
        !data.is_empty() && data.len() <= MAX_TAR && data.len().is_multiple_of(512),
        "Expected plain tar context"
    );
    let mut archive = tar::Archive::new(Cursor::new(data));
    let mut remaining = MAX_TAR as u64;
    // Raw iteration excludes path rewrites and sparsity handling by extension
    // headers. This endpoint accepts regular files and directories only.
    for (index, entry) in archive.entries()?.raw(true).enumerate() {
        ensure!(index < MAX_FILES, "Too many context files");
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        relative(&name)?;
        let path = dest.join(name);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            ensure!(entry.size() == 0, "Unexpected directory payload");
            fs::create_dir_all(&path)?;
            continue;
        }
        ensure!(
            kind.is_file(),
            "Unsupported tar entry. Use regular files and directories"
        );
        let len = entry.size();
        remaining = remaining.checked_sub(len).context("Context too large")?;
        let mode = entry.header().mode()? & 0o777;
        fs::create_dir_all(path.parent().context("Invalid member path")?)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        ensure!(
            std::io::copy(&mut entry, &mut file)? == len,
            "Truncated tar member"
        );
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

const GZIP: &[u8] = &[0x1f, 0x8b];
const ZSTD: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Encoding {
    Auto,
    Tar,
    Gzip,
    Bzip2,
    Zstd,
}
fn encoding(headers: &hyper::HeaderMap) -> Result<Encoding> {
    let media = headers
        .get("content-type")
        .context("Set Content-Type to application/x-tar")?
        .to_str()?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let implicit = match media.as_str() {
        "application/x-tar" | "application/tar" | "application/octet-stream" => Encoding::Auto,
        "application/gzip" | "application/x-gzip" => Encoding::Gzip,
        "application/x-bzip2" => Encoding::Bzip2,
        "application/zstd" => Encoding::Zstd,
        _ => anyhow::bail!("Expected tar, gzip, bzip2 or zstd"),
    };
    ensure!(
        headers.get_all("content-encoding").iter().count() <= 1,
        "Multiple encodings are unsupported"
    );
    if let Some(h) = headers.get("content-encoding") {
        let explicit = match h.to_str()?.trim().to_ascii_lowercase().as_str() {
            "identity" => return Ok(implicit),
            "gzip" | "x-gzip" => Encoding::Gzip,
            "bzip2" => Encoding::Bzip2,
            "zstd" => Encoding::Zstd,
            _ => anyhow::bail!("Unsupported content encoding"),
        };
        ensure!(
            implicit == Encoding::Auto,
            "Nested encodings are unsupported"
        );
        return Ok(explicit);
    }
    Ok(implicit)
}

// Bound the declared decompression window before creating the decoder.
// Single segment frames use the content size as their window.
fn check_window(data: &[u8]) -> Result<()> {
    let descriptor = *data.get(4).context("Truncated zstd frame")?;
    ensure!(descriptor & 0x1b == 0, "Unknown zstd flags or dictionary");
    let window = if descriptor & 0x20 == 0 {
        let d = *data.get(5).context("Missing zstd window")?;
        let base = 1u64 << (10 + (d >> 3));
        base + base / 8 * (d & 7) as u64
    } else {
        let size = 1usize << (descriptor >> 6);
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(data.get(5..5 + size).context("Missing zstd size")?);
        u64::from_le_bytes(bytes) + if size == 2 { 256 } else { 0 }
    };
    ensure!(
        window <= MAX_TAR as u64,
        "Zstd window exceeds context limit"
    );
    Ok(())
}
fn expand(reader: impl Read, limit: usize) -> Result<Bytes> {
    let mut out = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut out)?;
    ensure!(
        out.len() <= limit,
        "Expanded build context exceeds size limit"
    );
    Ok(Bytes::from(out))
}
fn decode(body: Bytes, encoding: Encoding) -> Result<Bytes> {
    let actual = if body.starts_with(GZIP) {
        Encoding::Gzip
    } else if body.starts_with(b"BZh") {
        Encoding::Bzip2
    } else if body.starts_with(ZSTD) {
        Encoding::Zstd
    } else {
        Encoding::Tar
    };
    ensure!(
        encoding == Encoding::Auto || encoding == actual,
        "Context does not match declared encoding"
    );
    match actual {
        Encoding::Bzip2 => expand(bzip2::read::MultiBzDecoder::new(&body[..]), MAX_TAR),
        Encoding::Gzip => expand(flate2::read::MultiGzDecoder::new(&body[..]), MAX_TAR),
        Encoding::Zstd => {
            check_window(&body)?;
            let mut frame = ruzstd::decoding::StreamingDecoder::new(&body[..])?;
            let out = expand(&mut frame, MAX_TAR)?;
            let (tail, decoder) = frame.into_parts();
            ensure!(
                tail.is_empty() && decoder.is_finished(),
                "Expected exactly one complete zstd frame"
            );
            if let Some(checksum) = decoder.get_checksum_from_data() {
                ensure!(
                    decoder.get_calculated_checksum() == Some(checksum),
                    "Invalid zstd checksum"
                );
            }
            Ok(out)
        }
        _ => Ok(body),
    }
}

pub(super) fn capabilities() -> Value {
    json!({"Builder":"native","Context":{"MediaType":"application/x-tar","Encodings":["identity","gzip","bzip2","zstd"],"MaxBytes":MAX_TAR,"MaxEntries":MAX_FILES},
    "AvailableSlots":SLOTS.available_permits(),"Platforms":["linux/amd64"],"BuildKit":false})
}

pub(super) fn prune(mut q: Query<'_>, body: &[u8], events: &Events) -> Result<Reply> {
    ensure!(body.is_empty(), "Unexpected prune body");
    let _ = flag(&mut q, "all", false)?;
    if let Some(filters) = q.remove("filters") {
        ensure!(
            serde_json::from_str::<BTreeMap<String, Value>>(filters)?.is_empty(),
            "Build cache filters unsupported"
        );
    }
    for key in [
        "keep-storage",
        "reserved-space",
        "max-used-space",
        "min-free-space",
    ] {
        if let Some(limit) = q.remove(key) {
            ensure!(limit.parse::<u64>()? == 0, "Build cache quotas unsupported")
        }
    }
    checked(&q)?;
    let freed = cache::prune_builds()?;
    events.add("prune", "build-cache");
    Ok(reply(
        200,
        json!({"CachesDeleted":[],"SpaceReclaimed":freed}),
    ))
}

struct Build {
    aliases: Vec<String>,
    tag: String,
    recipe: builder::Recipe,
    quiet: bool,
}
fn parse(uri: &Uri) -> Result<Build> {
    let mut pairs = query(uri.query());
    let mut tags = Vec::new();
    pairs.retain(|(k, v)| {
        if k == "t" || k == "tag" {
            if !tags.contains(v) {
                tags.push(v.clone());
            }
            false
        } else {
            true
        }
    });
    ensure!(tags.len() <= 16, "Maximum 16 tags");
    for tag in &tags {
        ensure!(
            !tag.is_empty()
                && tag.len() <= 255
                && tag.as_bytes()[0].is_ascii_alphanumeric()
                && !tag.ends_with(':')
                && !tag.split('/').any(|p| matches!(p, "" | "." | ".."))
                && tag
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c)),
            "Invalid image tag"
        );
    }
    let tag = if tags.is_empty() {
        format!("hatch-untagged:{}", &random_id()?[..24])
    } else {
        tags.remove(0)
    };
    let mut q = params(&pairs)?;
    let file = q.remove("dockerfile").unwrap_or("Dockerfile");
    relative(Path::new(file))?;
    ensure!(
        matches!(q.remove("version"), None | Some("1")),
        "Use the legacy build API"
    );
    ensure!(
        matches!(q.remove("platform"), None | Some("linux/amd64" | "")),
        "Unsupported platform"
    );
    let outbound = match q.remove("networkmode") {
        None | Some("default" | "none" | "") => false,
        Some("outbound") => true,
        _ => anyhow::bail!("Unsupported network mode"),
    };
    let args: BTreeMap<String, String> =
        serde_json::from_str(q.remove("buildargs").unwrap_or("{}"))?;
    let target = q
        .remove("target")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let no_cache = flag(&mut q, "nocache", false)?;
    let quiet = flag(&mut q, "q", false)?;
    let pull = flag(&mut q, "pull", false)?;
    let labels: BTreeMap<String, String> =
        serde_json::from_str(q.remove("labels").unwrap_or("{}"))?;
    ensure!(
        labels
            .iter()
            .all(|(k, v)| !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0')),
        "Invalid label"
    );
    ensure!(
        matches!(q.remove("output"), None | Some("" | "[]")),
        "External build outputs unsupported"
    );
    ensure!(
        matches!(q.remove("cachefrom"), None | Some("" | "[]")),
        "Remote cache imports unsupported"
    );
    ensure!(
        flag(&mut q, "rm", true)?,
        "The native builder removes temporary containers"
    );
    let _ = flag(&mut q, "forcerm", false)?;
    checked(&q)?;
    Ok(Build {
        tag,
        aliases: tags,
        recipe: builder::Recipe {
            context: PathBuf::new(),
            secrets: BTreeMap::new(),
            pull,
            outbound,
            labels: labels.into_iter().collect(),
            dockerfile: Some(file.to_owned()),
            args: args.into_iter().collect(),
            no_cache,
            target,
        },
        quiet,
    })
}

fn execute(
    mut build: Build,
    body: Bytes,
    encoding: Encoding,
    tx: &tokio::sync::mpsc::Sender<Bytes>,
) -> Result<()> {
    mkdir(Path::new(ROOT))?;
    let context = Stage::new(ROOT)?;
    let body = decode(body, encoding)?;
    unpack(&body, &context.0)?;
    drop(body);
    let file = context.0.join(
        build
            .recipe
            .dockerfile
            .as_deref()
            .context("Missing Dockerfile path")?,
    );
    ensure!(
        file.is_file() && file.metadata()?.len() <= 1024 * 1024,
        "Missing or oversized Dockerfile"
    );
    build.recipe.context = context.0.clone();
    if !build.quiet {
        let line = json!({"stream":format!("Building {} with Hatch Core\n",build.tag)});
        tx.blocking_send(Bytes::from(format!("{line}\n")))
            .context("Client disconnected")?;
    }
    for tag in &build.aliases {
        ensure!(
            image::find(tag).is_err(),
            "Additional tag already exists: {tag}"
        );
    }
    let metrics = builder::build(&build.tag, &build.recipe)?;
    if !build.quiet {
        let line = json!({"stream":format!("Build cache {}\n",json!(metrics))});
        let _ = tx.blocking_send(Bytes::from(format!("{line}\n")));
    }
    for tag in &build.aliases {
        catalog_api::tag(&build.tag, tag)?;
    }
    let data = read(&image::find(&build.tag)?.join("image"))?;
    let id = data["info"][0]["Id"].as_str().context("Missing image ID")?;
    let aux = json!({"aux":{"ID":id}});
    let _ = tx.blocking_send(Bytes::from(format!("{aux}\n")));
    let message = if build.quiet {
        format!("{id}\n")
    } else {
        format!(
            "Successfully built {id}\nSuccessfully tagged {}\n",
            std::iter::once(&build.tag)
                .chain(build.aliases.iter())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let line = json!({"stream":message});
    let _ = tx.blocking_send(Bytes::from(format!("{line}\n")));
    Ok(())
}

pub(super) async fn handle(req: Request<Incoming>, events: Events) -> Reply {
    let encoding = match encoding(req.headers()) {
        Ok(enc) => enc,
        Err(e) => return error(415, &e.to_string()),
    };
    let build = match parse(req.uri()) {
        Ok(value) => value,
        Err(e) => return error(400, &e.to_string()),
    };
    let Ok(permit) = SLOTS.clone().try_acquire_owned() else {
        return error(429, "Build capacity reached");
    };
    let body = match timeout(
        Duration::from_secs(90),
        Limited::new(req.into_body(), MAX_TAR).collect(),
    )
    .await
    {
        Ok(Ok(b)) => b.to_bytes(),
        Ok(Err(_)) => return error(413, "Invalid context or over 32 MiB"),
        Err(_) => return error(408, "Build upload timed out"),
    };
    let (tx, res) = stream();
    let tag = build.tag.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = permit;
        match execute(build, body, encoding, &tx) {
            Ok(()) => events.add("build", &tag),
            Err(err) => {
                let msg = err.to_string();
                let line = json!({"error":msg,"errorDetail":{"message":msg}});
                let _ = tx.blocking_send(Bytes::from(format!("{line}\n")));
            }
        }
    });
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    fn archive(kind: tar::EntryType, duplicate: bool) -> Result<Vec<u8>> {
        let mut tar = tar::Builder::new(vec![]);
        let mut h = tar::Header::new_ustar();
        h.set_size(3);
        h.set_entry_type(kind);
        h.set_mode(0o4755);
        if kind.is_symlink() || kind.is_hard_link() {
            h.set_link_name("../external")?;
        }
        tar.append_data(&mut h, "sub/file", &b"abc"[..])?;
        if duplicate {
            tar.append_data(&mut h, "sub/file", &b"def"[..])?;
        }
        Ok(tar.into_inner()?)
    }
    #[test]
    fn files_only_and_no_replacement() -> Result<()> {
        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Fifo,
            tar::EntryType::GNUSparse,
        ] {
            let dir = Stage::new("/tmp")?;
            assert!(unpack(&archive(kind, false)?, &dir.0).is_err());
        }
        let a = Stage::new("/tmp")?;
        unpack(&archive(tar::EntryType::Regular, false)?, &a.0)?;
        let f = a.0.join("sub/file");
        assert_eq!(fs::read(&f)?, b"abc");
        assert_eq!(fs::metadata(f)?.mode() & 0o7777, 0o755);
        let b = Stage::new("/tmp")?;
        assert!(unpack(&archive(tar::EntryType::Regular, true)?, &b.0).is_err());
        Ok(())
    }

    #[test]
    fn upload_keys_ignore_staging_directory_but_bind_content_and_options() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let key = |uri: &str, data: &[u8]| -> Result<String> {
            let mut build = parse(&uri.parse()?)?;
            let context = Stage::new("/tmp")?;
            unpack(&archive(tar::EntryType::Regular, false)?, &context.0)?;
            fs::write(context.0.join("Dockerfile"), "FROM scratch\nCOPY sub /sub")?;
            fs::write(context.0.join("sub/file"), data)?;
            build.recipe.context = context.0.clone();
            Ok(compose::context::scan(&build.recipe, &temp.0.join("index"), false)?.digest)
        };
        let a = key("/build?t=a", b"one")?;
        assert_eq!(a, key("/build?t=a", b"one")?);
        assert_ne!(a, key("/build?t=a", b"two")?);
        assert_ne!(a, key("/build?t=a&target=other", b"one")?);
        Ok(())
    }

    #[test]
    fn compression_limits_and_integrity() -> Result<()> {
        let data = archive(tar::EntryType::Regular, false)?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&data)?;
        let gzip = Bytes::from(gz.finish()?);
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(&data)?;
        assert_eq!(decode(bz.finish()?.into(), Encoding::Auto)?, data);
        assert_eq!(decode(gzip.clone(), Encoding::Auto)?, data);
        assert!(decode(gzip.slice(..gzip.len() - 1), Encoding::Gzip).is_err());
        assert!(decode(gzip, Encoding::Zstd).is_err());
        let zstd = ruzstd::encoding::compress_to_vec(
            &data[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_eq!(decode(zstd.into(), Encoding::Zstd)?, data);
        assert!(check_window(b"\x28\xb5\x2f\xfd\x00\xff").is_err());
        assert!(check_window(b"\x28\xb5\x2f\xfd\xe0\xff\xff\xff\xff\xff\xff\xff\xff").is_err());
        assert!(expand(Cursor::new(data), 32).is_err());
        Ok(())
    }
    #[test]
    fn aliases_and_native_options() -> Result<()> {
        let build = parse(
            &"/v1/build?t=foo&t=foo&t=bar&pull=1&labels=%7B%22name%22%3A%22api%22%7D".parse()?,
        )?;
        assert_eq!(build.tag, "foo");
        assert_eq!(build.aliases, ["bar"]);
        assert_eq!(build.recipe.labels, [("name".into(), "api".into())]);
        assert!(build.recipe.pull && !build.recipe.outbound);
        assert!(
            parse(&"/v1/build?tag=sample&networkmode=outbound".parse()?)?
                .recipe
                .outbound
        );
        assert!(parse(&"/build?pull=1&pull=0".parse()?).is_err());
        assert!(
            parse(&"/build".parse()?)?
                .tag
                .starts_with("hatch-untagged:")
        );
        Ok(())
    }
    #[test]
    fn only_local_inputs() {
        assert!(
            parse(
                &"/build?t=demo&dockerfile=src%2FDockerfile&nocache=1"
                    .parse()
                    .unwrap()
            )
            .unwrap()
            .recipe
            .no_cache
        );
        for query in [
            "dockerfile=..%2Foutside",
            "dockerfile=%2Fabsolute",
            "remote=https://invalid.test",
            "t=--bad",
            "version=2",
            "networkmode=host",
            "platform=linux/arm64",
        ] {
            assert!(parse(&format!("/build?t=demo&{query}").parse().unwrap()).is_err());
        }
        for path in ["../file", "/etc/file", "sub/../file", ""] {
            assert!(relative(Path::new(path)).is_err());
        }
    }
}

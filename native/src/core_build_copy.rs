//! Dockerfile file transfers. Treat context paths, image paths and archive
//! entries separately. Nothing in a target image is used as a host symlink.
use super::*;
use globset::{GlobBuilder, GlobMatcher};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, lchown, symlink},
};

fn glob(s: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(&s.replace('{', "\\{").replace('}', "\\}"))
        .literal_separator(true)
        .backslash_escape(true)
        .build()?
        .compile_matcher())
}

fn local(s: &str) -> Result<PathBuf> {
    ensure!(!s.is_empty(), "Empty source");
    let mut path = PathBuf::new();
    for part in Path::new(s).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::ParentDir | Component::Prefix(_) => {
                anyhow::bail!("Source outside build root")
            }
            _ => (),
        }
    }
    Ok(path)
}

fn mode(value: &str, original: u32, dir: bool) -> Result<u32> {
    if !value.is_empty() && value.bytes().all(|c| matches!(c, b'0'..=b'7')) {
        let bits = u32::from_str_radix(value, 8)?;
        ensure!(bits <= 0o7777, "Invalid --chmod");
        return Ok(bits);
    }
    let mut result = original;
    for rule in value.split(',') {
        let (who, rest) = rule.split_at(rule.find(['+', '-', '=']).context("Invalid --chmod")?);
        let mut mask = if who.is_empty() { 0o777 } else { 0 };
        for c in who.chars() {
            mask |= match c {
                'u' => 0o700,
                'g' => 0o070,
                'o' => 0o007,
                'a' => 0o777,
                _ => anyhow::bail!("Invalid --chmod class"),
            };
        }
        let mut bits = 0;
        for c in rest[1..].chars() {
            bits |= match c {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                'X' if dir || result & 0o111 != 0 => 0o111,
                'X' => 0,
                'u' => ((result >> 6) & 7) * 0o111,
                'g' => ((result >> 3) & 7) * 0o111,
                'o' => (result & 7) * 0o111,
                _ => anyhow::bail!("Invalid --chmod permission"),
            };
        }
        result = match rest.as_bytes()[0] {
            b'=' => result & !mask | bits & mask,
            b'+' => result | (bits & mask),
            _ => result & !(bits & mask),
        };
    }
    Ok(result)
}

#[derive(Default)]
struct Options {
    owner: Option<(u32, u32)>,
    chmod: Option<String>,
    exclude: Vec<GlobMatcher>,
    parents: bool,
    unpack: Option<bool>,
    digest: Option<String>,
}

impl Options {
    fn parse(flags: &[String], root: &Path, add: bool) -> Result<Self> {
        let mut opts = Options::default();
        for f in flags {
            let (key, value) = f.split_once('=').unwrap_or((f, "true"));
            match key {
                "--chown" if f.contains('=') => {
                    let (user, _) = process::user(root, value)?;
                    let uid: u32 = serde_json::from_value(user["uid"].clone())?;
                    let gid = if !value.contains(':') && value.parse::<u32>().is_ok() {
                        uid
                    } else {
                        serde_json::from_value(user["gid"].clone())?
                    };
                    ensure!(uid != u32::MAX && gid != u32::MAX, "Invalid --chown");
                    opts.owner = Some((uid, gid));
                }
                "--chmod" => {
                    mode(value, 0, false)?;
                    opts.chmod = Some(value.to_owned());
                }
                "--exclude" if f.contains('=') => {
                    let pattern = value.trim_matches('/');
                    ensure!(!pattern.is_empty(), "Empty exclusion");
                    opts.exclude.push(glob(pattern)?);
                }
                "--parents" if !add => opts.parents = value.parse()?,
                "--unpack" if add => opts.unpack = Some(value.parse()?),
                "--checksum" if add => {
                    let sum = value
                        .strip_prefix("sha256:")
                        .filter(|d| identity::full_id(d))
                        .context("Expected --checksum=sha256:HEX")?;
                    opts.digest = Some(sum.to_owned());
                }
                "--link" if value == "false" => (),
                _ => anyhow::bail!("Unsupported transfer option {key}"),
            }
        }
        Ok(opts)
    }

    fn excludes(&self, rel: &Path) -> bool {
        !self.exclude.is_empty()
            && rel
                .ancestors()
                .take_while(|p| !p.as_os_str().is_empty())
                .any(|p| self.exclude.iter().any(|m| m.is_match(p)))
    }

    fn attrs(&self, path: &Path, src: &fs::Metadata, preserve: bool) -> Result<()> {
        let owner = self
            .owner
            .or_else(|| preserve.then_some((src.uid(), src.gid())));
        if let Some((uid, gid)) = owner {
            lchown(path, Some(uid), Some(gid))?;
        }
        if !src.is_symlink() {
            let mut bits = src.mode() & if preserve { 0o7777 } else { 0o777 };
            if let Some(value) = &self.chmod {
                bits = mode(value, bits, src.is_dir())?;
            }
            fs::set_permissions(path, fs::Permissions::from_mode(bits))?;
        }
        Ok(())
    }
}

struct Transfer<'a> {
    source: &'a Path,
    root: &'a Path,
    ignore: Option<&'a compose::context::Ignore>,
    opts: &'a Options,
    preserve: bool,
    links: BTreeMap<(u64, u64), (PathBuf, u64, u64)>,
}
fn safe_target(root: &Path, rel: &Path) -> Result<PathBuf> {
    ensure!(
        !rel.components()
            .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b".wh.")),
        "Reserved OCI name"
    );
    checked(root, rel)
}

fn input(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "Expected regular source");
    Ok(f)
}

impl Transfer<'_> {
    fn ignored(&self, path: &Path) -> bool {
        self.ignore.is_some_and(|i| i.excludes(path))
    }
    fn matches(&self, pattern: &Path) -> Result<Vec<PathBuf>> {
        let wildcard = |p: &Path| {
            p.as_os_str()
                .as_encoded_bytes()
                .iter()
                .any(|b| matches!(b, b'*' | b'?' | b'['))
        };
        if !wildcard(pattern) {
            return Ok(vec![pattern.to_owned()]);
        }
        let matcher = glob(pattern.to_str().context("Invalid glob")?)?;
        let base = pattern
            .ancestors()
            .find(|p| !wildcard(p))
            .unwrap_or(Path::new(""));
        // A single-level pattern must not stat every subtree in a large context.
        let limit = if pattern.components().any(|p| p.as_os_str() == "**") {
            usize::MAX
        } else {
            pattern.components().count()
        };
        let mut stack = vec![base.to_owned()];
        let mut found = Vec::new();
        while let Some(dir) = stack.pop() {
            let parent = checked(self.source, &dir)?;
            for entry in fs::read_dir(parent)? {
                let entry = entry?;
                let path = dir.join(entry.file_name());
                let ignored = self.ignored(&path);
                if ignored && !self.ignore.is_some_and(|i| i.may_reinclude()) {
                    continue;
                }
                if matcher.is_match(&path) && !ignored {
                    found.push(path);
                } else if path.components().count() < limit && entry.file_type()?.is_dir() {
                    stack.push(path);
                }
            }
        }
        found.sort();
        ensure!(!found.is_empty(), "No matches for {}", pattern.display());
        Ok(found)
    }

    fn copy(&mut self, src: &Path, dst: &Path, within: &Path, depth: usize) -> Result<bool> {
        ensure!(depth < 192, "COPY tree too deep");
        if self.opts.excludes(within) {
            return Ok(false);
        }
        let ignored = self.ignored(src);
        if ignored && !self.ignore.is_some_and(|i| i.may_reinclude()) {
            return Ok(false);
        }
        let source = source_path(self.source, src)?;
        let dest = safe_target(self.root, dst)?;
        let meta = fs::symlink_metadata(&source)?;
        if meta.is_dir() {
            let created = !dest.try_exists()?;
            let mut copied = !ignored;
            if !ignored {
                fs::create_dir_all(&dest)?;
            }
            for item in fs::read_dir(&source)? {
                let name = item?.file_name();
                copied |= self.copy(
                    &src.join(&name),
                    &dst.join(&name),
                    &within.join(&name),
                    depth + 1,
                )?;
            }
            if !ignored
                && (depth > 0
                    || created && (self.opts.owner.is_some() || self.opts.chmod.is_some()))
            {
                self.opts.attrs(&dest, &meta, self.preserve)?;
            }
            return Ok(copied);
        }
        if ignored {
            return Ok(false);
        }
        ensure!(
            meta.is_file() || meta.is_symlink(),
            "Unsupported COPY source type"
        );
        fs::create_dir_all(dest.parent().context("Missing destination")?)?;
        if dest.try_exists()? {
            ensure!(
                fs::symlink_metadata(&dest)?.is_file(),
                "Expected regular destination"
            );
            // Replace rather than truncate an existing hard link from a lower stage.
            fs::remove_file(&dest)?;
        }
        if meta.is_symlink() {
            symlink(fs::read_link(&source)?, &dest)?;
        } else {
            // Recreate hard links within this operation only. A previous
            // destination may already have been overwritten by another source.
            let key = (meta.dev(), meta.ino());
            if meta.nlink() > 1
                && let Some((first, dev, ino)) = self.links.get(&key)
                && let Ok(previous) = safe_target(self.root, first)
                && let Ok(current) = fs::symlink_metadata(&previous)
                && current.is_file()
                && (current.dev(), current.ino()) == (*dev, *ino)
            {
                fs::hard_link(previous, &dest)?;
                return Ok(true);
            }
            let mut from = input(&source)?;
            let mut to = File::create_new(&dest)?;
            io::copy(&mut from, &mut to)?;
            to.set_modified(meta.modified()?)?;
            if meta.nlink() > 1 {
                let written = to.metadata()?;
                self.links
                    .insert(key, (dst.to_owned(), written.dev(), written.ino()));
            }
        }
        self.opts.attrs(&dest, &meta, self.preserve)?;
        Ok(true)
    }
}

fn source_path(root: &Path, path: &Path) -> Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(checked(root, parent)?.join(name)),
        _ => Ok(root.to_owned()),
    }
}

// Detection is based on the decompressed bytes, not on a user-provided
// filename. A gzip-compressed text file is copied as-is, for example.
fn archive(path: &Path, force: bool, output: &Path) -> Result<bool> {
    let mut file = BufReader::new(input(path)?);
    let magic = file.fill_buf()?;
    let decoded: Box<dyn Read> = if magic.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::MultiGzDecoder::new(file))
    } else if magic.starts_with(b"BZh") {
        Box::new(bzip2::read::MultiBzDecoder::new(file))
    } else if magic.starts_with(b"\xfd7zXZ\0") {
        Box::new(lzma_rust2::XzReader::new(file, true))
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Box::new(ruzstd::decoding::StreamingDecoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut bytes = BufReader::new(decoded);
    let mut header = [0u8; 512];
    if let Err(e) = bytes.read_exact(&mut header) {
        if e.kind() == io::ErrorKind::UnexpectedEof && !force {
            return Ok(false);
        }
        return Err(e.into());
    }
    let actual = header
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                *b as u32
            }
        })
        .sum::<u32>();
    if !tar::Header::from_byte_slice(&header)
        .cksum()
        .is_ok_and(|v| v == actual)
        && header != [0; 512]
    {
        ensure!(!force, "ADD --unpack expected a tar archive");
        return Ok(false);
    }
    let mut stream = header.as_slice().chain(bytes);
    layers::unpack_context(&mut stream, output)?;
    io::copy(&mut stream, &mut io::sink())?;
    Ok(true)
}

// Network ADD is opt-in by immutable digest, with no implicit HTTP fallback,
// credential forwarding or redirects. Never extract a URL unless requested.
fn fetch(raw: &str, sum: &str, tmp: &Path) -> Result<PathBuf> {
    let url = reqwest::Url::parse(raw)?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "ADD requires HTTPS without embedded credentials"
    );
    let name = url
        .path_segments()
        .and_then(|mut p| p.next_back())
        .filter(|s| !matches!(*s, "" | "." | ".."))
        .unwrap_or("download");
    let path = tmp.join(name);
    registry::distribution::blocking(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            ensure!(
                graviola::util::is_cpu_supported(),
                "Unsupported CPU for TLS"
            );
            let _ = rustls_graviola::default_provider().install_default();
        }
        let client = reqwest::blocking::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .build()?;
        let mut response = client
            .get(url)
            .send()
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success(),
            "ADD returned HTTP {}",
            response.status()
        );
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 128 * 1024];
        loop {
            let n = response.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            output.write_all(&buf[..n])?;
        }
        ensure!(
            format!("{:x}", hash.finalize()) == sum,
            "ADD checksum mismatch"
        );
        Ok(path)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply(
    source: &Path,
    root: &Path,
    ignore: Option<&compose::context::Ignore>,
    cwd: &str,
    op: &str,
    flags: &[String],
    paths: &[String],
    dest: &str,
) -> Result<()> {
    let add = op == "ADD";
    ensure!(add || op == "COPY", "Expected COPY or ADD");
    ensure!(
        !paths.is_empty() && !dest.is_empty(),
        "Missing transfer arguments"
    );
    let opts = Options::parse(flags, root, add)?;
    let dst = relative(cwd, dest)?;
    let target = safe_target(root, &dst)?;
    let folder = dest.ends_with('/') || target.is_dir();
    let base = root
        .parent()
        .and_then(Path::to_str)
        .context("Missing private build directory")?;
    let remote = paths
        .iter()
        .any(|s| s.contains("://") || s.starts_with("git@"));
    let download;
    let (source, ignore, patterns) = if remote {
        ensure!(
            add && paths.len() == 1,
            "A remote ADD needs a single source"
        );
        let hash = opts
            .digest
            .as_deref()
            .context("Remote ADD requires --checksum=sha256:HEX")?;
        download = Stage::new(base)?;
        let file = fetch(&paths[0], hash, &download.0)?;
        let name = file
            .file_name()
            .context("Missing URL filename")?
            .to_str()
            .context("Invalid URL filename")?
            .to_owned();
        (download.0.as_path(), None, vec![name])
    } else {
        ensure!(opts.digest.is_none(), "--checksum requires an HTTPS ADD");
        (source, ignore, paths.to_vec())
    };
    let mut copy = Transfer {
        source,
        root,
        ignore,
        opts: &opts,
        preserve: ignore.is_none(),
        links: BTreeMap::new(),
    };
    let mut selected = Vec::new();
    for raw in patterns {
        let pattern = local(&raw)?;
        let start = match raw.split_once("/./") {
            Some((prefix, _)) if opts.parents => {
                local(if prefix.is_empty() { "/" } else { prefix })?
                    .components()
                    .count()
            }
            _ => 0,
        };
        let sources = if remote {
            vec![pattern]
        } else {
            copy.matches(&pattern)?
        };
        for src in sources {
            selected.push((src, start));
        }
    }
    ensure!(
        folder || selected.len() == 1,
        "Multiple transfer sources require a directory"
    );
    let mut any = false;
    for (src, start) in selected {
        let path = source_path(source, &src)?;
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Missing source {}", src.display()))?;
        let name = src.file_name().map(Path::new).unwrap_or(Path::new(""));
        if opts.excludes(name) || (!meta.is_dir() && copy.ignored(&src)) {
            continue;
        }
        if add && meta.is_file() && opts.unpack.unwrap_or(!remote) {
            let temp = Stage::new(base)?;
            let tree = temp.0.join("archive");
            if archive(&path, opts.unpack == Some(true), &tree)? {
                let mut unpacked = Transfer {
                    source: &tree,
                    root,
                    ignore: None,
                    opts: &opts,
                    preserve: true,
                    links: BTreeMap::new(),
                };
                any |= unpacked.copy(Path::new(""), &dst, Path::new(""), 0)?;
                continue;
            }
        }
        let target = if opts.parents {
            dst.join(src.components().skip(start).collect::<PathBuf>())
        } else if folder && !meta.is_dir() {
            dst.join(name)
        } else {
            dst.clone()
        };
        let within = if meta.is_dir() { Path::new("") } else { name };
        any |= copy.copy(&src, &target, within, 0)?;
    }
    ensure!(any, "All transfer sources excluded");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(temp: &Stage, op: &str, flags: &[&str], source: &str, dest: &str) -> Result<()> {
        let source_root = temp.0.join("source");
        let target = temp.0.join("target");
        fs::create_dir_all(&target)?;
        let flags = flags.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        apply(
            &source_root,
            &target,
            None,
            "/work",
            op,
            &flags,
            &[source.to_owned()],
            dest,
        )
    }
    #[test]
    fn file_selection_permissions_and_parent_pivot() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let source = temp.0.join("source");
        let target = temp.0.join("target");
        fs::create_dir_all(source.join("pkg/bin"))?;
        for f in ["start.sh", "args.txt", "stop.sh", "skip.sh"] {
            fs::write(source.join("pkg/bin").join(f), f)?;
        }
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        run(
            &temp,
            "COPY",
            &[
                "--parents",
                "--chmod=u=rwx,go=rx",
                "--exclude=skip.sh",
                &format!("--chown={uid}:{gid}"),
            ],
            "pkg/./bin/*.sh",
            "./",
        )?;
        let copied = target.join("work/bin");
        assert_eq!(fs::read(copied.join("start.sh"))?, b"start.sh");
        let m = fs::metadata(copied.join("stop.sh"))?;
        assert_eq!((m.uid(), m.gid(), m.mode() & 0o777), (uid, gid, 0o755));
        assert!(!copied.join("skip.sh").exists());
        assert!(!copied.join("args.txt").exists());
        run(
            &temp,
            "COPY",
            &["--exclude=**/*.sh", "--chmod=u=rwX,g=rX,o="],
            "pkg",
            "/backup",
        )?;
        assert!(target.join("backup/bin/args.txt").exists());
        assert!(!target.join("backup/bin/stop.sh").exists());
        assert_eq!(mode("a+X", 0o640, false)?, 0o640);
        assert_eq!(mode("a+X", 0o640, true)?, 0o751);
        assert!(mode("077777", 0o644, false).is_err());
        Ok(())
    }

    fn packed(bad: bool) -> Result<Vec<u8>> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_uid(unsafe { libc::geteuid() }.into());
        header.set_gid(unsafe { libc::getegid() }.into());
        header.set_mode(0o640);
        header.set_mtime(1);
        if bad {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_link_name("../../outside")?;
            builder.append_data(&mut header, "a", io::empty())?;
            header.set_entry_type(tar::EntryType::Regular);
        }
        header.set_size(3);
        builder.append_data(&mut header, "a/data", &b"abc"[..])?;
        Ok(builder.into_inner()?)
    }
    #[test]
    fn add_detects_by_content_and_can_keep_raw_archives() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let source = temp.0.join("source");
        let target = temp.0.join("target");
        fs::create_dir(&source)?;
        let data = packed(false)?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&data)?;
        let compressed = gz.finish()?;
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(&data)?;
        for bytes in [data.clone(), compressed, bz.finish()?] {
            fs::write(source.join("plain"), &bytes)?;
            run(&temp, "ADD", &[], "plain", "/into/")?;
            assert_eq!(fs::read(target.join("into/a/data"))?, b"abc");
            run(&temp, "ADD", &["--unpack=false"], "plain", "/kept")?;
            assert_eq!(fs::read(target.join("kept"))?, bytes);
            run(&temp, "COPY", &[], "plain", "/copy")?;
            assert_eq!(fs::read(target.join("copy"))?, bytes);
        }
        fs::write(source.join("not-an-archive.tar"), "plain text")?;
        run(&temp, "ADD", &[], "not-an-archive.tar", "/text")?;
        assert_eq!(fs::read(target.join("text"))?, b"plain text");
        assert!(
            run(
                &temp,
                "ADD",
                &["--unpack=true"],
                "not-an-archive.tar",
                "/fail"
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn no_archive_or_path_escape_and_no_implicit_download() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let source = temp.0.join("source");
        let target = temp.0.join("target");
        fs::create_dir(&source)?;
        fs::create_dir(&target)?;
        fs::create_dir(temp.0.join("outside"))?;
        fs::write(source.join("unsafe"), packed(true)?)?;
        symlink("../outside", source.join("link"))?;
        symlink("../outside", target.join("link"))?;
        for (src, dest) in [
            ("../outside", "/tmp"),
            ("link/data", "/tmp"),
            ("unsafe", "/link/data"),
            ("unsafe", "/../outside/data"),
            ("unsafe", "/.wh.forbidden"),
        ] {
            assert!(run(&temp, "COPY", &[], src, dest).is_err());
        }
        assert!(run(&temp, "ADD", &[], "unsafe", "/tmp").is_err());
        assert!(run(&temp, "ADD", &[], "https://example.invalid/asset", "/x").is_err());
        assert!(
            run(
                &temp,
                "ADD",
                &[&format!("--checksum=sha256:{}", "a".repeat(64))],
                "http://example.invalid/asset",
                "/x"
            )
            .is_err()
        );
        assert!(!temp.0.join("outside/data").exists());
        assert!(run(&temp, "COPY", &["--bogus"], "unsafe", "/tmp").is_err());
        Ok(())
    }
}

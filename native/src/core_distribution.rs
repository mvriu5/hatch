//! OCI Distribution v2 transfers. Each repository has a scoped TLS client.
//! Cache publication happens only after verification of size and SHA-256.
use super::*;
use reqwest::{
    Method, StatusCode, Url,
    blocking::{Client, Response},
    header,
};
use sha2::{Digest, Sha256};
use std::io::Seek;

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
const LIMIT: u64 = 16 * 1024 * 1024;

pub fn blocking<T: Send>(f: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    // reqwest::blocking owns a Tokio runtime. Do not nest it in the CLI runtime.
    std::thread::scope(|s| {
        s.spawn(f)
            .join()
            .map_err(|_| anyhow::anyhow!("Registry worker stopped"))?
    })
}
fn client() -> Result<Client> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        ensure!(
            graviola::util::is_cpu_supported(),
            "CPU unsupported by registry TLS provider"
        );
        let _ = rustls_graviola::default_provider().install_default();
    }
    let mut builder = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("hatch/", env!("CARGO_PKG_VERSION")));
    if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
        for cert in reqwest::Certificate::from_pem_bundle(&fs::read(path)?)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

fn parse(repo: &str) -> Result<(&str, &str)> {
    let (name, reference) = if let Some((name, hash)) = repo.split_once('@') {
        ensure!(
            hash.strip_prefix("sha256:").is_some_and(identity::full_id),
            "Invalid digest"
        );
        (name.split_once(':').map_or(name, |x| x.0), hash)
    } else if let Some((name, tag)) = repo.split_once(':') {
        ensure!(
            !tag.is_empty()
                && !tag.starts_with(['.', '-'])
                && tag.len() <= 128
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "Invalid image tag"
        );
        (name, tag)
    } else {
        (repo, "latest")
    };
    ensure!(
        name.split('/').all(|s| !s.is_empty()
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))),
        "Invalid repository"
    );
    Ok((name, reference))
}
fn body(res: Response, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    res.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "Oversized registry metadata");
    Ok(bytes)
}
fn success(res: Response) -> Result<Response> {
    ensure!(res.status().is_success(), "Registry HTTP {}", res.status());
    Ok(res)
}
fn send(request: reqwest::blocking::RequestBuilder) -> Result<Response> {
    Ok(request.send().map_err(reqwest::Error::without_url)?)
}
struct Registry {
    http: Client,
    base: Url,
    auth: Option<String>,
}
fn trusted(base: &Url, realm: &Url) -> bool {
    realm.scheme() == "https"
        && realm.username().is_empty()
        && realm.password().is_none()
        && (base.origin() == realm.origin()
            || (base.host_str() == Some("registry-1.docker.io")
                && base.port().is_none()
                && realm.host_str() == Some("auth.docker.io")
                && realm.port().is_none()))
}
impl Registry {
    fn new(host: &str, name: &str) -> Result<Self> {
        let target = match super::host(host)? {
            HUB => "registry-1.docker.io",
            h => h,
        };
        let mut base = Url::parse(&format!("https://{target}/v2/"))?;
        if !name.is_empty() {
            base = base.join(&format!("{name}/"))?;
        }
        Ok(Self {
            http: client()?,
            base,
            auth: None,
        })
    }
    fn request(&self, method: Method, url: Url) -> reqwest::blocking::RequestBuilder {
        let local = url.origin() == self.base.origin();
        let mut req = self
            .http
            .request(method, url)
            .header(header::ACCEPT, ACCEPT);
        if local && let Some(auth) = &self.auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        req
    }
    fn negotiate(
        &mut self,
        method: Method,
        route: &str,
        credential: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Response> {
        let url = self.base.join(route)?;
        let res = send(self.request(method.clone(), url.clone()))?;
        if res.status() != StatusCode::UNAUTHORIZED {
            if scope.is_none() && credential.is_some() {
                anyhow::bail!("Registry did not issue an authentication challenge");
            }
            return Ok(res);
        }
        let challenge = res
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .context("No registry challenge")?
            .to_str()?;
        let (scheme, fields) = challenge
            .split_once(' ')
            .context("Invalid authentication challenge")?;
        self.auth = if scheme.eq_ignore_ascii_case("basic") {
            Some(format!(
                "Basic {}",
                credential.context("Registry login required")?
            ))
        } else {
            ensure!(
                scheme.eq_ignore_ascii_case("bearer"),
                "Unsupported authentication scheme"
            );
            let field = |key: &str| {
                fields
                    .split(',')
                    .find_map(|s| s.trim().strip_prefix(key))
                    .map(|v| v.trim_matches('"'))
            };
            let mut realm = Url::parse(field("realm=").context("Missing token service")?)?;
            ensure!(realm.scheme() == "https", "HTTPS token service required");
            if let Some(service) = field("service=") {
                realm.query_pairs_mut().append_pair("service", service);
            }
            if let Some(scope) = scope {
                realm.query_pairs_mut().append_pair("scope", scope);
            }
            let mut req = self.http.get(realm.clone());
            if let Some(value) = credential {
                ensure!(
                    trusted(&self.base, &realm),
                    "Refusing to send credentials to external token service"
                );
                req = req.header(header::AUTHORIZATION, format!("Basic {value}"));
            }
            let response: Value =
                serde_json::from_slice(&body(success(send(req)?)?, 1024 * 1024)?)?;
            let token = response["token"]
                .as_str()
                .or_else(|| response["access_token"].as_str())
                .context("Missing registry token")?;
            Some(format!("Bearer {token}"))
        };
        send(self.request(method, url))
    }
    fn fetch(&self, hash: &str, offset: u64) -> Result<Response> {
        let mut url = self.base.join(&format!("blobs/sha256:{hash}"))?;
        for _ in 0..6 {
            let mut req = self.request(Method::GET, url.clone());
            if offset != 0 {
                req = req.header(header::RANGE, format!("bytes={offset}-"));
            }
            let res = send(req)?;
            if !res.status().is_redirection() {
                return success(res);
            }
            url = url.join(
                res.headers()
                    .get(header::LOCATION)
                    .context("Missing redirect URL")?
                    .to_str()?,
            )?;
            ensure!(
                url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
                "Invalid redirect"
            );
        }
        anyhow::bail!("Too many layer redirects")
    }
    fn blob(&self, dir: &Path, d: &Value) -> Result<()> {
        let hash = image::digest(d)?;
        let size = d["size"].as_u64().context("Missing size")?;
        let locks = cache::dir().join("locks");
        mkdir(&locks)?;
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(locks.join(&hash[..2]))?;
        lock.lock()?;
        let dest = dir.join(hash);
        if dest.is_file() && verified(&dest, hash, size).is_ok() {
            return Ok(());
        }
        let tmp = Stage::new(dir.to_str().context("Invalid cache")?)?;
        let path = tmp.0.join("partial");
        let mut out = File::create(&path)?;
        for attempt in 0..3 {
            let offset = out.metadata()?.len();
            let res = self.fetch(hash, offset)?;
            let start = if res.status() == StatusCode::PARTIAL_CONTENT {
                ensure!(
                    res.headers()
                        .get(header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|s| s.starts_with(&format!("bytes {offset}-"))),
                    "Invalid range"
                );
                offset
            } else {
                out.set_len(0)?;
                out.rewind()?;
                0
            };
            let result = std::io::copy(&mut res.take((size - start).saturating_add(1)), &mut out);
            let len = out.metadata()?.len();
            ensure!(len <= size, "Oversized layer");
            if len == size {
                break;
            }
            if attempt == 2 {
                result?;
                anyhow::bail!("Incomplete layer");
            }
        }
        verified(&path, hash, size)?;
        fs::rename(path, dest)?;
        Ok(())
    }
}
pub(in crate::core) fn verified(path: &Path, hash: &str, size: u64) -> Result<File> {
    let mut file = File::open(path)?;
    ensure!(file.metadata()?.len() == size, "Layer size mismatch");
    let mut sha = Sha256::new();
    std::io::copy(&mut file, &mut sha)?;
    ensure!(
        format!("{:x}", sha.finalize()) == hash,
        "Blob digest mismatch"
    );
    file.rewind()?;
    Ok(file)
}
pub fn check_login(h: &str, value: &str) -> Result<()> {
    success(Registry::new(h, "")?.negotiate(Method::GET, "", Some(value), None)?)?;
    Ok(())
}
fn manifest(res: Response, reference: &str) -> Result<(Value, Vec<u8>, String)> {
    let bytes = body(success(res)?, LIMIT)?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if let Some(expected) = reference.strip_prefix("sha256:") {
        ensure!(hash == expected, "Manifest digest mismatch");
    }
    Ok((serde_json::from_slice(&bytes)?, bytes, hash))
}
pub fn download(
    h: &str,
    repo: &str,
    layout: &Path,
    layers: &Path,
    supplied: Option<&str>,
) -> Result<()> {
    let (name, reference) = parse(repo)?;
    let stored = if supplied.is_none() { basic(h)? } else { None };
    let mut registry = Registry::new(h, name)?;
    let res = registry.negotiate(
        Method::GET,
        &format!("manifests/{reference}"),
        supplied.or(stored.as_deref()),
        Some(&format!("repository:{name}:pull")),
    )?;
    let (mut index, mut bytes, mut hash) = manifest(res, reference)?;
    if index["manifests"].is_array() {
        let d = image::select(&index, None)?;
        let id = format!("sha256:{}", image::digest(d)?);
        let req = registry.request(Method::GET, registry.base.join(&format!("manifests/{id}"))?);
        (index, bytes, hash) = manifest(send(req)?, &id)?;
    }
    let dir = layers.join("sha256");
    mkdir(&dir)?;
    let mut parts = index["layers"]
        .as_array()
        .context("Missing layer list")?
        .iter()
        .collect::<Vec<_>>();
    ensure!(
        parts.len() <= 1024 && index["config"]["size"].as_u64().is_some_and(|n| n <= LIMIT),
        "Invalid image config"
    );
    parts.push(&index["config"]);
    for chunk in parts.chunks(4) {
        std::thread::scope(|s| -> Result<()> {
            let jobs = chunk
                .iter()
                .map(|part| s.spawn(|| registry.blob(&dir, part)))
                .collect::<Vec<_>>();
            for task in jobs {
                task.join()
                    .map_err(|_| anyhow::anyhow!("Layer worker stopped"))??;
            }
            Ok(())
        })?;
    }
    mkdir(layout)?;
    let tmp = layout.join("manifest");
    fs::write(&tmp, &bytes)?;
    fs::rename(tmp, dir.join(&hash))?;
    write(
        &layout.join("oci-layout"),
        &json!({"imageLayoutVersion":"1.0.0"}),
    )?;
    write(
        &layout.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[{
            "mediaType":index["mediaType"], "digest":format!("sha256:{hash}"),"size":bytes.len(),
            "annotations":{"org.opencontainers.image.ref.name":"core"}
        }]}),
    )
}
pub fn upload(h: &str, repo: &str, hash: &str, layers: &Path) -> Result<()> {
    let (name, tag) = parse(repo)?;
    ensure!(!tag.contains(':'), "Push requires a tag");
    let dir = layers.join("sha256");
    ensure!(identity::full_id(hash), "Invalid manifest digest");
    let raw =
        fs::read(dir.join(hash)).context("Manifest evicted. Pull the original image again")?;
    ensure!(
        format!("{:x}", Sha256::digest(&raw)) == hash,
        "Manifest digest mismatch"
    );
    let index: Value = serde_json::from_slice(&raw)?;
    let mut registry = Registry::new(h, name)?;
    let parts = index["layers"]
        .as_array()
        .context("Invalid manifest")?
        .iter()
        .chain([&index["config"]]);
    for part in parts {
        let hash = image::digest(part)?;
        let route = format!("blobs/sha256:{hash}");
        let res = if registry.auth.is_none() {
            registry.negotiate(
                Method::HEAD,
                &route,
                basic(h)?.as_deref(),
                Some(&format!("repository:{name}:pull,push")),
            )?
        } else {
            send(registry.request(Method::HEAD, registry.base.join(&route)?))?
        };
        if res.status().is_success() {
            continue;
        }
        ensure!(
            res.status() == StatusCode::NOT_FOUND,
            "Blob lookup failed: {}",
            res.status()
        );
        let size = part["size"].as_u64().context("Missing size")?;
        let file =
            verified(&dir.join(hash), hash, size).context("Missing or invalid cached layer")?;
        let res = success(send(
            registry
                .request(Method::POST, registry.base.join("blobs/uploads/")?)
                .header(header::CONTENT_LENGTH, 0),
        )?)?;
        let mut url = res.url().join(
            res.headers()
                .get(header::LOCATION)
                .context("No upload URL")?
                .to_str()?,
        )?;
        ensure!(
            url.origin() == registry.base.origin(),
            "Cross-registry upload refused"
        );
        url.query_pairs_mut()
            .append_pair("digest", &format!("sha256:{hash}"));
        success(send(
            registry
                .request(Method::PUT, url)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(file),
        )?)?;
    }
    let url = registry.base.join(&format!("manifests/{tag}"))?;
    success(send(
        registry
            .request(Method::PUT, url)
            .header(
                header::CONTENT_TYPE,
                index["mediaType"].as_str().context("Missing media type")?,
            )
            .body(raw),
    )?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn references() {
        assert_eq!(parse("team/image:1.2").unwrap(), ("team/image", "1.2"));
        assert_eq!(parse("image").unwrap(), ("image", "latest"));
        for bad in [
            "../name",
            "s/./bad",
            "x@sha256:ab",
            "//example.com",
            "team/x:y:z",
            "x:",
            "x?query",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn only_trusted_token_origins() {
        let base = Url::parse("https://registry-1.docker.io/v2/").unwrap();
        assert!(trusted(
            &base,
            &Url::parse("https://auth.docker.io/token").unwrap()
        ));
        for bad in [
            "http://auth.docker.io/token",
            "https://auth.docker.io.example/",
            "https://auth.docker.io:4444/token",
        ] {
            assert!(!trusted(&base, &Url::parse(bad).unwrap()));
        }
    }
}

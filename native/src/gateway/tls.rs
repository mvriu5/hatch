//! A private certificate authority that can only sign names below .localhost.
//! Creating it changes no trust store. Trust is a separate, recorded step.
use super::{
    config::{self, Paths},
    names::{Table, hex},
};
use anyhow::{Context, Result, ensure};
use graviola::{
    hashing::{Hash, Sha256},
    signing::ecdsa::{P256, SigningKey},
};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyIdMethod, KeyUsagePurpose, NameConstraints, PublicKeyData,
    SerialNumber, SignatureAlgorithm,
};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};
use time::{Duration, OffsetDateTime};

const CA_DAYS: i64 = 365;
const LEAF_DAYS: i64 = 30;

struct Key {
    inner: SigningKey<P256>,
    public: Vec<u8>,
}
impl Key {
    fn generate() -> Result<Self> {
        Self::wrap(SigningKey::generate().map_err(failed)?)
    }
    fn wrap(inner: SigningKey<P256>) -> Result<Self> {
        let mut buf = [0; 256];
        let spki = inner.to_spki_der(&mut buf).map_err(failed)?;
        // The uncompressed point is the last element of a P-256 SPKI.
        let public = spki[spki.len() - 65..].to_vec();
        ensure!(public[0] == 4, "Unexpected public key");
        Ok(Self { inner, public })
    }
    fn pkcs8(&self) -> Result<Vec<u8>> {
        let mut buf = [0; 512];
        Ok(self.inner.to_pkcs8_der(&mut buf).map_err(failed)?.to_vec())
    }
    fn id(&self) -> Vec<u8> {
        Sha256::hash(&self.public).as_ref()[..20].to_vec()
    }
}
fn failed(e: graviola::Error) -> anyhow::Error {
    anyhow::anyhow!("Cryptographic operation failed: {e:?}")
}
impl PublicKeyData for Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}
impl rcgen::SigningKey for Key {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut buf = [0; 128];
        self.inner
            .sign_asn1::<Sha256>(&[msg], &mut buf)
            .map(<[u8]>::to_vec)
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}
fn serial() -> Result<[u8; 16]> {
    let mut data = [0; 16];
    graviola::random::fill(&mut data).map_err(failed)?;
    data[0] = data[0] & 0x7f | 0x40;
    Ok(data)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Info {
    pub serial: String,
    pub name: String,
    pub sha256: String,
    pub not_after: i64,
}
pub struct Authority {
    pub info: Info,
    params: CertificateParams,
    key: Key,
}
fn authority_params(info: &Info, key: &Key) -> Result<CertificateParams> {
    let mut p = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, info.name.clone());
    p.distinguished_name = name;
    p.not_after = OffsetDateTime::from_unix_timestamp(info.not_after)?;
    p.not_before = p.not_after - Duration::days(CA_DAYS) - Duration::hours(1);
    p.serial_number = Some(SerialNumber::from_slice(&unhex(&info.serial)?));
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.key_identifier_method = KeyIdMethod::PreSpecified(key.id());
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName("localhost".into())],
        excluded_subtrees: vec![],
    });
    Ok(p)
}
fn unhex(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len().is_multiple_of(2) && text.is_ascii(),
        "Invalid hex value"
    );
    (0..text.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?))
        .collect()
}
pub fn exists(paths: &Paths) -> bool {
    paths.tls().join("ca.json").exists()
}
pub fn certificate(paths: &Paths) -> PathBuf {
    paths.tls().join("ca.crt")
}
/// Create a new authority. An existing one moves to a dated folder.
pub fn create(paths: &Paths, rotate: bool) -> Result<Info> {
    ensure!(
        graviola::util::is_cpu_supported(),
        "This CPU lacks instructions required for local HTTPS"
    );
    let dir = paths.tls();
    config::private_dir(&paths.state)?;
    config::private_dir(&dir)?;
    ensure!(
        rotate || !exists(paths),
        "Local HTTPS already has a certificate authority. Use hatch https rotate."
    );
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let key = Key::generate()?;
    let serial = hex(&serial()?);
    let mut info = Info {
        name: format!("Hatch local CA {}", &serial[..8]),
        serial,
        sha256: String::new(),
        not_after: now + CA_DAYS * 86_400,
    };
    let cert = authority_params(&info, &key)?.self_signed(&key)?;
    info.sha256 = hex(Sha256::hash(cert.der()).as_ref());
    if exists(paths) {
        let old = dir.join(format!("previous-{now}"));
        config::private_dir(&old)?;
        // ca.json goes first. Without it the set counts as absent.
        for file in ["ca.json", "ca.crt", "ca.key"] {
            fs::rename(dir.join(file), old.join(file))?;
        }
    }
    config::write_atomic(&dir.join("ca.key"), &key.pkcs8()?)?;
    config::write_atomic(&dir.join("ca.crt"), cert.pem().as_bytes())?;
    config::write_json(&dir.join("ca.json"), &info)?;
    Ok(info)
}
pub fn load(paths: &Paths) -> Result<Authority> {
    let dir = paths.tls();
    let info: Info = config::read_json(&dir.join("ca.json"))?
        .context("Local HTTPS is not set up. Run hatch https init.")?;
    config::private_dir(&dir)?;
    let path = dir.join("ca.key");
    let mode = std::os::unix::fs::MetadataExt::mode(&fs::symlink_metadata(&path)?);
    ensure!(
        mode & 0o077 == 0,
        "Unsafe permissions on {}",
        path.display()
    );
    let key = Key::wrap(SigningKey::from_pkcs8_der(&fs::read(&path)?).map_err(failed)?)?;
    let params = authority_params(&info, &key)?;
    Ok(Authority { info, params, key })
}
impl Authority {
    fn issue(&self, host: &str, now: OffsetDateTime) -> Result<(CertifiedKey, OffsetDateTime)> {
        let key = Key::generate()?;
        let mut p = CertificateParams::new(vec![host.to_owned()])?;
        let mut name = DistinguishedName::new();
        name.push(DnType::OrganizationName, "Hatch local development");
        p.distinguished_name = name;
        p.not_before = now - Duration::hours(1);
        p.not_after = (now + Duration::days(LEAF_DAYS)).min(self.params.not_after);
        ensure!(
            p.not_after > now,
            "The local certificate authority has expired"
        );
        p.serial_number = Some(SerialNumber::from_slice(&serial()?));
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.use_authority_key_identifier_extension = true;
        p.key_identifier_method = KeyIdMethod::PreSpecified(key.id());
        let issuer = Issuer::from_params(&self.params, &self.key);
        let cert = p.signed_by(&key, &issuer)?;
        let secret = PrivatePkcs8KeyDer::from(key.pkcs8()?);
        let signer = rustls_graviola::default_provider()
            .key_provider
            .load_private_key(secret.into())?;
        let chain = vec![CertificateDer::from(cert.der().to_vec())];
        Ok((CertifiedKey::new(chain, signer), p.not_after))
    }
}
type Issued = HashMap<String, (Arc<CertifiedKey>, OffsetDateTime)>;
/// Certificates exist only in memory and only for names in the route table.
pub struct Resolver {
    authority: Authority,
    table: Arc<RwLock<Arc<Table>>>,
    issued: Mutex<Issued>,
}
impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolver")
    }
}
impl Resolver {
    fn find(&self, host: &str, now: OffsetDateTime) -> Option<Arc<CertifiedKey>> {
        if host != super::names::SELF && !self.table.read().unwrap().hosts.contains_key(host) {
            return None;
        }
        let mut issued = self.issued.lock().unwrap();
        if let Some((cert, end)) = issued.get(host)
            && *end - now > Duration::days(LEAF_DAYS / 3)
        {
            return Some(cert.clone());
        }
        match self.authority.issue(host, now) {
            Ok((cert, end)) => {
                let cert = Arc::new(cert);
                issued.insert(host.to_owned(), (cert.clone(), end));
                Some(cert)
            }
            Err(e) => {
                eprintln!("https {host}: {e:#}");
                None
            }
        }
    }
}
impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.find(hello.server_name()?, OffsetDateTime::now_utc())
    }
}
pub fn acceptor(
    paths: &Paths,
    table: Arc<RwLock<Arc<Table>>>,
) -> Result<tokio_rustls::TlsAcceptor> {
    let resolver = Resolver {
        authority: load(paths)?,
        table,
        issued: Mutex::default(),
    };
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config).into())
}

#[cfg(test)]
mod tests {
    use super::super::{
        config::tests::temp,
        names::{Entry, Target, build},
    };
    use super::*;
    #[test]
    fn issue_and_rotate() {
        let t = temp("tls");
        let first = create(&t.0, false).unwrap();
        assert!(create(&t.0, false).is_err());
        let table = build(&[Entry {
            target: Target {
                project: "shop".into(),
                service: "web".into(),
                port: 80,
            },
            aliases: vec![],
        }]);
        let make = || Resolver {
            authority: load(&t.0).unwrap(),
            table: Arc::new(RwLock::new(Arc::new(table.clone()))),
            issued: Mutex::default(),
        };
        let r = make();
        let now = OffsetDateTime::now_utc();
        let cert = r.find("web.shop.localhost", now).unwrap();
        assert!(Arc::ptr_eq(
            &cert,
            &r.find("web.shop.localhost", now + Duration::days(19))
                .unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &cert,
            &r.find("web.shop.localhost", now + Duration::days(21))
                .unwrap()
        ));
        assert!(r.find("other.shop.localhost", now).is_none());
        assert!(r.find("example.com", now).is_none());
        assert!(
            r.find("hatch.localhost", now + Duration::days(CA_DAYS + 1))
                .is_none()
        );
        let second = create(&t.0, true).unwrap();
        assert_ne!(first.sha256, second.sha256);
        assert_eq!(make().authority.info.serial, second.serial);
        fs::set_permissions(
            t.0.tls().join("ca.key"),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap();
        assert!(load(&t.0).is_err());
    }
    /// A complete handshake against the certificate chain, including its limits.
    #[tokio::test]
    async fn handshake() {
        let t = temp("handshake");
        create(&t.0, false).unwrap();
        let table = Arc::new(RwLock::new(Arc::new(Table::default())));
        let server = acceptor(&t.0, table).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        let pem = fs::read(certificate(&t.0)).unwrap();
        use rustls::pki_types::pem::PemObject;
        roots
            .add(CertificateDer::from_pem_slice(&pem).unwrap())
            .unwrap();
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls_graviola::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        for (name, works) in [("hatch.localhost", true), ("unknown.localhost", false)] {
            let (a, b) = tokio::io::duplex(16384);
            let (left, right) = tokio::join!(
                connector.connect(name.try_into().unwrap(), a),
                server.accept(b)
            );
            assert_eq!(left.is_ok() && right.is_ok(), works, "{name}");
        }
    }
}

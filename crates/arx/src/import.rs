//! Repository import: download packages from an upstream apt/yum repo into
//! the local pool — the migration path from aptly/Nexus/reprepro.

use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::scope;

/// Import parameters bundled to keep clippy's `too_many_arguments` happy.
pub struct ImportOpts<'a> {
    pub root: &'a Path,
    pub cfg: &'a Config,
    pub base_url: &'a str,
    pub dist: &'a str,
    pub component: &'a str,
    pub arch: &'a str,
    pub match_name: Option<&'a str>,
    pub limit: Option<usize>,
    /// Allow private upstreams for trusted local CLI imports; the server keeps this false by default.
    pub allow_private: bool,
}

/// Import parameters for upstream yum/dnf repositories.
pub struct YumImportOpts<'a> {
    pub root: &'a Path,
    pub cfg: &'a Config,
    pub base_url: &'a str,
    pub repo: &'a str,
    pub limit: Option<usize>,
    pub strict: bool,
    pub allow_private: bool,
    /// Re-sign imported RPMs with the system `rpmsign` configuration.
    pub resign_rpms: bool,
}

#[derive(Debug)]
struct AptPackageEntry {
    filename: String,
    size: Option<u64>,
    sha256: Option<String>,
}

#[derive(Debug)]
struct YumPackageEntry {
    href: String,
    size: Option<u64>,
    checksum: Option<Checksum>,
}

#[derive(Debug)]
struct Checksum {
    kind: String,
    value: String,
}

fn is_private_or_local_ipv4(ip: std::net::Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
}

fn validated_import_target(
    raw: &str,
    allow_private: bool,
) -> Result<(reqwest::Url, Vec<std::net::SocketAddr>)> {
    let url = reqwest::Url::parse(raw).with_context(|| "invalid import URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("import URL must use http or https")
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("import URL must not contain credentials")
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("import URL must include a host"))?;
    if !allow_private && (host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost")) {
        bail!("import URL must not target localhost")
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("import URL has no usable port"))?;
    let addresses = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("resolving import URL host {host}"))?
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        bail!("import URL host does not resolve")
    }
    for address in &addresses {
        let ip = address.ip();
        let private = match ip {
            IpAddr::V4(ip) => is_private_or_local_ipv4(ip),
            IpAddr::V6(ip) => {
                ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback()
            }
        };
        let mapped_private = match ip {
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_some_and(is_private_or_local_ipv4),
            IpAddr::V4(_) => false,
        };
        if (!allow_private && (private || mapped_private))
            || ip.is_unspecified()
            || ip.is_multicast()
        {
            bail!("import URL resolves to a private or local address")
        }
    }
    Ok((url, addresses))
}

pub(crate) fn validate_import_url(raw: &str, allow_private: bool) -> Result<()> {
    validated_import_target(raw, allow_private).map(|_| ())
}

fn same_origin(left: &reqwest::Url, right: &reqwest::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host() == right.host()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn import_client(base_url: &str, allow_private: bool) -> Result<reqwest::blocking::Client> {
    let (origin, addresses) = validated_import_target(base_url, allow_private)?;
    let redirect_origin = origin.clone();
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            attempt.stop()
        } else if validate_import_url(attempt.url().as_str(), allow_private).is_ok()
            && same_origin(&redirect_origin, attempt.url())
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    let host = origin
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("import URL must include a host"))?;
    reqwest::blocking::Client::builder()
        .resolve_to_addrs(host, &addresses)
        .redirect(redirect_policy)
        .build()
        .context("building import HTTP client")
}

fn parse_apt_package_entries(text: &str, match_name: Option<&str>) -> Vec<AptPackageEntry> {
    let mut entries = Vec::new();
    for paragraph in text.split("\n\n") {
        let mut package = None;
        let mut filename = None;
        let mut size = None;
        let mut sha256 = None;

        for line in paragraph.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            if let Some(p) = line.strip_prefix("Package: ") {
                package = Some(p.trim().to_string());
            } else if let Some(f) = line.strip_prefix("Filename: ") {
                filename = Some(f.trim().to_string());
            } else if let Some(s) = line.strip_prefix("Size: ") {
                size = s.trim().parse::<u64>().ok();
            } else if let Some(s) = line.strip_prefix("SHA256: ") {
                sha256 = Some(s.trim().to_ascii_lowercase());
            }
        }

        let Some(package) = package else {
            continue;
        };
        if match_name.is_some_and(|m| !package.starts_with(m)) {
            continue;
        }
        if let Some(filename) = filename {
            entries.push(AptPackageEntry {
                filename,
                size,
                sha256,
            });
        }
    }
    entries
}

fn attr(tag: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(rest) = tag.split_once(&needle).map(|(_, r)| r) {
            return rest.split(quote).next().map(str::to_string);
        }
    }
    None
}

fn repomd_primary_location(xml: &str) -> Result<String> {
    for block in xml.split("<data ").skip(1) {
        let header = block.split('>').next().unwrap_or(block);
        if attr(header, "type").as_deref() != Some("primary") {
            continue;
        }
        let data = block.split("</data>").next().unwrap_or(block);
        if let Some(location_tag) = data
            .split("<location")
            .nth(1)
            .and_then(|s| s.split('>').next())
        {
            if let Some(href) = attr(location_tag, "href") {
                return Ok(href);
            }
        }
    }
    bail!("could not find primary.xml location in repomd.xml")
}

fn parse_yum_package_entries(xml: &str) -> Vec<YumPackageEntry> {
    let mut entries = Vec::new();
    for block in xml.split("<package").skip(1) {
        let package = block.split("</package>").next().unwrap_or(block);
        let Some(location_tag) = package
            .split("<location")
            .nth(1)
            .and_then(|s| s.split('>').next())
        else {
            continue;
        };
        let Some(href) = attr(location_tag, "href") else {
            continue;
        };
        let size = package
            .split("<size")
            .nth(1)
            .and_then(|s| s.split('>').next())
            .and_then(|tag| attr(tag, "package"))
            .and_then(|s| s.parse::<u64>().ok());
        let checksum = package.split("<checksum").nth(1).and_then(|s| {
            let tag = s.split('>').next().unwrap_or(s);
            let body = s.split_once('>')?.1.split("</checksum>").next()?;
            Some(Checksum {
                kind: attr(tag, "type")?.to_ascii_lowercase(),
                value: body.trim().to_ascii_lowercase(),
            })
        });
        entries.push(YumPackageEntry {
            href,
            size,
            checksum,
        });
    }
    entries
}

fn resolve_repo_url(base: &str, location: &str) -> Result<String> {
    if let Ok(url) = reqwest::Url::parse(location) {
        let base_url = reqwest::Url::parse(base).context("parsing upstream base URL")?;
        if url.scheme() == base_url.scheme()
            && url.host() == base_url.host()
            && url.port_or_known_default() == base_url.port_or_known_default()
        {
            return Ok(location.to_string());
        }
        bail!("repository location must stay on the upstream origin")
    }
    let base = format!("{}/", base.trim_end_matches('/'));
    let url = reqwest::Url::parse(&base)
        .with_context(|| format!("parsing upstream base URL {base}"))?
        .join(location.trim_start_matches('/'))
        .with_context(|| format!("resolving repository location {location}"))?;
    Ok(url.to_string())
}

fn basename_from_location(location: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(location) {
        if let Some(name) = url.path_segments().and_then(|mut s| s.next_back()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    Path::new(location)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| location.to_string())
}

fn decompress_by_location(location: &str, body: &[u8]) -> Result<String> {
    let bytes = if location.ends_with(".gz") {
        crate::createrepo_rs::compression::gzip_decompress(body)
            .context("decompressing gzip metadata")?
    } else if location.ends_with(".xz") {
        let mut out = Vec::new();
        xz2::read::XzDecoder::new(body)
            .read_to_end(&mut out)
            .context("decompressing xz metadata")?;
        out
    } else if location.ends_with(".bz2") {
        let mut out = Vec::new();
        bzip2::read::BzDecoder::new(body)
            .read_to_end(&mut out)
            .context("decompressing bzip2 metadata")?;
        out
    } else if location.ends_with(".zst") {
        zstd::stream::decode_all(body).context("decompressing zstd metadata")?
    } else if location.ends_with(".zck") {
        bail!("zchunk metadata is not supported yet: {location}")
    } else {
        body.to_vec()
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn fetch_text(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    let body = client
        .get(url)
        .send()
        .with_context(|| format!("fetching {url}"))?
        .error_for_status()
        .with_context(|| format!("upstream returned error for {url}"))?
        .bytes()
        .with_context(|| format!("reading {url}"))?;
    decompress_by_location(url, &body)
}

fn fetch_first_existing(
    client: &reqwest::blocking::Client,
    candidates: &[String],
) -> Result<(String, String)> {
    let mut misses = Vec::new();
    for url in candidates {
        match client.get(url).send() {
            Ok(resp) if resp.status().is_success() => {
                let body = resp.bytes().with_context(|| format!("reading {url}"))?;
                let text = decompress_by_location(url, &body)?;
                return Ok((url.clone(), text));
            }
            Ok(resp) => misses.push(format!("{url} -> {}", resp.status())),
            Err(e) => misses.push(format!("{url} -> {e}")),
        }
    }
    bail!(
        "none of the metadata candidates were available: {}",
        misses.join(", ")
    )
}

#[derive(Debug, Default)]
struct AptReleaseIdentity {
    origin: Option<String>,
    label: Option<String>,
    suite: Option<String>,
    codename: Option<String>,
}

fn parse_apt_release_identity(text: &str) -> AptReleaseIdentity {
    let mut identity = AptReleaseIdentity::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Origin" if !value.is_empty() => identity.origin = Some(value.to_string()),
            "Label" if !value.is_empty() => identity.label = Some(value.to_string()),
            "Suite" if !value.is_empty() => identity.suite = Some(value.to_string()),
            "Codename" if !value.is_empty() => identity.codename = Some(value.to_string()),
            _ => {}
        }
    }
    identity
}

fn preserve_apt_release_identity(
    root: &Path,
    cfg: &Config,
    base: &str,
    dist: &str,
    client: &reqwest::blocking::Client,
) -> Result<()> {
    let release_url = format!("{base}/dists/{dist}/Release");
    let text = match fetch_text(client, &release_url) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("warning: could not read upstream apt Release identity ({e:#})");
            return Ok(());
        }
    };
    let identity = parse_apt_release_identity(&text);
    if identity.origin.is_none()
        && identity.label.is_none()
        && identity.suite.is_none()
        && identity.codename.is_none()
    {
        return Ok(());
    }

    let mut next = cfg.clone();
    if let Some(origin) = identity.origin {
        next.apt.release.origin = origin;
    }
    if let Some(label) = identity.label {
        next.apt.release.label = label;
    }
    if let Some(suite) = identity.suite {
        next.apt.release.suite = Some(suite);
    }
    if let Some(codename) = identity.codename {
        next.apt.release.codename = Some(codename);
    }
    next.save(root)?;
    println!("preserved upstream apt Release identity from {release_url}");
    Ok(())
}

fn verify_size(location: &str, expected: Option<u64>, actual: usize) -> Result<()> {
    if let Some(expected) = expected {
        if actual as u64 != expected {
            bail!(
                "{location}: size mismatch (expected {}, got {})",
                expected,
                actual
            );
        }
    }
    Ok(())
}

fn verify_sha256(location: &str, expected: Option<&str>, body: &[u8]) -> Result<()> {
    if let Some(expected) = expected {
        let actual = hex::encode(Sha256::digest(body));
        if actual != expected {
            bail!(
                "{location}: sha256 mismatch (expected {}, got {})",
                expected,
                actual
            );
        }
    }
    Ok(())
}

fn verify_checksum(location: &str, checksum: Option<&Checksum>, body: &[u8]) -> Result<()> {
    if let Some(checksum) = checksum {
        match checksum.kind.as_str() {
            "sha256" => verify_sha256(location, Some(&checksum.value), body)?,
            other => {
                tracing::warn!(%location, kind = %other, "unsupported upstream checksum type, skipping validation")
            }
        }
    }
    Ok(())
}

fn check_existing_package(
    dest: &Path,
    location: &str,
    body: &[u8],
    size: Option<u64>,
    checksum: Option<&Checksum>,
    sha256: Option<&str>,
) -> Result<bool> {
    if !dest.exists() {
        return Ok(false);
    }
    let existing = std::fs::read(dest).with_context(|| format!("reading {}", dest.display()))?;
    verify_size(location, size, existing.len())?;
    verify_sha256(location, sha256, &existing)?;
    verify_checksum(location, checksum, &existing)?;
    if existing == body {
        tracing::info!(file = %dest.display(), "already exists with identical content, skipping");
        return Ok(true);
    }
    bail!(
        "{} already exists but differs from upstream package {}",
        dest.display(),
        location
    );
}

fn write_verified_package(
    dest: &Path,
    location: &str,
    body: &[u8],
    size: Option<u64>,
    checksum: Option<&Checksum>,
    sha256: Option<&str>,
) -> Result<bool> {
    verify_size(location, size, body.len())?;
    verify_sha256(location, sha256, body)?;
    verify_checksum(location, checksum, body)?;

    if check_existing_package(dest, location, body, size, checksum, sha256)? {
        return Ok(false);
    }

    std::fs::write(dest, body).with_context(|| format!("writing {}", dest.display()))?;
    Ok(true)
}

fn rpm_arch_from_file(path: &Path) -> Result<String> {
    let mut reader = crate::createrepo_rs::rpm::RpmReader::open(path)
        .with_context(|| format!("opening rpm {}", path.display()))?;
    let package = reader
        .read_package()
        .with_context(|| format!("reading rpm metadata from {}", path.display()))?;
    Ok(scope::validate_scope_name(&package.arch, "yum arch")?.to_string())
}

fn rpm_is_signed_from_file(path: &Path) -> Result<bool> {
    let reader = crate::createrepo_rs::rpm::RpmReader::open(path)
        .with_context(|| format!("opening rpm {}", path.display()))?;
    Ok(reader.is_signed())
}

fn run_rpmsign_resign(path: &Path) -> Result<()> {
    let status = Command::new("rpmsign")
        .arg("--resign")
        .arg(path)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("running rpmsign --resign for {}", path.display()))?;
    if !status.success() {
        bail!(
            "rpmsign --resign failed with status {status} for {}",
            path.display()
        );
    }
    Ok(())
}

fn write_verified_rpm_to_arch_dir(
    repo_dir: &Path,
    name: &str,
    location: &str,
    body: &[u8],
    size: Option<u64>,
    checksum: Option<&Checksum>,
    resign_rpms: bool,
) -> Result<bool> {
    verify_size(location, size, body.len())?;
    verify_checksum(location, checksum, body)?;

    let tmp = repo_dir.join(format!(".{name}.incoming-import"));
    if tmp.exists() {
        std::fs::remove_file(&tmp).with_context(|| format!("removing stale {}", tmp.display()))?;
    }
    std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;

    let result = (|| {
        let arch = rpm_arch_from_file(&tmp)?;
        let arch_dir = repo_dir.join(arch);
        let dest = arch_dir.join(name);
        if resign_rpms && dest.exists() {
            bail!(
                "{} already exists; refusing to replace an RPM during re-signing; use a new yum component or repository",
                dest.display()
            );
        }
        if !resign_rpms && check_existing_package(&dest, location, body, size, checksum, None)? {
            std::fs::remove_file(&tmp)
                .with_context(|| format!("removing duplicate {}", tmp.display()))?;
            return Ok(false);
        }
        if resign_rpms {
            run_rpmsign_resign(&tmp)?;
            if !rpm_is_signed_from_file(&tmp)? {
                bail!(
                    "rpmsign --resign completed but {} is still unsigned",
                    tmp.display()
                );
            }
        }
        std::fs::create_dir_all(&arch_dir)
            .with_context(|| format!("creating {}", arch_dir.display()))?;
        std::fs::rename(&tmp, &dest)
            .with_context(|| format!("moving {} to {}", tmp.display(), dest.display()))?;
        Ok(true)
    })();

    if result.is_err() && tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Import packages from an upstream apt repository.
pub fn import_apt(opts: &ImportOpts) -> Result<usize> {
    let ImportOpts {
        root,
        cfg,
        base_url,
        dist,
        component,
        arch,
        match_name,
        limit,
        allow_private,
    } = *opts;
    let dist = scope::validate_scope_name(dist, "apt dist")?;
    let component = scope::validate_scope_name(component, "apt component")?;
    let arch = scope::validate_scope_name(arch, "apt arch")?;
    let base = base_url.trim_end_matches('/');
    let prefix = format!("{base}/dists/{dist}/{component}/binary-{arch}/Packages");
    let client = import_client(base_url, allow_private)?;
    preserve_apt_release_identity(root, cfg, base, dist, &client)?;
    let (_metadata_url, text) = fetch_first_existing(
        &client,
        &[
            format!("{prefix}.gz"),
            format!("{prefix}.xz"),
            format!("{prefix}.bz2"),
            prefix,
        ],
    )?;

    let entries = parse_apt_package_entries(&text, match_name);
    if entries.is_empty() {
        bail!("no packages found");
    }

    let dir = cfg.checked_apt_pool_root(root)?.join(component);
    std::fs::create_dir_all(&dir)?;
    let mut imported = 0usize;
    for entry in &entries {
        if let Some(n) = limit {
            if imported >= n {
                break;
            }
        }
        let url = match resolve_repo_url(base, &entry.filename) {
            Ok(url) => url,
            Err(error) => {
                eprintln!("warning: skipping {}: {error:#}", entry.filename);
                continue;
            }
        };
        let name = basename_from_location(&entry.filename);
        let dest = dir.join(&name);
        let body = client
            .get(&url)
            .send()
            .with_context(|| format!("downloading {url}"))?
            .error_for_status()?
            .bytes()
            .context("reading body")?;
        if write_verified_package(
            &dest,
            &entry.filename,
            &body,
            entry.size,
            None,
            entry.sha256.as_deref(),
        )? {
            println!("imported {name}");
            imported += 1;
        }
    }
    Ok(imported)
}

/// Import packages from an upstream yum/dnf repository.
pub fn import_yum(opts: &YumImportOpts<'_>) -> Result<usize> {
    let YumImportOpts {
        root,
        cfg,
        base_url,
        repo,
        limit,
        strict,
        allow_private,
        resign_rpms,
    } = *opts;
    let repo = scope::validate_scope_name(repo, "yum repo")?;
    let base = base_url.trim_end_matches('/');
    let client = import_client(base_url, allow_private)?;
    let repomd_url = format!("{base}/repodata/repomd.xml");
    let repomd = fetch_text(&client, &repomd_url)?;
    let primary_location = repomd_primary_location(&repomd)?;
    let primary_url = resolve_repo_url(base, &primary_location)?;
    let primary = fetch_text(&client, &primary_url)?;
    let entries = parse_yum_package_entries(&primary);
    if entries.is_empty() {
        bail!("no packages found");
    }

    let repo_dir = cfg.checked_yum_base(root)?.join(repo);
    std::fs::create_dir_all(&repo_dir)?;
    let mut imported = 0usize;
    let mut skipped = Vec::new();
    for entry in &entries {
        if let Some(n) = limit {
            if imported >= n {
                break;
            }
        }
        let url = match resolve_repo_url(base, &entry.href) {
            Ok(url) => url,
            Err(error) => {
                eprintln!("warning: skipping {}: {error:#}", entry.href);
                continue;
            }
        };
        let name = basename_from_location(&entry.href);
        let result = (|| -> Result<bool> {
            let body = client
                .get(&url)
                .send()
                .with_context(|| format!("downloading {url}"))?
                .error_for_status()?
                .bytes()
                .context("reading rpm body")?;
            write_verified_rpm_to_arch_dir(
                &repo_dir,
                &name,
                &entry.href,
                &body,
                entry.size,
                entry.checksum.as_ref(),
                resign_rpms,
            )
        })();

        match result {
            Ok(true) => {
                println!("imported {name}");
                imported += 1;
            }
            Ok(false) => {}
            Err(err) => {
                let reason = format!("{} ({url}): {err:#}", entry.href);
                tracing::warn!(
                    location = %entry.href,
                    url = %url,
                    error = %err,
                    "skipping invalid yum package entry"
                );
                skipped.push(reason);
            }
        }
    }
    if !skipped.is_empty() {
        eprintln!(
            "WARNING: skipped {} invalid yum metadata entr{} during import:",
            skipped.len(),
            if skipped.len() == 1 { "y" } else { "ies" }
        );
        for reason in &skipped {
            eprintln!("  - {reason}");
        }
        eprintln!("  (use --strict to fail instead of accepting this package delta)");
    }
    if strict && !skipped.is_empty() {
        bail!(
            "strict yum import refused {} invalid metadata entr{}: {}",
            skipped.len(),
            if skipped.len() == 1 { "y" } else { "ies" },
            skipped.join("; ")
        );
    }
    Ok(imported)
}

#[cfg(test)]
mod tests {
    use super::{decompress_by_location, import_client};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn decompresses_zstd_metadata() {
        let source = b"<metadata/>";
        let compressed = zstd::stream::encode_all(&source[..], 0).unwrap();
        assert_eq!(
            decompress_by_location("repodata/primary.xml.zst", &compressed).unwrap(),
            "<metadata/>"
        );
    }

    #[test]
    fn import_client_stops_private_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let bytes_read = stream.read(&mut request).unwrap();
            assert!(bytes_read > 0);
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/private\r\nContent-Length: 0\r\n\r\n",
                        addr.port()
                    )
                    .as_bytes(),
                )
                .unwrap();
        });

        let request_url = format!("http://{addr}");
        let response = import_client("http://198.51.100.1", false)
            .unwrap()
            .get(&request_url)
            .send()
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        server.join().unwrap();
    }
}

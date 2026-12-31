//! Native, pure-Rust `.apk` (Alpine Linux) builder.
//!
//! An `.apk` is a gzip-compressed tar archive containing a `.PKGINFO` metadata
//! file and the installed files at their destination paths. The format is
//! simpler than `.deb`/`.rpm` — no control archive, no cpio payload.
//!
//! Reference: https://wiki.alpinelinux.org/wiki/Apk_spec

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::manifest::Manifest;

/// Build an `.apk` for `manifest`, writing it into `out_dir`.
///
/// An apk is two gzip streams, one after the other: a control tar with the
/// metadata and scripts, and a data tar with the files.
pub fn build_apk(manifest: &Manifest, out_dir: &Path) -> Result<PathBuf> {
    let payload = crate::expand_payload(manifest)?;
    let arch = apk_arch(&manifest.arch)?;
    let epoch = crate::resolve_source_epoch();
    let mut paths =
        (payload.files.iter().map(|f| &f.rel)).chain(payload.dirs.iter().map(|d| &d.rel));
    if let Some(path) = paths.find(|path| path.starts_with('.')) {
        // apk takes it for metadata and would silently leave it out.
        return Err(crate::Unsupported(format!(
            "apk cannot install /{path}: the name starts with a dot"
        ))
        .into());
    }

    let data = build_data(&payload, epoch).context("building apk data")?;
    // apk installs no files at all when the size is 0, yet reports success.
    let size: usize = payload.files.iter().map(|f| f.data.len()).sum();
    let pkginfo = render_pkginfo(manifest, arch, size.max(1), &data)?;
    let mut body = build_control(manifest, &pkginfo, epoch).context("building apk control")?;
    body.extend(data);

    // APK naming: <name>-<version>-r0.<arch>.apk
    let filename = format!("{}-{}-r0.{}.apk", manifest.name, manifest.version, arch);
    crate::write_package(out_dir, &filename, |path| Ok(std::fs::write(path, &body)?))
}

fn build_control(manifest: &Manifest, pkginfo: &str, epoch: u32) -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    append_file(&mut tar, ".PKGINFO", pkginfo.as_bytes(), 0o644, epoch)?;
    for (name, script) in [
        (".pre-install", &manifest.scripts.preinst),
        (".post-install", &manifest.scripts.postinst),
        (".pre-deinstall", &manifest.scripts.prerm),
        (".post-deinstall", &manifest.scripts.postrm),
    ] {
        if let Some(path) = script {
            let script = std::fs::read(path).with_context(|| format!("reading script {path}"))?;
            append_file(&mut tar, name, &script, 0o755, epoch)?;
        }
    }
    let mut bytes = tar.into_inner()?;
    // Both streams are read as one tar, so drop the two blocks that mark the end.
    bytes.truncate(bytes.len() - 1024);
    gzip(&bytes)
}

fn build_data(payload: &crate::ExpandedPayload, epoch: u32) -> Result<Vec<u8>> {
    use sha1::{Digest, Sha1};

    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    for dir in &payload.dirs {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(dir.mode);
        header.set_size(0);
        header.set_mtime(epoch as u64);
        tar.append_data(&mut header, &dir.rel, std::io::empty())
            .with_context(|| format!("appending dir {}", dir.rel))?;
    }
    for file in &payload.files {
        // apk wants a checksum before each file. `append_pax_extensions` leaves the mode
        // empty, which apk rejects, so write the records here.
        let checksum = format!("{:x}", Sha1::digest(&file.data));
        let mut records = pax_record("APK-TOOLS.checksum.SHA1", &checksum);
        // A tar header holds 100 bytes of path. A longer one belongs in the same records:
        // the tar crate would put a header of its own between the checksum and the file.
        let mut name = file.rel.as_str();
        if name.len() > 100 {
            records.push_str(&pax_record("path", name));
            name = "long-path";
        }
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::XHeader);
        header.set_mode(0o644);
        header.set_size(records.len() as u64);
        header.set_mtime(epoch as u64);
        tar.append_data(&mut header, "PaxHeader", records.as_bytes())?;
        append_file(&mut tar, name, &file.data, file.mode, epoch)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// `<length> <key>=<value>\n`, where the length counts its own digits too.
fn pax_record(key: &str, value: &str) -> String {
    let rest = format!(" {key}={value}\n");
    let mut len = rest.len();
    while len != rest.len() + len.to_string().len() {
        len = rest.len() + len.to_string().len();
    }
    format!("{len}{rest}")
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(bytes)?;
    Ok(gz.finish()?)
}

fn render_pkginfo(manifest: &Manifest, arch: &str, size: usize, data: &[u8]) -> Result<String> {
    use sha2::{Digest, Sha256};

    let mut s = String::new();
    s.push_str(&format!("pkgname = {}\n", manifest.name));
    s.push_str(&format!("pkgver = {}-r0\n", manifest.version));
    s.push_str(&format!(
        "pkgdesc = {}\n",
        manifest.description.lines().next().unwrap_or("")
    ));
    s.push_str(&format!("arch = {arch}\n"));
    s.push_str(&format!("license = {}\n", manifest.license));
    s.push_str(&format!("maintainer = {}\n", manifest.maintainer));
    s.push_str(&format!("size = {size}\n"));
    for dep in &manifest.depends {
        s.push_str(&format!("depend = {}\n", apk_relation(dep)?));
    }
    for conflict in &manifest.conflicts {
        s.push_str(&format!("depend = !{}\n", apk_relation(conflict)?));
    }
    for provided in &manifest.provides {
        s.push_str(&format!("provides = {}\n", apk_relation(provided)?));
    }
    for replaced in &manifest.replaces {
        s.push_str(&format!("replaces = {}\n", apk_relation(replaced)?));
    }
    s.push_str(&format!("datahash = {:x}\n", Sha256::digest(data)));
    Ok(s)
}

/// Write `name >= 1` or the Debian spelling `name (>= 1)` the way apk does: `name>=1`.
///
/// apk refuses to install a package with a relation that it cannot read.
fn apk_relation(spec: &str) -> Result<String> {
    let is_op = |c: char| "<>=~".contains(c);
    let spec = spec.trim();
    let (name, rest) = spec.split_at(spec.find(is_op).unwrap_or(spec.len()));
    let (op, version) = rest.split_at(rest.find(|c| !is_op(c)).unwrap_or(rest.len()));
    let (name, version) = match name.trim_end().strip_suffix('(') {
        Some(name) => (
            name.trim_end(),
            version.trim().strip_suffix(')').unwrap_or("("),
        ),
        None => (name.trim_end(), version.trim()),
    };
    let op = match op {
        "<<" => "<",
        ">>" => ">",
        op => op,
    };
    let is_word =
        |s: &str| !s.contains(|c: char| c.is_whitespace() || "()|,".contains(c) || is_op(c));
    let known_op = ["", "<", "<=", "=", ">=", ">", "~"].contains(&op);
    let valid_version = if op.is_empty() {
        version.is_empty()
    } else {
        is_apk_version(version)
    };
    if name.is_empty() || !is_word(name) || name.ends_with('!') || !known_op || !valid_version {
        return Err(crate::Unsupported(format!(
            "{spec:?} cannot be written as an apk relation; use `name` or `name >= version`"
        ))
        .into());
    }
    Ok(format!("{name}{op}{version}"))
}

/// `1.2.3`, `1.2a`, `1.2_rc1` or `1.2-r3`, but not the epochs and revisions of deb and rpm.
fn is_apk_version(version: &str) -> bool {
    const SUFFIXES: [&str; 9] = ["alpha", "beta", "pre", "rc", "cvs", "svn", "git", "hg", "p"];
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let (rest, revision) = version.rsplit_once("-r").unwrap_or((version, "0"));
    let mut parts = rest.split('_');
    let number = parts.next().unwrap_or_default();
    let number = number
        .strip_suffix(|c: char| c.is_ascii_lowercase())
        .unwrap_or(number);
    digits(revision)
        && number.split('.').all(digits)
        && parts.all(|part| SUFFIXES.contains(&part.trim_end_matches(|c: char| c.is_ascii_digit())))
}

fn apk_arch(arch: &str) -> Result<&'static str> {
    match arch {
        "x86_64" | "amd64" => Ok("x86_64"),
        "aarch64" | "arm64" => Ok("aarch64"),
        "armhf" | "armv7" | "armv7hl" => Ok("armhf"),
        "x86" | "i386" | "i686" => Ok("x86"),
        "ppc64le" | "ppc64el" => Ok("ppc64le"),
        "s390x" => Ok("s390x"),
        "riscv64" => Ok("riscv64"),
        "noarch" | "all" => Ok("noarch"),
        other => anyhow::bail!("unknown APK architecture {other:?}"),
    }
}

fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &str,
    bytes: &[u8],
    mode: u32,
    epoch: u32,
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(mode);
    header.set_size(bytes.len() as u64);
    header.set_mtime(epoch as u64);
    tar.append_data(&mut header, name, bytes)
        .with_context(|| format!("appending {name}"))
}

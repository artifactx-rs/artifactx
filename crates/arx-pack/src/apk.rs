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

    let data = build_data(&payload, epoch).context("building apk data")?;
    // apk installs no files at all when the size is 0, yet reports success.
    let size: usize = payload.files.iter().map(|f| f.data.len()).sum();
    let pkginfo = render_pkginfo(manifest, arch, size.max(1), &data);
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
        // empty, which apk rejects, so write the record here; it is always 68 bytes long.
        let record = format!(
            "68 APK-TOOLS.checksum.SHA1={:x}\n",
            Sha1::digest(&file.data)
        );
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::XHeader);
        header.set_mode(0o644);
        header.set_size(record.len() as u64);
        header.set_mtime(epoch as u64);
        tar.append_data(&mut header, "PaxHeader", record.as_bytes())?;
        append_file(&mut tar, &file.rel, &file.data, file.mode, epoch)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(bytes)?;
    Ok(gz.finish()?)
}

fn render_pkginfo(manifest: &Manifest, arch: &str, size: usize, data: &[u8]) -> String {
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
        s.push_str(&format!("depend = {dep}\n"));
    }
    s.push_str(&format!("datahash = {:x}\n", Sha256::digest(data)));
    s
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

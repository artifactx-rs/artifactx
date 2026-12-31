//! Native, pure-Rust `.rpm` builder, layered on the `rpm` crate (the same one
//! createrepo_rs uses).
//!
//! The `rpm` crate handles the binary header/payload format; our job is to map
//! the shared [`Manifest`] onto its [`PackageBuilder`] API and write the result.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rpm::{BuildConfig, Dependency, FileMode, FileOptions, PackageBuilder};

use crate::manifest::Manifest;

/// Build an `.rpm` for `manifest`, writing it into `out_dir`.
///
/// Returns the path of the written package, named
/// `{name}-{version}-1.{arch}.rpm` using the rpm architecture spelling.
pub fn build_rpm(manifest: &Manifest, out_dir: &Path) -> Result<PathBuf> {
    let payload = crate::expand_payload(manifest)?;
    let arch = rpm_arch(&manifest.arch)?;

    // rpm wants a one-line summary; reuse the first line of the description.
    let summary = manifest
        .description
        .lines()
        .next()
        .unwrap_or("")
        .to_string();

    // Deterministic build: feed the shared epoch to the rpm crate so BUILDTIME,
    // payload file mtimes, and signature timestamp are all clamped — no wall-clock
    // or source-file-mtime leakage. (ADR-0012 §1.)
    let source_date = crate::resolve_source_epoch();

    let mut builder = PackageBuilder::new(
        &manifest.name,
        &manifest.version,
        &manifest.license,
        arch,
        &summary,
    );
    builder
        .using_config(
            BuildConfig::default()
                .source_date(source_date)
                // The library default is 9: far slower, hardly smaller.
                .compression(rpm::CompressionWithLevel::Gzip(6)),
        )
        .release("1")
        .description(manifest.description.clone())
        .packager(manifest.maintainer.clone());

    if let Some(group) = manifest.rpm_group() {
        builder.group(group.to_string());
    }

    // rpm creates missing directories as 0755 by itself. Listing one makes the package
    // own it, and rpm refuses to install when another package owns it with other
    // permissions. So list only what would be lost: special modes and empty directories.
    for dir in payload.dirs.iter().filter(|dir| dir.explicit) {
        let is_empty = {
            // `files` is sorted, so the first one inside would be right here.
            let next = payload.files.partition_point(|f| f.rel < dir.rel);
            !matches!(payload.files.get(next), Some(f) if f.rel.starts_with(&dir.rel))
        };
        if dir.mode != 0o755 || is_empty {
            let dest = format!("/{}", dir.rel.trim_end_matches('/'));
            builder
                .with_dir_entry(FileOptions::dir(dest.clone()).mode(FileMode::dir(dir.mode as u16)))
                .with_context(|| format!("adding directory {dest}"))?;
        }
    }

    // The payload is already in memory; hand it over instead of reading every file again.
    for entry in payload.files {
        let dest = format!("/{}", entry.rel);
        let mut options = FileOptions::new(dest.clone()).mode(FileMode::regular(entry.mode as u16));
        if entry.config {
            options = options.config().noreplace();
        }
        builder
            .with_file_contents(entry.data, options)
            .with_context(|| format!("adding file {} -> {}", entry.source, dest))?;
    }

    // Dependencies accept the rpm/dnf spelling `name >= version`; unversioned
    // entries keep the previous unversioned-requirement behaviour.
    for dep in &manifest.depends {
        builder.requires(rpm_dependency(dep));
    }

    for c in &manifest.conflicts {
        builder.conflicts(rpm_dependency(c));
    }
    for p in &manifest.provides {
        builder.provides(rpm_dependency(p));
    }
    for r in &manifest.replaces {
        builder.obsoletes(rpm_dependency(r));
    }

    // Maintainer scripts, when present, are embedded as scriptlets.
    if let Some(path) = &manifest.scripts.preinst {
        builder.pre_install_script(read_script(path)?);
    }
    if let Some(path) = &manifest.scripts.postinst {
        builder.post_install_script(read_script(path)?);
    }
    if let Some(path) = &manifest.scripts.prerm {
        builder.pre_uninstall_script(read_script(path)?);
    }
    if let Some(path) = &manifest.scripts.postrm {
        builder.post_uninstall_script(read_script(path)?);
    }

    let package = builder.build().context("building rpm package")?;

    let filename = format!("{}-{}-1.{}.rpm", manifest.name, manifest.version, arch);
    crate::write_package(out_dir, &filename, |path| Ok(package.write_file(path)?))
}

/// Map one manifest relationship string to an rpm dependency.
///
/// Accepts the dnf spelling `name >= version` with any of `>=`, `<=`, `=`, `<`
/// and `>`. Anything else is kept as a plain name.
fn rpm_dependency(spec: &str) -> Dependency {
    let spec = spec.trim();
    // RPM rich dependencies are parenthesized boolean expressions; an inner
    // `>=` is not a version constraint we can split without changing meaning.
    // A path is a file dependency, where `=` is part of the name.
    if spec.starts_with(['(', '/']) {
        return Dependency::any(spec);
    }
    // Two-character operators first: `<=` also contains `<` and `=`.
    let parsed = [">=", "<=", "=", "<", ">"]
        .into_iter()
        .find_map(|op| spec.split_once(op).map(|(n, v)| (n.trim(), op, v.trim())));
    let Some((name, op, version)) = parsed else {
        return Dependency::any(spec);
    };
    // `perl(Foo) >= 1` is an rpm name; the Debian spelling `libc6 (>= 2)` is not.
    let valid_name = !name.is_empty()
        && !name.ends_with('!')
        && !name.contains(char::is_whitespace)
        && name.contains('(') == name.ends_with(')');
    let valid_version = !version.is_empty()
        && !version.contains(|c: char| c.is_whitespace() || "()<>=".contains(c));
    if !valid_name || !valid_version {
        return Dependency::any(spec);
    }
    match op {
        ">=" => Dependency::greater_eq(name, version),
        "<=" => Dependency::less_eq(name, version),
        "=" => Dependency::eq(name, version),
        "<" => Dependency::less(name, version),
        _ => Dependency::greater(name, version),
    }
}

/// Read a maintainer script file into a string for embedding as a scriptlet.
fn read_script(path: &str) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading maintainer script {path}"))
}

/// Map a manifest architecture onto the rpm spelling.
///
/// rpm uses the GNU names (`x86_64`/`aarch64`) and `noarch`; we also accept the
/// Debian spellings so a single manifest can feed both builders.
fn rpm_arch(arch: &str) -> Result<&'static str> {
    match arch {
        "x86_64" | "amd64" => Ok("x86_64"),
        "aarch64" | "arm64" => Ok("aarch64"),
        "i686" | "i386" | "x86" => Ok("i686"),
        "armv7hl" | "armhf" | "armv7" => Ok("armv7hl"),
        "ppc64le" | "ppc64el" => Ok("ppc64le"),
        "s390x" => Ok("s390x"),
        "riscv64" => Ok("riscv64"),
        "noarch" | "all" => Ok("noarch"),
        other => bail!(
            "unknown architecture {:?} — accepted: x86_64/amd64, aarch64/arm64, \
             i686/i386/x86, armv7hl/armhf/armv7, ppc64le/ppc64el, s390x, riscv64, noarch/all",
            other
        ),
    }
}

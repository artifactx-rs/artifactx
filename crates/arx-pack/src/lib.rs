//! `arx-pack` — a pure-Rust packager that builds `.deb`, `.rpm`, `.apk`, and
//! Arch `.pkg.tar.zst` artifacts from a single TOML manifest, plus self-contained
//! Nix and Guix package definitions for the same payload, with **no native
//! toolchain required** for the common case (no `dpkg-deb`, no `rpmbuild`, no
//! `nix`, no `guix`, no container runtime).
//!
//! # Why
//!
//! Most packaging needs are "take these files, put them at these paths, attach
//! this metadata". That doesn't require a foreign toolchain — it requires
//! correctly assembling two well-specified archive formats. `arx-pack` does exactly
//! that in pure Rust, so the same code runs on a laptop and in CI, fast and
//! dependency-light.
//!
//! See [`backend`] for the native-first / Docker-fallback philosophy and build
//! hygiene guarantees.
//!
//! # Example
//!
//! ```no_run
//! use arx_pack::Manifest;
//! use std::path::Path;
//!
//! let manifest = Manifest::from_toml_str(r#"
//!     name = "hello"
//!     version = "1.0.0"
//!     arch = "amd64"
//!     maintainer = "Jane Dev <jane@example.com>"
//!     description = "A friendly greeter"
//!     license = "MIT"
//!
//!     [[files]]
//!     source = "build/hello"
//!     dest = "/usr/bin/hello"
//!     mode = "0755"
//! "#).unwrap();
//!
//! let deb = arx_pack::build_deb(&manifest, Path::new("dist")).unwrap();
//! let rpm = arx_pack::build_rpm(&manifest, Path::new("dist")).unwrap();
//! let apk = arx_pack::build_apk(&manifest, Path::new("dist")).unwrap();
//! let arch = arx_pack::build_arch_pkg(&manifest, Path::new("dist")).unwrap();
//! let nix = arx_pack::build_nix(&manifest, Path::new("dist")).unwrap();
//! let guix = arx_pack::build_guix(&manifest, Path::new("dist")).unwrap();
//! ```

mod apk;
mod arch;
mod backend;
mod deb;
mod declarative;
mod guix;
mod manifest;
mod nix;
mod rpm;

pub use apk::build_apk;
pub use arch::build_arch_pkg;
pub use backend::{Backend, Format};
pub use deb::build_deb;
pub use guix::build_guix;
pub use manifest::{CargoManifestOptions, DirEntry, FileEntry, Manifest, Scripts};
pub use nix::build_nix;
pub use rpm::build_rpm;

/// The manifest asks for something that this package format has no way to express.
#[derive(Debug)]
pub struct Unsupported(String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Resolve the reproducibility epoch for deterministic builds.
///
/// Read the `SOURCE_DATE_EPOCH` env var (the reproducible-builds standard); if
/// unset or unparseable, default to `0`. `.deb` (tar/ar/gzip mtimes), `.rpm`
/// (`source_date` → BUILDTIME + payload mtime + signature timestamp), `.apk`
/// (tar/gzip mtimes), and Arch `.pkg.tar.zst` (tar/gzip mtree mtimes) feed from
/// this single value so all package formats share one deterministic clock.
pub fn resolve_source_epoch() -> u32 {
    if let Ok(val) = std::env::var("SOURCE_DATE_EPOCH") {
        if let Ok(epoch) = val.trim().parse::<u32>() {
            return epoch;
        }
    }
    0
}

/// Validate that every source is safe to stage, rejecting symlinks, devices,
/// FIFOs, and duplicate destinations before any builder reads payload content.
/// This is the shared pre-staging gate (ADR-0012 §2, ADR-0018). Uses
/// `symlink_metadata` so symlinks are distinguishable and never followed.
pub fn validate_sources(manifest: &Manifest) -> Result<(), anyhow::Error> {
    expand_payload(manifest).map(|_| ())
}

#[derive(Debug)]
pub(crate) struct ExpandedPayload {
    pub files: Vec<ExpandedFile>,
    pub dirs: Vec<ExpandedDir>,
}

#[derive(Debug)]
pub(crate) struct ExpandedFile {
    pub source: String,
    pub rel: String,
    pub mode: u32,
    pub config: bool,
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct ExpandedDir {
    pub rel: String,
    pub mode: u32,
    /// Comes from `[[dirs]]`, not merely the parent of a packaged file.
    pub explicit: bool,
}

/// Write a package under a temporary name and rename it when it is complete, so
/// an interrupted build never leaves a broken package under the final name.
pub(crate) fn write_package(
    out_dir: &std::path::Path,
    filename: &str,
    write: impl FnOnce(&std::path::Path) -> Result<(), anyhow::Error>,
) -> Result<std::path::PathBuf, anyhow::Error> {
    use anyhow::Context;

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("creating output dir {}", out_dir.display()))?;
    let out_path = out_dir.join(filename);
    let tmp = out_dir.join(format!(".{filename}.tmp-{}", std::process::id()));
    let result = write(&tmp)
        .and_then(|()| Ok(std::fs::rename(&tmp, &out_path)?))
        .with_context(|| format!("writing {}", out_path.display()));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| out_path)
}

pub(crate) fn expand_payload(manifest: &Manifest) -> Result<ExpandedPayload, anyhow::Error> {
    use anyhow::{anyhow, bail, Context};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    let mut files = Vec::new();
    // Directory -> (mode, explicit). An explicit entry wins over an implied parent.
    let mut dirs: BTreeMap<String, (u32, bool)> = BTreeMap::new();
    let mut seen_files = BTreeSet::new();
    let marked_config_rels = config_rels(&manifest.config_files)?;

    for entry in &manifest.files {
        validate_regular_source(&entry.source)?;
        let rel = dest_to_rel(&entry.dest, "file")?;
        if !seen_files.insert(rel.clone()) {
            bail!("duplicate package destination {:?}", entry.dest);
        }
        insert_parent_dirs(&mut dirs, &rel);
        let data = std::fs::read(&entry.source)
            .with_context(|| format!("reading source file {}", entry.source))?;
        files.push(ExpandedFile {
            source: entry.source.clone(),
            config: entry.config || marked_config_rels.contains(&rel),
            rel,
            mode: entry.mode_bits()?,
            data,
        });
    }

    for entry in &manifest.dirs {
        let source = Path::new(&entry.source);
        validate_directory_source(source, &entry.source)?;
        let dest_rel = dest_to_rel(&entry.dest, "directory")?;
        let file_mode = entry.file_mode_bits()?;
        let dir_mode = entry.dir_mode_bits()?;
        insert_parent_dirs(&mut dirs, &dest_rel);
        insert_explicit_dir(&mut dirs, with_trailing_slash(dest_rel.clone()), dir_mode);

        let mut stack = vec![source.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut children = std::fs::read_dir(&dir)
                .with_context(|| format!("reading source directory {}", dir.display()))?
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("reading entries in {}", dir.display()))?;
            children.sort_by_key(|child| child.path());

            for child in children {
                let path = child.path();
                let meta = std::fs::symlink_metadata(&path)
                    .with_context(|| format!("stat-ing directory entry {}", path.display()))?;
                let ft = meta.file_type();
                if ft.is_symlink() {
                    bail!(
                        "source {:?} is a symbolic link — symlink sources are not supported in [[dirs]]",
                        path
                    );
                }
                let relative = path
                    .strip_prefix(source)
                    .with_context(|| format!("computing relative path for {}", path.display()))?;
                let rel_suffix = path_to_slash(relative)?;
                let package_rel = join_rel(&dest_rel, &rel_suffix);
                if ft.is_dir() {
                    insert_explicit_dir(&mut dirs, with_trailing_slash(package_rel), dir_mode);
                    stack.push(path);
                } else if ft.is_file() {
                    if !seen_files.insert(package_rel.clone()) {
                        bail!("duplicate package destination {:?}", package_rel);
                    }
                    let data = std::fs::read(&path)
                        .with_context(|| format!("reading source file {}", path.display()))?;
                    files.push(ExpandedFile {
                        source: path.to_string_lossy().into_owned(),
                        config: marked_config_rels.contains(&package_rel),
                        rel: package_rel,
                        mode: file_mode,
                        data,
                    });
                } else {
                    bail!(
                        "source {:?} is not a regular file or directory (type: {:?})",
                        path,
                        ft
                    );
                }
            }
        }
    }

    for rel in &marked_config_rels {
        if !seen_files.contains(rel) {
            bail!(
                "config_files entry {:?} does not match any installed file",
                format!("/{rel}")
            );
        }
    }

    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let dirs = dirs
        .into_iter()
        .map(|(rel, (mode, explicit))| ExpandedDir {
            rel,
            mode,
            explicit,
        })
        .collect();
    let payload = ExpandedPayload { files, dirs };

    fn validate_regular_source(source: &str) -> Result<(), anyhow::Error> {
        use anyhow::{bail, Context};
        let meta = std::fs::symlink_metadata(source)
            .with_context(|| format!("stat-ing source file {source}"))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            bail!(
                "source {:?} is a symbolic link, not a regular file — \
                 symlink sources are not supported (copy the target content or use a regular file)",
                source
            );
        }
        if ft.is_dir() {
            bail!("source {:?} is a directory, not a regular file", source);
        }
        if !ft.is_file() {
            bail!("source {:?} is not a regular file (type: {:?})", source, ft);
        }
        Ok(())
    }

    fn validate_directory_source(path: &Path, source: &str) -> Result<(), anyhow::Error> {
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("stat-ing source directory {source}"))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            bail!("source {:?} is a symbolic link, not a directory", source);
        }
        if !ft.is_dir() {
            bail!("source {:?} is not a directory", source);
        }
        Ok(())
    }

    fn dest_to_rel(dest: &str, label: &str) -> Result<String, anyhow::Error> {
        let rel = dest.strip_prefix('/').unwrap_or(dest).trim_matches('/');
        if rel.is_empty() {
            bail!("{label} dest {:?} resolves to an empty path", dest);
        }
        if rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            bail!("{label} dest {:?} contains an invalid path component", dest);
        }
        Ok(rel.to_string())
    }

    fn config_rels(paths: &[String]) -> Result<BTreeSet<String>, anyhow::Error> {
        paths
            .iter()
            .map(|path| {
                if !path.starts_with('/') {
                    bail!(
                        "config_files entry {:?} must be an absolute package path",
                        path
                    );
                }
                dest_to_rel(path, "config file")
            })
            .collect()
    }

    fn insert_explicit_dir(dirs: &mut BTreeMap<String, (u32, bool)>, rel: String, mode: u32) {
        let entry = dirs.entry(rel).or_insert((mode, true));
        if !entry.1 {
            *entry = (mode, true);
        }
    }

    fn insert_parent_dirs(dirs: &mut BTreeMap<String, (u32, bool)>, rel: &str) {
        let mut accum = String::new();
        let parts: Vec<&str> = rel.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            accum.push_str(part);
            accum.push('/');
            dirs.entry(accum.clone()).or_insert((0o755, false));
        }
    }

    fn path_to_slash(path: &Path) -> Result<String, anyhow::Error> {
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                std::path::Component::Normal(part) => parts.push(
                    part.to_str()
                        .ok_or_else(|| anyhow!("directory entry path is not UTF-8: {:?}", path))?
                        .to_string(),
                ),
                _ => bail!(
                    "directory entry path has an unsupported component: {:?}",
                    path
                ),
            }
        }
        Ok(parts.join("/"))
    }

    fn join_rel(base: &str, suffix: &str) -> String {
        if suffix.is_empty() {
            base.to_string()
        } else {
            format!("{base}/{suffix}")
        }
    }

    fn with_trailing_slash(mut rel: String) -> String {
        if !rel.ends_with('/') {
            rel.push('/');
        }
        rel
    }

    Ok(payload)
}

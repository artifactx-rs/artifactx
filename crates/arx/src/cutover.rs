//! Preflighted publish/export/live cutover workflow.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use pgp::composed::SignedSecretKey;
use walkdir::WalkDir;

use crate::config::Config;
use crate::{export, hooks, publish_apt};

#[derive(Debug, Clone)]
pub struct CutoverOptions {
    pub root: PathBuf,
    pub apt_live: Option<PathBuf>,
    pub yum_flat_live: Option<PathBuf>,
    pub staging_dir: Option<PathBuf>,
    pub keep_cutovers: usize,
    pub repo: Option<String>,
    pub arch: Vec<String>,
    pub dry_run: bool,
    pub no_publish: bool,
    pub full: bool,
    pub require_signed_rpms: bool,
}

#[derive(Debug)]
pub struct CutoverReport {
    /// `None` when nothing changed and the staged export was removed again.
    pub staging_root: Option<PathBuf>,
    pub lines: Vec<String>,
}

pub fn run(
    opts: &CutoverOptions,
    cfg: &Config,
    key: Option<&SignedSecretKey>,
    passphrase: &str,
) -> Result<CutoverReport> {
    if opts.apt_live.is_none() && opts.yum_flat_live.is_none() {
        bail!("nothing to cut over; pass --apt-live and/or --yum-flat-live");
    }

    let formats = formats(opts);
    let mut lines = Vec::new();
    let _lock = crate::PublishLock::acquire(&opts.root)?;

    if !opts.no_publish {
        let incremental = !opts.full;
        hooks::run(
            &opts.root,
            cfg,
            hooks::HookEvent::PrePublish,
            &hooks::HookContext::new().with("ARX_FORMATS", formats.clone()),
        )?;
        let mut published = Vec::new();
        if opts.apt_live.is_some() {
            published.push(
                publish_apt(
                    &opts.root,
                    cfg,
                    key,
                    passphrase,
                    cfg.apt.strict,
                    incremental,
                )?
                .summary,
            );
        }
        if opts.yum_flat_live.is_some() {
            published.push(crate::publish_yum_repos(
                &opts.root,
                cfg,
                opts.repo.as_deref(),
                key,
                passphrase,
                incremental,
            )?);
        }
        let summary = published.join("; ");
        hooks::run(
            &opts.root,
            cfg,
            hooks::HookEvent::PostPublish,
            &hooks::HookContext::new()
                .with("ARX_FORMATS", formats.clone())
                .with("ARX_SUMMARY", summary.clone()),
        )?;
        lines.push(format!("publish: {summary}"));
    }

    let staging_root = opts
        .staging_dir
        .clone()
        .unwrap_or_else(|| default_staging_dir(opts));
    // Live links point here, and a relative link would start at its own directory.
    let staging_root = std::path::absolute(&staging_root)
        .with_context(|| format!("resolving {}", staging_root.display()))?;
    std::fs::create_dir_all(&staging_root)
        .with_context(|| format!("creating {}", staging_root.display()))?;
    let cutover_id = format!(
        "cutover-{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        std::process::id()
    );
    let version_root = staging_root.join(cutover_id);
    if version_root.exists() {
        bail!("{} already exists", version_root.display());
    }
    std::fs::create_dir(&version_root)
        .with_context(|| format!("creating {}", version_root.display()))?;

    hooks::run(
        &opts.root,
        cfg,
        hooks::HookEvent::PreExport,
        &hooks::HookContext::new().with("ARX_FORMATS", formats.clone()),
    )?;
    if opts.apt_live.is_some() {
        let out = version_root.join("deb");
        export::export_apt(&opts.root, cfg, &out)?;
        validate_apt_export(cfg, &out)?;
        lines.push(format!("apt staging: {}", out.display()));
    }
    if opts.yum_flat_live.is_some() {
        let out = version_root.join("repo");
        let repo = opts.repo.as_deref().unwrap_or(&cfg.yum.repo);
        let report =
            export::export_yum_flat(&opts.root, cfg, &out, repo, &opts.arch, key, passphrase)?;
        validate_yum_flat_export(&out, cfg.signing.enabled && key.is_some())?;
        let unsigned = rpm_signature_report(&out)?;
        if opts.require_signed_rpms && !unsigned.is_empty() {
            bail!(
                "unsigned RPM payload(s) block cutover with --require-signed-rpms: {}",
                unsigned.join(", ")
            );
        }
        if unsigned.is_empty() {
            lines.push("rpm payload signatures: all scanned RPMs are signed".to_string());
        } else {
            lines.push(format!(
                "rpm payload signatures: {} unsigned RPM(s) found (repository metadata is still signed)",
                unsigned.len()
            ));
        }
        lines.push(format!(
            "yum staging: {} (copied {} rpm(s), indexed {} rpm(s), arches: {})",
            report.path.display(),
            report.copied_rpms,
            report.indexed_rpms,
            if report.arches.is_empty() {
                "none".to_string()
            } else {
                report.arches.join(",")
            }
        ));
    }
    let export_summary = lines.join("\n");
    hooks::run(
        &opts.root,
        cfg,
        hooks::HookEvent::PostExport,
        &hooks::HookContext::new()
            .with("ARX_FORMATS", formats)
            .with("ARX_SUMMARY", export_summary),
    )?;

    if opts.dry_run {
        lines.push("dry-run: live pointers were not changed".to_string());
        return Ok(CutoverReport {
            staging_root: Some(version_root),
            lines,
        });
    }

    let mut switched = false;
    let mut displaced = Vec::new();
    for (label, live, target) in [
        ("apt live", &opts.apt_live, version_root.join("deb")),
        ("yum live", &opts.yum_flat_live, version_root.join("repo")),
    ] {
        let Some(live) = live else { continue };
        let change = compare_exports(&target, live, key);
        if change == Change::None {
            lines.push(format!("{label}: {} unchanged, kept", live.display()));
            continue;
        }
        // Without new content the old export would only be a duplicate, so keep pointing
        // rollback at the version before it.
        displaced.extend(live.canonicalize());
        let keep_old = change == Change::Content;
        let old = switch_live(live, &target, keep_old)?;
        let previous = old.filter(|_| keep_old);
        lines.push(cutover_line(label, live, &target, previous.as_deref()));
        switched = true;
    }
    if !switched {
        std::fs::remove_dir_all(&version_root)
            .with_context(|| format!("removing {}", version_root.display()))?;
        lines.push("cutover staging: removed, nothing changed".to_string());
    }

    let removed = prune_staging_exports(opts, &staging_root, &version_root, &displaced)?;
    if removed > 0 {
        lines.push(format!(
            "cutover cleanup: removed {removed} stale staging dir(s)"
        ));
    }

    Ok(CutoverReport {
        staging_root: switched.then_some(version_root),
        lines,
    })
}

/// How a new export differs from the live one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    /// The live export is as good as the new one.
    None,
    /// Same packages and indexes, but newer dates or signatures.
    Metadata,
    Content,
}

/// Any doubt (missing file, read error) means `Content`, which leads to a normal switch.
#[cfg(unix)]
fn compare_exports(new: &Path, live: &Path, key: Option<&SignedSecretKey>) -> Change {
    if !live.is_symlink() {
        return Change::Content; // `switch_live` explains what is wrong with it.
    }
    let (Some(files), Some(live_files)) = (export_files(new), export_files(live)) else {
        return Change::Content;
    };
    if files != live_files {
        return Change::Content;
    }
    files
        .iter()
        .map(|file| compare_files(file, &new.join(file), &live.join(file), key))
        .max()
        .unwrap_or(Change::Content)
}

#[cfg(unix)]
fn compare_files(file: &Path, new: &Path, live: &Path, key: Option<&SignedSecretKey>) -> Change {
    use std::os::unix::fs::MetadataExt;

    if export::is_package(file) {
        // Hard links to the same pool file. Copies count as changed, which is safe.
        return match (std::fs::metadata(new), std::fs::metadata(live)) {
            (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()) => Change::None,
            _ => Change::Content,
        };
    }
    let (Ok(new_bytes), Ok(live_bytes)) = (std::fs::read(new), std::fs::read(live)) else {
        return Change::Content;
    };
    if new_bytes == live_bytes {
        return Change::None;
    }
    let same_without = |fields: &[&str]| {
        let rest = |bytes: &[u8]| -> Vec<String> {
            String::from_utf8_lossy(bytes)
                .lines()
                .filter(|line| !fields.iter().any(|f| line.trim_start().starts_with(f)))
                .map(str::to_string)
                .collect()
        };
        rest(&new_bytes) == rest(&live_bytes)
    };
    match file.file_name().and_then(|name| name.to_str()) {
        // yum clients do not need a newer build time.
        Some("repomd.xml") if same_without(&["<revision>", "<timestamp>"]) => Change::None,
        // Every signature differs, so check that the live one is still good.
        Some("repomd.xml.asc") => {
            let signed = std::fs::read(live.with_extension("")).unwrap_or_default();
            let armored = String::from_utf8_lossy(&live_bytes);
            if key.is_some_and(|key| crate::signing::is_signed_by(key, &armored, &signed)) {
                Change::None
            } else {
                Change::Metadata
            }
        }
        // apt clients do: they refuse a Release after its Valid-Until.
        Some("Release") if same_without(&["Date:", "Valid-Until:"]) => Change::Metadata,
        // Signatures over Release, which is compared by itself.
        Some("InRelease" | "Release.gpg") => Change::Metadata,
        _ => Change::Content,
    }
}

#[cfg(not(unix))]
fn compare_exports(_new: &Path, _live: &Path, _key: Option<&SignedSecretKey>) -> Change {
    Change::Content
}

/// Sorted relative paths of all files in an export; `None` if it cannot be read.
#[cfg(unix)]
fn export_files(root: &Path) -> Option<Vec<PathBuf>> {
    let root = root.canonicalize().ok()?;
    let mut files = Vec::new();
    for entry in WalkDir::new(&root).sort_by_file_name() {
        let entry = entry.ok()?;
        if !entry.file_type().is_dir() {
            files.push(entry.path().strip_prefix(&root).ok()?.to_path_buf());
        }
    }
    Some(files)
}

fn prune_staging_exports(
    opts: &CutoverOptions,
    staging_root: &Path,
    current_version: &Path,
    displaced: &[PathBuf],
) -> Result<usize> {
    let mut protected = Vec::new();
    // Mirrors may still be copying the export that was live until now; the next run removes it.
    for old in displaced {
        push_existing_canonical(&mut protected, old);
    }
    push_existing_canonical(&mut protected, current_version);
    for live in [&opts.apt_live, &opts.yum_flat_live].into_iter().flatten() {
        push_live_target(&mut protected, live)?;
        push_live_target(&mut protected, &live.with_extension("previous"))?;
        // Other live links next to this one may use the same staging directory.
        let parent = match live.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."), // `deb` alone has the parent "".
        };
        for entry in
            std::fs::read_dir(parent).with_context(|| format!("reading {}", parent.display()))?
        {
            let path = entry?.path();
            if path.is_symlink() {
                push_live_target(&mut protected, &path)?;
            }
        }
    }

    let mut candidates = Vec::new();
    let entries = match std::fs::read_dir(staging_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("reading {}", staging_root.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", staging_root.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("cutover-") || !path.is_dir() || is_protected(&path, &protected) {
            continue;
        }
        // This run does not know where the other format is live, so leave its exports alone.
        if (opts.apt_live.is_none() && path.join("deb").exists())
            || (opts.yum_flat_live.is_none() && path.join("repo").exists())
        {
            continue;
        }
        candidates.push((name.to_string(), path));
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut removed = 0;
    for (_, path) in candidates.into_iter().skip(opts.keep_cutovers) {
        std::fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
        removed += 1;
    }
    Ok(removed)
}

fn push_live_target(protected: &mut Vec<PathBuf>, live: &Path) -> Result<()> {
    let target = match std::fs::read_link(live) {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", live.display())),
    };
    let resolved = if target.is_absolute() {
        target
    } else {
        live.parent().unwrap_or_else(|| Path::new(".")).join(target)
    };
    push_existing_canonical(protected, &resolved);
    Ok(())
}

fn push_existing_canonical(paths: &mut Vec<PathBuf>, path: &Path) {
    let Ok(canonical) = path.canonicalize() else {
        return;
    };
    if canonical
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("cutover-"))
    {
        paths.push(canonical);
        return;
    }
    if let Some(parent) = canonical.parent().filter(|parent| {
        parent
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("cutover-"))
    }) {
        paths.push(parent.to_path_buf());
    }
}

fn is_protected(path: &Path, protected: &[PathBuf]) -> bool {
    path.canonicalize()
        .map(|canonical| protected.iter().any(|item| item == &canonical))
        .unwrap_or(false)
}

fn formats(opts: &CutoverOptions) -> String {
    let mut out = Vec::new();
    if opts.apt_live.is_some() {
        out.push("apt");
    }
    if opts.yum_flat_live.is_some() {
        out.push("yum");
    }
    out.join(",")
}

fn default_staging_dir(opts: &CutoverOptions) -> PathBuf {
    let live = opts
        .apt_live
        .as_ref()
        .or(opts.yum_flat_live.as_ref())
        .expect("validated at entry");
    live.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".arx-cutovers")
}

fn validate_apt_export(cfg: &Config, out: &Path) -> Result<()> {
    let dist = &cfg.apt.dist;
    let component = &cfg.apt.component;
    let release = out.join("dists").join(dist).join("Release");
    if !release.is_file() {
        bail!("apt preflight failed: missing {}", release.display());
    }
    let packages_gz = out
        .join("dists")
        .join(dist)
        .join(component)
        .join("binary-amd64")
        .join("Packages.gz");
    if !packages_gz.is_file() {
        bail!("apt preflight failed: missing {}", packages_gz.display());
    }
    Ok(())
}

fn validate_yum_flat_export(out: &Path, expect_repo_signature: bool) -> Result<()> {
    let repodata = out.join("repodata");
    let repomd = repodata.join("repomd.xml");
    if !repomd.is_file() {
        bail!("yum preflight failed: missing {}", repomd.display());
    }
    let repomd_text = std::fs::read_to_string(&repomd).context("reading repomd.xml")?;
    if !repomd_text.contains(".xml.gz") {
        bail!("yum preflight failed: gzip metadata is required for older clients");
    }
    if repomd_text.contains(".xml.xz") {
        bail!("yum preflight failed: xz-only metadata is not allowed for gzip-only clients");
    }
    if !repodata.join("sha256-primary.xml.gz").is_file() {
        bail!("yum preflight failed: missing gzip primary metadata");
    }
    if expect_repo_signature && !repodata.join("repomd.xml.asc").is_file() {
        bail!("yum preflight failed: missing repomd.xml.asc repository metadata signature");
    }
    Ok(())
}

fn rpm_signature_report(out: &Path) -> Result<Vec<String>> {
    let mut unsigned = Vec::new();
    for entry in WalkDir::new(out).into_iter().filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("rpm") {
            continue;
        }
        let mut reader = crate::createrepo_rs::rpm::RpmReader::open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if !reader.is_signed() {
            let mut package = reader
                .read_package()
                .context("reading rpm package metadata")?;
            if package.release.is_empty() {
                package.release = "-".to_string();
            }
            unsigned.push(format!(
                "{}-{}-{}.{}",
                package.name, package.version, package.release, package.arch
            ));
        }
    }
    unsigned.sort();
    Ok(unsigned)
}

fn cutover_line(label: &str, live: &Path, target: &Path, previous: Option<&Path>) -> String {
    match previous {
        Some(prev) => format!(
            "{label}: {} -> {} (previous: {})",
            live.display(),
            target.display(),
            prev.display()
        ),
        None => format!("{label}: {} -> {}", live.display(), target.display()),
    }
}

#[cfg(unix)]
fn switch_live(live: &Path, target: &Path, keep_old: bool) -> Result<Option<PathBuf>> {
    use std::os::unix::fs::symlink;

    let parent = live.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let previous = match std::fs::symlink_metadata(live) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Some(std::fs::read_link(live).with_context(|| format!("reading {}", live.display()))?)
        }
        Ok(_) => bail!(
            "{} exists and is not a symlink; move it aside once, then rerun cutover",
            live.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("stat {}", live.display())),
    };

    let name = live.file_name().and_then(|n| n.to_str()).unwrap_or("live");
    let tmp = parent.join(format!(".{name}.next-{}", std::process::id()));
    if tmp.exists() {
        std::fs::remove_file(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
    }
    symlink(target, &tmp)
        .with_context(|| format!("linking {} -> {}", tmp.display(), target.display()))?;
    std::fs::rename(&tmp, live)
        .with_context(|| format!("renaming {} to {}", tmp.display(), live.display()))?;

    if !keep_old {
        return Ok(previous);
    }
    if let Some(prev) = &previous {
        let rollback = live.with_extension("previous");
        let rollback_tmp = parent.join(format!(".{name}.previous-{}", std::process::id()));
        if rollback_tmp.exists() {
            std::fs::remove_file(&rollback_tmp)
                .with_context(|| format!("removing {}", rollback_tmp.display()))?;
        }
        symlink(prev, &rollback_tmp)
            .with_context(|| format!("linking rollback pointer {}", rollback_tmp.display()))?;
        std::fs::rename(&rollback_tmp, &rollback).with_context(|| {
            format!(
                "renaming {} to {}",
                rollback_tmp.display(),
                rollback.display()
            )
        })?;
    }

    Ok(previous)
}

#[cfg(not(unix))]
fn switch_live(_live: &Path, _target: &Path, _keep_old: bool) -> Result<Option<PathBuf>> {
    bail!("cutover live switching currently requires Unix symlinks")
}

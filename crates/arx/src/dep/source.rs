use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::Command,
};

#[derive(Debug, Clone)]
pub struct AcquiredSource {
    pub root: PathBuf,
}

pub fn acquire_source(
    input: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    sha256: Option<&str>,
) -> Result<AcquiredSource> {
    let p = Path::new(input);
    if p.is_dir()
        && rev.is_none()
        && !p
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".git"))
    {
        if sha256.is_some() {
            bail!("sha256 is only valid for archives");
        }
        return select_subdir(p.to_path_buf(), subdir);
    }
    let is_git = input.starts_with("https://")
        || input.starts_with("http://")
        || input.starts_with("ssh://")
        || input.starts_with("git@")
        || input.starts_with("file://")
        || p.join(".git").exists()
        || (p.is_dir() && p.join("HEAD").exists());
    if p.is_dir() && !is_git {
        if sha256.is_some() {
            bail!("sha256 is only valid for archives");
        }
        return select_subdir(p.to_path_buf(), subdir);
    }
    let tmp = std::env::temp_dir().join(format!(
        "artifactx-source-{}-{}",
        std::process::id(),
        rand_suffix()
    ));
    fs::create_dir(&tmp).context("creating private source directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700))?;
    }
    if is_git {
        let checkout = tmp.join("checkout");
        let mut c = Command::new("git");
        c.arg("clone").arg("--depth").arg("1");
        if let Some(r) = rev {
            c.arg("--branch").arg(r);
        }
        let status = c
            .arg(input)
            .arg(&checkout)
            .status()
            .context("running git clone")?;
        if !status.success() {
            let Some(rev) = rev else {
                bail!("git clone failed")
            };
            let status = Command::new("git")
                .arg("clone")
                .arg(input)
                .arg(&checkout)
                .status()
                .context("running git clone fallback")?;
            if !status.success() {
                bail!("git clone failed");
            }
            let status = Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args(["fetch", "--depth", "1", "origin", rev])
                .status()?;
            if !status.success() {
                bail!("git fetch for requested revision failed");
            }
            let status = Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args(["checkout", "FETCH_HEAD"])
                .status()?;
            if !status.success() {
                bail!("git checkout failed");
            }
        } else if !status.success() {
            bail!("git clone failed");
        }
        if checkout.join(".gitmodules").is_file() {
            let status = Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args([
                    "submodule",
                    "update",
                    "--init",
                    "--recursive",
                    "--depth",
                    "1",
                ])
                .status()
                .context("updating Git submodules")?;
            if !status.success() {
                bail!("Git submodule update failed");
            }
        }
        return select_subdir(checkout, subdir);
    }
    let mut bytes = Vec::new();
    if input.starts_with("http://") || input.starts_with("https://") {
        reqwest::blocking::get(input)
            .context("downloading source archive")?
            .error_for_status()?
            .read_to_end(&mut bytes)?;
    } else {
        fs::File::open(input)
            .with_context(|| format!("opening archive {input}"))?
            .read_to_end(&mut bytes)?;
    }
    if let Some(expected) = sha256 {
        let got = hex::encode(Sha256::digest(&bytes));
        if !got.eq_ignore_ascii_case(expected) {
            bail!("source SHA-256 mismatch");
        }
    }
    let dest = tmp.join("unpacked");
    fs::create_dir(&dest)?;
    let lower = input.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        unpack_zip(&bytes, &dest)?;
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        unpack_tar(flate2::read::GzDecoder::new(bytes.as_slice()), &dest)?;
    } else if lower.ends_with(".tar.xz") {
        unpack_tar(xz2::read::XzDecoder::new(bytes.as_slice()), &dest)?;
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        unpack_tar(zstd::stream::read::Decoder::new(bytes.as_slice())?, &dest)?;
    } else {
        bail!("unsupported source archive: {input}");
    }
    let root = strip_single_top(dest)?;
    select_subdir(root, subdir)
}

fn rand_suffix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}
fn safe_path(p: &Path) -> Result<()> {
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!("unsafe archive path {}", p.display());
    }
    Ok(())
}
fn unpack_zip(bytes: &[u8], dest: &Path) -> Result<()> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    if z.len() > 100_000 {
        bail!("archive has too many entries");
    }
    let mut total = 0u64;
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        total = total.saturating_add(f.size());
        if total > 2 * 1024 * 1024 * 1024 {
            bail!("archive expands beyond the 2 GiB limit");
        }
        let rel = f.enclosed_name().context("unsafe zip path")?.to_path_buf();
        safe_path(&rel)?;
        let out = dest.join(rel);
        if f.is_dir() {
            fs::create_dir_all(out)?;
        } else {
            if f.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
                bail!("zip symlinks are not supported");
            }
            if let Some(p) = out.parent() {
                fs::create_dir_all(p)?;
            }
            let mut o = fs::File::create(out)?;
            std::io::copy(&mut f, &mut o)?;
        }
    }
    Ok(())
}
fn unpack_tar<R: Read>(reader: R, dest: &Path) -> Result<()> {
    let mut ar = tar::Archive::new(reader);
    let entries = ar.entries()?;
    let mut count = 0usize;
    let mut total = 0u64;
    for item in entries {
        count += 1;
        if count > 100_000 {
            bail!("archive has too many entries");
        }
        let mut e = item?;
        total = total.saturating_add(e.header().size()?);
        if total > 2 * 1024 * 1024 * 1024 {
            bail!("archive expands beyond the 2 GiB limit");
        }
        let rel = e.path()?.into_owned();
        safe_path(&rel)?;
        let ty = e.header().entry_type();
        if ty.is_symlink() || ty.is_hard_link() {
            let link = e.link_name()?.context("link has no target")?;
            safe_path(&link)?;
            bail!("archive links are not supported");
        }
        if !(ty.is_file() || ty.is_dir()) {
            bail!("special archive entry rejected");
        }
        let out = dest.join(rel);
        if ty.is_dir() {
            fs::create_dir_all(out)?;
        } else {
            if let Some(p) = out.parent() {
                fs::create_dir_all(p)?;
            }
            let mut f = fs::File::create(out)?;
            std::io::copy(&mut e, &mut f)?;
        }
    }
    Ok(())
}
fn strip_single_top(root: PathBuf) -> Result<PathBuf> {
    let entries = fs::read_dir(&root)?.collect::<std::io::Result<Vec<_>>>()?;
    if entries.len() == 1 && entries[0].file_type()?.is_dir() {
        Ok(entries[0].path())
    } else {
        Ok(root)
    }
}
fn select_subdir(root: PathBuf, subdir: Option<&str>) -> Result<AcquiredSource> {
    let selected = if let Some(s) = subdir {
        let p = Path::new(s);
        safe_path(p)?;
        let base = root.canonicalize()?;
        let result = root
            .join(p)
            .canonicalize()
            .context("source subdir does not exist")?;
        if !result.starts_with(base) || !result.is_dir() {
            bail!("source subdir escapes source root or is not a directory");
        }
        result
    } else {
        root
    };
    Ok(AcquiredSource { root: selected })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn zip_rejects_parent_traversal() {
        let d = tempfile::tempdir().unwrap();
        let archive = d.path().join("bad.zip");
        let file = fs::File::create(&archive).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("../escape", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"bad").unwrap();
        zip.finish().unwrap();
        assert!(acquire_source(archive.to_str().unwrap(), None, None, None).is_err());
        assert!(!d.path().join("escape").exists());
    }

    #[test]
    fn extracts_tar_gz_source() {
        let d = tempfile::tempdir().unwrap();
        let archive = d.path().join("source.tar.gz");
        let file = fs::File::create(&archive).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut tar = tar::Builder::new(encoder);
        let content = b"all:\n\t@true\n";
        let mut header = tar::Header::new_gnu();
        header.set_path("project/Makefile").unwrap();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, &content[..]).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let source = acquire_source(archive.to_str().unwrap(), None, None, None).unwrap();
        assert_eq!(fs::read(source.root.join("Makefile")).unwrap(), content);
    }

    #[test]
    fn local_git_directory_keeps_original_uncommitted_files_without_revision() {
        let d = tempfile::tempdir().unwrap();
        let project = d.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        let uncommitted = project.join("work-in-progress");
        fs::write(&uncommitted, "keep me").unwrap();
        let source = acquire_source(project.to_str().unwrap(), None, None, None).unwrap();
        assert_eq!(source.root, project);
        assert!(uncommitted.exists());
    }
}

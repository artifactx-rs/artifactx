use super::{elf, recipe::BuildPlan};
use anyhow::{bail, Context, Result};
use glob::glob;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerKind {
    Container,
    Host,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerRuntime {
    Auto,
    Docker,
    Podman,
}
#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub runner: RunnerKind,
    pub runtime: ContainerRuntime,
    pub dry_run: bool,
    pub output_dir: PathBuf,
}
impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            runner: RunnerKind::Container,
            runtime: ContainerRuntime::Auto,
            dry_run: false,
            output_dir: PathBuf::from("dist/arx-dep"),
        }
    }
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct BuildResult {
    pub staged: Vec<PathBuf>,
    pub script: String,
    pub command: Vec<String>,
    pub library_deps: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct ContainerBuildSpec {
    pub image: String,
    pub runtime: ContainerRuntime,
    pub script: String,
    pub output_dir: PathBuf,
    pub system: String,
    pub has_deps: bool,
}
impl ContainerBuildSpec {
    pub fn command(&self, source: &Path) -> Result<Vec<String>> {
        self.command_with_home(source, std::env::var_os("HOME").as_deref().map(Path::new))
    }

    fn command_with_home(&self, source: &Path, home: Option<&Path>) -> Result<Vec<String>> {
        let absolute = |path: &Path| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            }
        };
        let engine = match self.runtime {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman",
            ContainerRuntime::Auto => "docker",
        };
        let mut command = vec![engine.into(), "run".into(), "--rm".into()];
        let source = absolute(source);
        validate_mount_path(&source)?;
        command.push("-v".into());
        command.push(format!("{}:/input:ro", source.display()));
        let output_dir = absolute(&self.output_dir);
        validate_mount_path(&output_dir)?;
        command.push("-v".into());
        command.push(format!("{}:/out", output_dir.display()));
        let (mounts, envs) = cache_mounts_and_envs(&self.system, &source, self.has_deps, home)?;
        for (host, container) in mounts {
            let host = absolute(&host);
            validate_mount_path(&host)?;
            command.push("-v".into());
            command.push(format!("{}:{container}", host.display()));
        }
        for (name, value) in envs {
            command.push("-e".into());
            command.push(format!("{name}={value}"));
        }
        command.extend([
            "-w".into(),
            "/work".into(),
            self.image.clone(),
            "sh".into(),
            "-c".into(),
            self.script.clone(),
        ]);
        Ok(command)
    }
}

fn validate_mount_path(path: &Path) -> Result<()> {
    let path = path.to_string_lossy();
    if path.contains(':') {
        bail!("container bind mount path contains ':' and cannot be represented safely: {path}");
    }
    Ok(())
}

type CacheMount = (PathBuf, &'static str);
type CacheEnv = (&'static str, &'static str);

fn cache_mounts_and_envs(
    system: &str,
    source: &Path,
    has_deps: bool,
    home: Option<&Path>,
) -> Result<(Vec<CacheMount>, Vec<CacheEnv>)> {
    let Some(home) = home else {
        return Ok((Vec::new(), Vec::new()));
    };
    let root = home.join(".cache/arx/dep");
    let mut mounts = Vec::new();
    let mut envs = Vec::new();
    let mut add_mount = |host: PathBuf, container| -> Result<()> {
        fs::create_dir_all(&host)
            .with_context(|| format!("creating dependency cache {}", host.display()))?;
        mounts.push((host, container));
        Ok(())
    };

    if has_deps {
        add_mount(root.join("apt-archives"), "/var/cache/apt/archives")?;
        add_mount(root.join("apt-lists"), "/var/lib/apt/lists")?;
    }

    match system.to_ascii_lowercase().as_str() {
        "cargo" | "rust" => {
            add_mount(root.join("cargo/registry"), "/usr/local/cargo/registry")?;
            add_mount(root.join("cargo/git"), "/usr/local/cargo/git")?;
            let source_identity = source.canonicalize().unwrap_or_else(|_| {
                if source.is_absolute() {
                    source.to_path_buf()
                } else {
                    std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join(source)
                }
            });
            let digest = Sha256::digest(source_identity.to_string_lossy().as_bytes());
            let key = digest
                .iter()
                .take(4)
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            add_mount(root.join("cargo/target").join(key), "/cache/target")?;
            envs.push(("CARGO_TARGET_DIR", "/cache/target"));
        }
        "go" | "golang" => {
            add_mount(root.join("go/mod"), "/go/pkg/mod")?;
            add_mount(root.join("go/build"), "/root/.cache/go-build")?;
            envs.push(("GOCACHE", "/root/.cache/go-build"));
        }
        "node" | "npm" | "javascript" | "pnpm" | "yarn" => {
            add_mount(root.join("node/npm"), "/root/.npm")?;
            add_mount(root.join("node/pnpm"), "/root/.local/share/pnpm/store")?;
            add_mount(root.join("node/yarn"), "/usr/local/share/.cache/yarn")?;
        }
        "python" | "pip" => {
            add_mount(root.join("python/pip"), "/root/.cache/pip")?;
            add_mount(root.join("python/uv"), "/root/.cache/uv")?;
        }
        "maven" => add_mount(root.join("maven"), "/root/.m2")?,
        "gradle" => add_mount(root.join("gradle"), "/root/.gradle")?,
        _ => {}
    }
    Ok((mounts, envs))
}

pub fn execute_plan(
    plan: &BuildPlan,
    source_root: &Path,
    opts: &BuildOptions,
) -> Result<BuildResult> {
    let cmds = if plan.recipe.build.commands.is_empty() {
        plan.analysis.inferred_commands.clone()
    } else {
        plan.recipe.build.commands.clone()
    };
    if cmds.is_empty() {
        bail!("no build commands configured or inferred");
    }
    let outputs = if plan.recipe.build.outputs.is_empty() {
        plan.analysis.inferred_outputs.clone()
    } else {
        plan.recipe.build.outputs.clone()
    };
    if opts.runner == RunnerKind::Host {
        validate_host_output_patterns(&outputs)?;
    }
    let has_destdir = cmds
        .iter()
        .any(|command| command.contains("DESTDIR=/stage"));
    if outputs.is_empty() && !has_destdir {
        bail!("no output paths configured or inferred");
    }
    let mut build_deps = plan.analysis.system_packages.clone();
    build_deps.extend(plan.recipe.deps.build.iter().cloned());
    build_deps.sort();
    build_deps.dedup();
    let has_deps = !build_deps.is_empty();
    let script = build_script(&build_deps, &cmds, &outputs);
    let container_script = format!(
        "mkdir -p /work\n\
if command -v tar >/dev/null; then\n\
  tar -C /input --exclude='./target' --exclude='./node_modules' --exclude='./.venv' --exclude='./__pycache__' --exclude='./build' --exclude='./.gradle' -cf - . | tar -C /work -xpf -\n\
else\n\
  cp -Rp /input/. /work/\n\
fi\n\
{script}"
    );
    let image = plan
        .recipe
        .build
        .image
        .clone()
        .unwrap_or_else(|| plan.analysis.image.clone());
    let mut result = BuildResult {
        script: script.clone(),
        ..Default::default()
    };
    if opts.dry_run {
        if opts.runner == RunnerKind::Container {
            let spec = ContainerBuildSpec {
                image,
                runtime: opts.runtime,
                script: container_script.clone(),
                output_dir: opts.output_dir.clone(),
                system: plan.analysis.system.clone(),
                has_deps,
            };
            result.command = spec.command(source_root)?;
        }
        return Ok(result);
    }
    if opts.runner == RunnerKind::Container {
        let engine = match opts.runtime {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman",
            ContainerRuntime::Auto => {
                if Command::new("docker")
                    .arg("--version")
                    .status()
                    .is_ok_and(|s| s.success())
                {
                    "docker"
                } else {
                    "podman"
                }
            }
        };
        if !Command::new(engine)
            .arg("--version")
            .status()
            .is_ok_and(|s| s.success())
        {
            bail!("no usable Docker or Podman runtime found");
        }
        let parent = opts.output_dir.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let stage = parent.join(format!(".arx-dep-stage-{}", std::process::id()));
        if stage.exists() {
            fs::remove_dir_all(&stage)?;
        }
        fs::create_dir(&stage)?;
        let spec = ContainerBuildSpec {
            image,
            runtime: if engine == "docker" {
                ContainerRuntime::Docker
            } else {
                ContainerRuntime::Podman
            },
            script: container_script,
            output_dir: stage.clone(),
            system: plan.analysis.system.clone(),
            has_deps,
        };
        let mut c = spec.command(source_root)?;
        result.command = c.clone();
        let args = c.drain(1..).collect::<Vec<_>>();
        let status = Command::new(engine)
            .args(args)
            .status()
            .context("starting container build")?;
        if !status.success() {
            fs::remove_dir_all(&stage).ok();
            bail!("container build failed");
        }
        let files = fs::read_dir(&stage)?.collect::<std::io::Result<Vec<_>>>()?;
        if files.is_empty() {
            fs::remove_dir_all(&stage)?;
            bail!("build outputs did not match any files");
        }
        commit_staged_dir(&stage, &opts.output_dir)?;
        result.staged = collect_staged_files(&opts.output_dir)?;
        for p in &result.staged {
            if fs::symlink_metadata(p)?.file_type().is_file() {
                result.library_deps.extend(elf::scan_binary_deps(p)?);
            }
        }
        result.library_deps.sort();
        result.library_deps.dedup();
        return Ok(result);
    }
    let mut command = Command::new("sh");
    if let Some(path) = path_with_cargo_bin(
        std::env::var_os("HOME").as_deref().map(Path::new),
        std::env::var_os("PATH").as_deref(),
    )? {
        command.env("PATH", path);
    }
    let status = command
        .arg("-c")
        .arg(format!("set -eu\n{}", cmds.join("\n")))
        .current_dir(source_root)
        .status()
        .context("running host build")?;
    if !status.success() {
        bail!("host build failed");
    }
    let parent = opts.output_dir.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(".arx-dep-stage-{}", std::process::id()));
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    fs::create_dir(&stage)?;
    for p in collect_host_output_paths(source_root, &outputs, &opts.output_dir)? {
        let name = p.file_name().context("output has no filename")?;
        fs::copy(&p, stage.join(name))?;
    }
    if has_destdir {
        for pattern in [
            "/stage/usr/bin/*",
            "/stage/usr/sbin/*",
            "/stage/usr/lib*/*",
            "/stage/bin/*",
            "/stage/sbin/*",
            "/stage/lib*/*",
        ] {
            for p in glob(pattern)? {
                let p = p?;
                if p.is_file() {
                    let name = p.file_name().context("output has no filename")?;
                    fs::copy(&p, stage.join(name))?;
                }
            }
        }
    }
    let files = fs::read_dir(&stage)?.collect::<std::io::Result<Vec<_>>>()?;
    if files.is_empty() {
        fs::remove_dir_all(&stage)?;
        bail!("build outputs did not match any files");
    }
    commit_staged_dir(&stage, &opts.output_dir)?;
    result.staged = collect_staged_files(&opts.output_dir)?;
    for p in &result.staged {
        if p.is_file() {
            result.library_deps.extend(elf::scan_binary_deps(p)?);
        }
    }
    result.library_deps.sort();
    result.library_deps.dedup();
    Ok(result)
}

fn validate_host_output_patterns(outputs: &[String]) -> Result<()> {
    for pattern in outputs {
        let path = Path::new(pattern);
        if path.is_absolute()
            || path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            bail!(
                "host output pattern must be relative and stay within the source root: {pattern}"
            );
        }
    }
    Ok(())
}

fn collect_host_output_paths(
    source_root: &Path,
    outputs: &[String],
    output_dir: &Path,
) -> Result<Vec<PathBuf>> {
    validate_host_output_patterns(outputs)?;
    let canonical_root = source_root
        .canonicalize()
        .context("canonicalizing host build source root")?;
    let canonical_out = output_dir.canonicalize().ok();
    let mut matches = Vec::new();
    for pattern in outputs {
        for entry in glob(&source_root.join(pattern).to_string_lossy())? {
            let path = entry?;
            if !path.is_file() {
                continue;
            }
            let canonical = path
                .canonicalize()
                .with_context(|| format!("canonicalizing host output {}", path.display()))?;
            if !canonical.starts_with(&canonical_root) {
                bail!(
                    "host output resolves outside the source root: {}",
                    path.display()
                );
            }
            if canonical_out
                .as_ref()
                .is_some_and(|canonical_out| canonical.starts_with(canonical_out))
            {
                continue;
            }
            matches.push(path);
        }
    }
    Ok(matches)
}

fn commit_staged_dir(stage: &Path, output_dir: &Path) -> Result<()> {
    let backup = output_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!(".arx-dep-backup-{}", std::process::id()));
    let had_output = match fs::symlink_metadata(output_dir) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if had_output {
        fs::rename(output_dir, &backup)
            .with_context(|| format!("backing up staged output {}", output_dir.display()))?;
    }
    if let Err(commit_error) = fs::rename(stage, output_dir) {
        if had_output {
            fs::rename(&backup, output_dir).with_context(|| {
                format!(
                    "restoring staged output backup {} after commit failure ({commit_error})",
                    backup.display()
                )
            })?;
        }
        return Err(commit_error)
            .with_context(|| format!("committing staged output {}", output_dir.display()));
    }
    if had_output {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn collect_staged_files(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
        })
        .collect())
}

fn build_script(deps: &[String], commands: &[String], outputs: &[String]) -> String {
    let mut s = String::from("set -eu\n");
    if !deps.is_empty() {
        let d = deps
            .iter()
            .map(|v| shell_quote(v))
            .collect::<Vec<_>>()
            .join(" ");
        s.push_str(&format!("if command -v apt-get >/dev/null; then rm -f /etc/apt/apt.conf.d/docker-clean || true; apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends {d}; elif command -v apk >/dev/null; then apk add --no-cache {d}; elif command -v dnf >/dev/null; then dnf install -y {d}; else echo 'no supported package manager' >&2; exit 1; fi\n"));
    }
    for c in commands {
        s.push_str(c);
        s.push('\n');
    }
    s.push_str("mkdir -p /out\n");
    for o in outputs {
        if let Some(relative) = o.strip_prefix("target/") {
            s.push_str(&format!(
                "for f in \"${{CARGO_TARGET_DIR:-target}}\"/{} target/{}; do [ -f \"$f\" ] || continue; dest=\"/out/${{f##*/}}\"; if [ -e \"$dest\" ] || [ -L \"$dest\" ]; then continue; fi; cp -fP -- \"$f\" /out/; done\n",
                shell_glob(relative),
                shell_glob(relative),
            ));
        } else {
            s.push_str(&format!(
                "for f in {}; do [ -f \"$f\" ] || continue; cp -fP -- \"$f\" /out/; done\n",
                shell_glob(o)
            ));
        }
    }
    s.push_str("if [ -d /stage ]; then\n  for f in /stage/usr/bin/* /stage/usr/sbin/* /stage/usr/lib*/* /stage/bin/* /stage/sbin/* /stage/lib*/*; do\n    [ -f \"$f\" ] || [ -L \"$f\" ] || continue\n    cp -fP -- \"$f\" /out/\n  done\nfi\n");
    s.push_str("out_empty=true\nfor f in /out/*; do [ -e \"$f\" ] || [ -L \"$f\" ] || continue; out_empty=false; break; done\nif [ \"$out_empty\" = true ] && [ -d build ]; then\n  for f in build/*; do\n    [ -f \"$f\" ] || [ -L \"$f\" ] || continue\n    case \"$f\" in *.so*|*.a|*.dylib) cp -fP -- \"$f\" /out/ ;; *) [ -x \"$f\" ] && cp -fP -- \"$f\" /out/ || true ;; esac\n  done\nfi\n");
    s
}
fn path_with_cargo_bin(home: Option<&Path>, path: Option<&OsStr>) -> Result<Option<OsString>> {
    let Some(cargo_bin) = home
        .map(|home| home.join(".cargo/bin"))
        .filter(|p| p.is_dir())
    else {
        return Ok(None);
    };
    let paths = std::iter::once(cargo_bin).chain(std::env::split_paths(path.unwrap_or_default()));
    Ok(Some(std::env::join_paths(paths)?))
}
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn shell_glob(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '*' | '?' | '[' | ']' => c.to_string(),
            _ => shell_quote(&c.to_string()),
        })
        .collect::<Vec<_>>()
        .join("")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_script_quotes_output() {
        let s = build_script(&[], &["make".into()], &["dist/my app/*".into()]);
        assert!(s.contains("*"));
        assert!(s.contains("' '"));
        assert!(s.contains("cp -fP"));
    }

    #[test]
    fn container_bind_mount_paths_are_absolute() {
        let spec = ContainerBuildSpec {
            image: "debian:stable".into(),
            runtime: ContainerRuntime::Docker,
            script: String::new(),
            output_dir: PathBuf::from("relative/out"),
            system: "unknown".into(),
            has_deps: false,
        };
        let command = spec.command(Path::new("relative/source")).unwrap();
        assert!(Path::new(command[4].split(':').next().unwrap()).is_absolute());
        assert!(Path::new(command[6].split(':').next().unwrap()).is_absolute());
    }

    #[test]
    fn container_bind_mount_paths_reject_colons() {
        let dir = tempfile::tempdir().unwrap();
        let spec = |source: &Path, output_dir: PathBuf, system: &str| {
            ContainerBuildSpec {
                image: "debian:stable".into(),
                runtime: ContainerRuntime::Docker,
                script: String::new(),
                output_dir,
                system: system.into(),
                has_deps: false,
            }
            .command_with_home(source, Some(dir.path()))
        };

        let error = spec(
            Path::new("source:with-colon"),
            dir.path().join("out"),
            "unknown",
        )
        .unwrap_err();
        assert!(error.to_string().contains("contains ':'"));

        let error = spec(
            Path::new("source"),
            PathBuf::from("out:with-colon"),
            "unknown",
        )
        .unwrap_err();
        assert!(error.to_string().contains("contains ':'"));

        let colon_home = tempfile::Builder::new().prefix("home:").tempdir().unwrap();
        let error = ContainerBuildSpec {
            image: "maven:latest".into(),
            runtime: ContainerRuntime::Docker,
            script: String::new(),
            output_dir: dir.path().join("out"),
            system: "maven".into(),
            has_deps: false,
        }
        .command_with_home(Path::new("source"), Some(colon_home.path()))
        .unwrap_err();
        assert!(error.to_string().contains("contains ':'"));
    }

    #[test]
    fn commit_staged_dir_replaces_existing_output() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("out");
        let stage = root.path().join("stage");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("old.txt"), "old").unwrap();
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("new.txt"), "new").unwrap();

        commit_staged_dir(&stage, &output).unwrap();

        assert!(!output.join("old.txt").exists());
        assert_eq!(fs::read_to_string(output.join("new.txt")).unwrap(), "new");
        assert!(!root
            .path()
            .join(format!(".arx-dep-backup-{}", std::process::id()))
            .exists());
    }

    #[test]
    fn commit_staged_dir_restores_backup_when_stage_rename_fails() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("out");
        let missing_stage = root.path().join("missing-stage");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("preserved.txt"), "preserved").unwrap();

        assert!(commit_staged_dir(&missing_stage, &output).is_err());

        assert_eq!(
            fs::read_to_string(output.join("preserved.txt")).unwrap(),
            "preserved"
        );
        assert!(!root
            .path()
            .join(format!(".arx-dep-backup-{}", std::process::id()))
            .exists());
    }

    #[test]
    fn host_runner_rejects_absolute_and_parent_traversal_outputs() {
        let root = tempfile::tempdir().unwrap();
        for pattern in [
            "../outside/*".to_string(),
            root.path().join("absolute-output").display().to_string(),
        ] {
            let mut plan = BuildPlan::default();
            plan.analysis.inferred_commands = vec!["true".into()];
            plan.analysis.inferred_outputs = vec![pattern.clone()];
            let error = execute_plan(
                &plan,
                root.path(),
                &BuildOptions {
                    dry_run: true,
                    runner: RunnerKind::Host,
                    ..BuildOptions::default()
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains("host output pattern"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_runner_rejects_output_symlinks_that_escape_source_root() {
        use std::os::unix::fs::symlink;

        let source = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("payload.bin"), b"outside").unwrap();
        symlink(
            outside.path().join("payload.bin"),
            source.path().join("payload.bin"),
        )
        .unwrap();

        let error = collect_host_output_paths(
            source.path(),
            &["payload.bin".into()],
            source.path().join("out").as_path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("outside the source root"));
    }

    #[test]
    fn host_output_collection_skips_files_under_existing_output_dir() {
        let source = tempfile::tempdir().unwrap();
        let output = source.path().join("out");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("old.bin"), b"old output").unwrap();

        let paths = collect_host_output_paths(source.path(), &["out/*".into()], &output).unwrap();
        assert!(paths.is_empty());
    }

    #[test]
    fn container_dry_run_preserves_source_mtime_and_excludes_host_build_dirs() {
        let mut plan = BuildPlan::default();
        plan.analysis.inferred_commands = vec!["make".into()];
        plan.analysis.inferred_outputs = vec!["build/*".into()];
        let result = execute_plan(
            &plan,
            Path::new("source"),
            &BuildOptions {
                dry_run: true,
                runner: RunnerKind::Container,
                ..BuildOptions::default()
            },
        )
        .unwrap();
        let script = result.command.last().unwrap();
        assert!(script.contains("tar -C /input"));
        assert!(script.contains("--exclude='./target'"));
        assert!(script.contains("cp -Rp /input/. /work/"));
        assert!(script.contains("--exclude='./.gradle'"));
        assert!(!script.contains("--exclude='./.git'"));
    }

    #[test]
    fn build_script_captures_destdir_and_build_fallback() {
        let script = build_script(&[], &["make DESTDIR=/stage install".into()], &[]);
        assert!(script.contains("/stage/usr/lib*/*"));
        assert!(script.contains("[ -f \"$f\" ] || [ -L \"$f\" ]"));
        assert!(script.contains("cp -fP -- \"$f\" /out/"));
        assert!(script.contains("&& [ -d build ]"));
    }

    #[test]
    fn container_command_mounts_ecosystem_cache() {
        let home = tempfile::tempdir().unwrap();
        let spec = ContainerBuildSpec {
            image: "debian:stable".into(),
            runtime: ContainerRuntime::Docker,
            script: String::new(),
            output_dir: PathBuf::from("out"),
            system: "cargo".into(),
            has_deps: false,
        };
        let command = spec
            .command_with_home(Path::new("src"), Some(home.path()))
            .unwrap();
        let mount = format!(
            "{}:/usr/local/cargo/registry",
            home.path().join(".cache/arx/dep/cargo/registry").display()
        );
        assert!(command
            .windows(2)
            .any(|pair| pair == ["-v", mount.as_str()]));
        let mount_index = command.iter().position(|arg| arg == &mount).unwrap();
        assert_eq!(command[mount_index - 1], "-v");
        assert!(command.contains(&"CARGO_TARGET_DIR=/cache/target".to_string()));
        assert!(home.path().join(".cache/arx/dep/cargo/registry").is_dir());
        assert!(home.path().join(".cache/arx/dep/cargo/git").is_dir());
        assert!(home.path().join(".cache/arx/dep/cargo/target").is_dir());
        assert!(!command.iter().any(|arg| arg.contains("apt-archives")));
    }

    #[test]
    fn cache_mounts_cover_ecosystems_and_dependency_apt_caches() {
        let home = tempfile::tempdir().unwrap();
        let cases = [
            ("go", "/go/pkg/mod", "GOCACHE=/root/.cache/go-build"),
            ("pnpm", "/root/.local/share/pnpm/store", ""),
            ("python", "/root/.cache/uv", ""),
            ("maven", "/root/.m2", ""),
            ("gradle", "/root/.gradle", ""),
        ];
        for (system, expected_mount, expected_env) in cases {
            let (mounts, envs) =
                cache_mounts_and_envs(system, Path::new("source"), true, Some(home.path()))
                    .unwrap();
            assert!(mounts.iter().any(|(_, target)| *target == expected_mount));
            assert!(mounts
                .iter()
                .any(|(_, target)| *target == "/var/cache/apt/archives"));
            assert!(mounts
                .iter()
                .any(|(_, target)| *target == "/var/lib/apt/lists"));
            if !expected_env.is_empty() {
                assert!(envs
                    .iter()
                    .any(|(key, value)| format!("{key}={value}") == expected_env));
            }
        }
        let (node_mounts, _) =
            cache_mounts_and_envs("yarn", Path::new("source"), false, Some(home.path())).unwrap();
        for target in [
            "/root/.npm",
            "/root/.local/share/pnpm/store",
            "/usr/local/share/.cache/yarn",
        ] {
            assert!(node_mounts.iter().any(|(_, mount)| *mount == target));
        }
        assert!(!node_mounts
            .iter()
            .any(|(_, mount)| mount.starts_with("/var/cache/apt")
                || mount.starts_with("/var/lib/apt")));
        for path in [
            ".cache/arx/dep/apt-archives",
            ".cache/arx/dep/apt-lists",
            ".cache/arx/dep/go/build",
            ".cache/arx/dep/python/pip",
        ] {
            assert!(home.path().join(path).is_dir(), "missing cache {path}");
        }
    }

    #[test]
    fn build_script_caches_apt_and_copies_target_from_configured_and_default_dirs() {
        let script = build_script(&["make".into()], &[], &["target/release/my-app".into()]);
        assert!(script.contains("rm -f /etc/apt/apt.conf.d/docker-clean || true"));
        assert!(script.contains("apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends"));
        let relative = shell_glob("release/my-app");
        assert!(script.contains(&format!("\"${{CARGO_TARGET_DIR:-target}}\"/{relative}")));
        assert!(script.contains(&format!("target/{relative}")));
        assert!(script.contains(
            "dest=\"/out/${f##*/}\"; if [ -e \"$dest\" ] || [ -L \"$dest\" ]; then continue; fi;"
        ));
        assert!(script.matches("cp -fP -- \"$f\" /out/").count() >= 2);
    }

    #[test]
    fn destdir_build_can_run_without_declared_outputs() {
        let mut plan = BuildPlan::default();
        plan.analysis.inferred_commands = vec!["make DESTDIR=/stage install".into()];
        let result = execute_plan(
            &plan,
            Path::new("."),
            &BuildOptions {
                dry_run: true,
                runner: RunnerKind::Host,
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert!(result.script.contains("/stage/usr/bin/*"));
    }

    #[cfg(unix)]
    #[test]
    fn collect_staged_files_skips_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("regular.bin");
        let link = dir.path().join("link.bin");
        fs::write(&regular, b"binary").unwrap();
        symlink(&regular, &link).unwrap();
        let staged = collect_staged_files(dir.path()).unwrap();
        assert_eq!(staged, [regular]);
    }

    #[test]
    fn host_path_prefers_home_cargo_bin() {
        let home = tempfile::tempdir().unwrap();
        let cargo_bin = home.path().join(".cargo/bin");
        fs::create_dir_all(&cargo_bin).unwrap();
        let path = path_with_cargo_bin(Some(home.path()), Some(OsStr::new("/usr/bin")))
            .unwrap()
            .unwrap();
        let entries = std::env::split_paths(&path).collect::<Vec<_>>();
        assert_eq!(entries[0], cargo_bin);
        assert_eq!(entries[1], PathBuf::from("/usr/bin"));
    }

    #[test]
    fn build_script_installs_deduplicated_analysis_and_recipe_packages() {
        let mut plan = BuildPlan::default();
        plan.analysis.system_packages = vec!["make".into(), "pkg-config".into()];
        plan.analysis.inferred_commands = vec!["make".into()];
        plan.analysis.inferred_outputs = vec!["build/*".into()];
        plan.recipe.deps.build = vec!["pkg-config".into(), "zlib1g-dev".into()];
        let result = execute_plan(
            &plan,
            Path::new("."),
            &BuildOptions {
                dry_run: true,
                runner: RunnerKind::Host,
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert!(result.script.contains("'make' 'pkg-config' 'zlib1g-dev'"));
        assert_eq!(result.script.matches("'pkg-config'").count(), 3);
        assert!(result
            .script
            .contains("DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends"));
    }
}

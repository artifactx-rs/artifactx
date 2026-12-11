use super::{elf, recipe::BuildPlan};
use anyhow::{bail, Context, Result};
use glob::glob;
use serde::{Deserialize, Serialize};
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
        command.push("-v".into());
        command.push(format!("{}:/input:ro", absolute(source).display()));
        command.push("-v".into());
        command.push(format!("{}:/out", absolute(&self.output_dir).display()));
        if let Some((host, container)) = cache_mount(&self.system, home)? {
            command.push("-v".into());
            command.push(format!("{}:{container}", absolute(&host).display()));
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

fn cache_mount(system: &str, home: Option<&Path>) -> Result<Option<(PathBuf, &'static str)>> {
    let Some(home) = home else { return Ok(None) };
    let (ecosystem, container) = match system.to_ascii_lowercase().as_str() {
        "cargo" | "rust" => ("cargo", "/usr/local/cargo/registry"),
        "go" | "golang" => ("go", "/go/pkg/mod"),
        "node" | "npm" | "javascript" => ("node", "/root/.npm"),
        "python" | "pip" => ("python", "/root/.cache/pip"),
        _ => return Ok(None),
    };
    let host = home.join(".cache/arx/dep").join(ecosystem);
    fs::create_dir_all(&host)
        .with_context(|| format!("creating dependency cache {}", host.display()))?;
    Ok(Some((host, container)))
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
    let script = build_script(&build_deps, &cmds, &outputs);
    let container_script = format!("mkdir -p /work && cp -R /input/. /work/\n{script}");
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
        if opts.output_dir.exists() {
            fs::remove_dir_all(&opts.output_dir)?;
        }
        fs::rename(&stage, &opts.output_dir)?;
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
    let mut host_outputs = outputs.clone();
    if has_destdir {
        host_outputs.extend([
            "/stage/usr/bin/*".into(),
            "/stage/usr/sbin/*".into(),
            "/stage/usr/lib*/*".into(),
            "/stage/bin/*".into(),
            "/stage/sbin/*".into(),
            "/stage/lib*/*".into(),
        ]);
    }
    for pattern in &host_outputs {
        for p in glob(&source_root.join(pattern).to_string_lossy())? {
            let p = p?;
            if p.is_file() {
                let name = p.file_name().context("output has no filename")?;
                fs::copy(&p, stage.join(name))?;
            }
        }
    }
    let files = fs::read_dir(&stage)?.collect::<std::io::Result<Vec<_>>>()?;
    if files.is_empty() {
        fs::remove_dir_all(&stage)?;
        bail!("build outputs did not match any files");
    }
    if opts.output_dir.exists() {
        fs::remove_dir_all(&opts.output_dir)?;
    }
    fs::rename(&stage, &opts.output_dir)?;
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
        s.push_str(&format!("if command -v apt-get >/dev/null; then apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends {d}; elif command -v apk >/dev/null; then apk add --no-cache {d}; elif command -v dnf >/dev/null; then dnf install -y {d}; else echo 'no supported package manager' >&2; exit 1; fi\n"));
    }
    for c in commands {
        s.push_str(c);
        s.push('\n');
    }
    s.push_str("mkdir -p /out\n");
    for o in outputs {
        s.push_str(&format!(
            "for f in {}; do [ -f \"$f\" ] || continue; cp -fP -- \"$f\" /out/; done\n",
            shell_glob(o)
        ));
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
        };
        let command = spec.command(Path::new("relative/source")).unwrap();
        assert!(Path::new(command[4].split(':').next().unwrap()).is_absolute());
        assert!(Path::new(command[6].split(':').next().unwrap()).is_absolute());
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
        };
        let command = spec
            .command_with_home(Path::new("src"), Some(home.path()))
            .unwrap();
        let mount = format!(
            "{}:/usr/local/cargo/registry",
            home.path().join(".cache/arx/dep/cargo").display()
        );
        assert!(command
            .windows(2)
            .any(|pair| pair == ["-v", mount.as_str()]));
        let mount_index = command.iter().position(|arg| arg == &mount).unwrap();
        assert_eq!(command[mount_index - 1], "-v");
        assert_eq!(command[mount_index + 1], "-w");
        assert!(home.path().join(".cache/arx/dep/cargo").is_dir());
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

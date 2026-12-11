//! Source acquisition, static analysis, build execution and package handoff.
pub mod detect;
pub mod elf;
pub mod lockfile;
pub mod pack_bridge;
pub mod recipe;
pub mod runner;
pub mod source;

pub use detect::{analyze_source, BuildSystem};
pub use recipe::{AnalysisReport, BuildPlan, BuildSpec, DepRecipe, SourceSpec};
pub use runner::{execute_plan, BuildOptions, BuildResult, ContainerRuntime, RunnerKind};
pub use source::{acquire_source, AcquiredSource};

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub fn analyze_input(
    input: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    sha256: Option<&str>,
) -> Result<(AcquiredSource, AnalysisReport)> {
    let (src, recipe) = acquire_or_recipe(input, rev, subdir, sha256)?;
    let system = recipe
        .build
        .ecosystem
        .as_deref()
        .map(parse_build_system)
        .transpose()?;
    let report = analyze_source(&src.root, system)?;
    Ok((src, report))
}

fn build_plan_with_options(
    input: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    system: Option<&str>,
    image: Option<&str>,
) -> Result<(AcquiredSource, BuildPlan)> {
    let (source, mut recipe) = acquire_or_recipe(input, rev, subdir, None)?;
    if let Some(system) = system {
        recipe.build.ecosystem = Some(system.to_owned());
    }
    if let Some(image) = image {
        recipe.build.image = Some(image.to_owned());
    }
    let override_system = recipe
        .build
        .ecosystem
        .as_deref()
        .map(parse_build_system)
        .transpose()?;
    let mut analysis = analyze_source(&source.root, override_system)?;
    if !recipe.build.image.as_ref().is_some_and(|s| !s.is_empty()) {
        if let Some(image) = &analysis.default_image {
            analysis.image = image.clone();
        }
    }
    analysis.system_packages.extend(recipe.deps.build.clone());
    analysis.runtime_deps = recipe.deps.runtime.clone();
    Ok((source, BuildPlan { recipe, analysis }))
}

fn acquire_or_recipe(
    input: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    sha256: Option<&str>,
) -> Result<(AcquiredSource, DepRecipe)> {
    let path = Path::new(input);
    if path.is_file() && path.extension().is_some_and(|e| e == "toml") {
        let mut recipe = DepRecipe::from_path(path)?;
        let base = path.parent().unwrap_or(Path::new("."));
        if let Some(manifest) = &mut recipe.package.manifest {
            if manifest.is_relative() {
                *manifest = base.join(&*manifest);
            }
        }
        let source_input = recipe.source.path.as_deref().map(|s| {
            if s.contains("://") || s.starts_with("git@") || Path::new(s).is_absolute() {
                s.to_owned()
            } else {
                base.join(s).to_string_lossy().into_owned()
            }
        });
        let source_input = source_input
            .as_deref()
            .unwrap_or_else(|| base.to_str().unwrap_or("."));
        let acquired = acquire_source(
            source_input,
            rev.or(recipe.source.rev.as_deref()),
            subdir.or(recipe.source.subdir.as_deref().and_then(|p| p.to_str())),
            recipe.source.sha256.as_deref().or(sha256),
        )?;
        Ok((acquired, recipe))
    } else {
        let acquired = acquire_source(input, rev, subdir, sha256)?;
        let recipe_path = acquired.root.join("arx-dep.toml");
        let recipe = if recipe_path.exists() {
            DepRecipe::from_path(&recipe_path)?
        } else {
            DepRecipe::default()
        };
        Ok((acquired, recipe))
    }
}

pub fn run(args: crate::cli::DepArgs) -> Result<()> {
    use crate::cli::{DepAction, DepFormat, DepRunner, DepRuntime};
    match args.action {
        DepAction::Analyze(a) => {
            let (src, mut report) =
                analyze_input(&a.source, a.rev.as_deref(), a.subdir.as_deref(), None)?;
            if let Some(system) = &a.system {
                report = analyze_source(&src.root, Some(parse_build_system(system)?))?;
            }
            let recipe = DepRecipe {
                source: SourceSpec {
                    path: Some(a.source.clone()),
                    rev: a.rev,
                    subdir: a.subdir.map(PathBuf::from),
                    ..Default::default()
                },
                build: BuildSpec {
                    ecosystem: a.system.or_else(|| Some(report.system.clone())),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(path) = a.write {
                std::fs::write(&path, recipe.to_toml_string()?)
                    .with_context(|| format!("writing recipe {}", path.display()))?;
            }
            print_value(&report, a.json)?;
            drop(src);
            Ok(())
        }
        DepAction::Plan(a) => {
            let (src, mut plan) = build_plan_with_options(
                &a.source,
                a.rev.as_deref(),
                a.subdir.as_deref(),
                a.system.as_deref(),
                a.image.as_deref(),
            )?;
            plan.recipe.package.manifest = plan.recipe.package.manifest.map(|p| {
                if p.is_absolute() {
                    p
                } else {
                    Path::new(&a.source)
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join(p)
                }
            });
            if let Some(path) = a.write {
                std::fs::write(&path, plan.recipe.to_toml_string()?)
                    .with_context(|| format!("writing recipe {}", path.display()))?;
            }
            let _ = (a.runner, a.runtime);
            print_value(&plan, a.json)?;
            drop(src);
            Ok(())
        }
        DepAction::Build(a) => {
            let (src, plan) = build_plan_with_options(
                &a.source,
                a.rev.as_deref(),
                a.subdir.as_deref(),
                a.system.as_deref(),
                a.image.as_deref(),
            )?;
            let formats = if a.formats.is_empty() {
                vec![DepFormat::Deb]
            } else {
                a.formats.clone()
            };
            let options = BuildOptions {
                runner: match a.runner {
                    DepRunner::Container => RunnerKind::Container,
                    DepRunner::Host => RunnerKind::Host,
                },
                runtime: match a.runtime {
                    DepRuntime::Auto => ContainerRuntime::Auto,
                    DepRuntime::Docker => ContainerRuntime::Docker,
                    DepRuntime::Podman => ContainerRuntime::Podman,
                },
                dry_run: a.dry_run,
                output_dir: a.out.clone(),
            };
            let result = execute_build(&plan, &src.root, &options)?;
            if !a.dry_run && a.pack {
                let formats = formats
                    .into_iter()
                    .filter_map(|f| match f {
                        DepFormat::Deb => Some(arx_pack::Format::Deb),
                        DepFormat::Rpm => Some(arx_pack::Format::Rpm),
                        DepFormat::Apk => Some(arx_pack::Format::Apk),
                        DepFormat::ArchPkg => Some(arx_pack::Format::Arch),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let mut built = pack_bridge::package_outputs(&plan, &result, &a.out, &formats)?;
                if formats_requested_nix_guix(&a) {
                    let manifest = package_manifest(&plan, &result)?;
                    for f in &a.formats {
                        match f {
                            DepFormat::Nix => built.push(arx_pack::build_nix(&manifest, &a.out)?),
                            DepFormat::Guix => built.push(arx_pack::build_guix(&manifest, &a.out)?),
                            _ => (),
                        }
                    }
                }
                for p in built {
                    println!("Built {}", p.display());
                }
            } else {
                print_value(&result, true)?;
            }
            Ok(())
        }
    }
}

fn print_value<T: serde::Serialize + std::fmt::Debug>(value: &T, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        println!("{:#?}", value);
    }
    Ok(())
}
fn formats_requested_nix_guix(a: &crate::cli::DepBuildArgs) -> bool {
    a.formats
        .iter()
        .any(|f| matches!(f, crate::cli::DepFormat::Nix | crate::cli::DepFormat::Guix))
}
pub(super) fn package_manifest(
    plan: &BuildPlan,
    result: &BuildResult,
) -> Result<arx_pack::Manifest> {
    if let Some(path) = &plan.recipe.package.manifest {
        return arx_pack::Manifest::from_toml_str(&std::fs::read_to_string(path)?);
    }
    if result.staged.is_empty() {
        anyhow::bail!("build result contains no staged outputs");
    }
    let name = plan
        .analysis
        .name
        .clone()
        .context("package name is required to create a manifest")?;
    let version = plan
        .analysis
        .version
        .clone()
        .unwrap_or_else(|| "0.1.0".into());
    let arch = result
        .staged
        .iter()
        .find_map(|path| elf::detect_binary_arch(path).transpose())
        .transpose()?
        .unwrap_or_else(|| host_package_arch().to_owned());
    Ok(arx_pack::Manifest {
        name,
        version,
        arch,
        maintainer: "Unknown <unknown@localhost>".into(),
        description: "Built by ArtifactX".into(),
        license: "unknown".into(),
        section: Some("utils".into()),
        group: None,
        depends: plan.recipe.deps.runtime.clone(),
        conflicts: vec![],
        provides: vec![],
        replaces: vec![],
        config_files: vec![],
        files: result
            .staged
            .iter()
            .map(|p| arx_pack::FileEntry {
                source: p.to_string_lossy().into_owned(),
                dest: format!(
                    "/usr/bin/{}",
                    p.file_name().unwrap_or_default().to_string_lossy()
                ),
                mode: "0755".into(),
                config: false,
            })
            .collect(),
        dirs: vec![],
        scripts: Default::default(),
    })
}

fn host_package_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "armhf",
        "riscv64" => "riscv64",
        _ => "amd64",
    }
}

fn parse_build_system(value: &str) -> Result<BuildSystem> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "cargo" | "rust" => BuildSystem::Cargo,
        "go" | "golang" => BuildSystem::Go,
        "node" | "nodejs" | "typescript" | "ts" => BuildSystem::Node,
        "python" => BuildSystem::Python,
        "cmake" => BuildSystem::CMake,
        "meson" => BuildSystem::Meson,
        "autotools" => BuildSystem::Autotools,
        "make" => BuildSystem::Make,
        "maven" | "mvn" => BuildSystem::Maven,
        "gradle" => BuildSystem::Gradle,
        "custom" => BuildSystem::Custom,
        _ => anyhow::bail!("unknown build ecosystem {value:?}"),
    })
}

pub fn execute_build(
    plan: &BuildPlan,
    source_root: &Path,
    options: &BuildOptions,
) -> Result<BuildResult> {
    execute_plan(plan, source_root, options)
        .with_context(|| format!("executing {} build plan", plan.analysis.system))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_directory_is_diagnostic() {
        let d = tempfile::tempdir().unwrap();
        assert!(analyze_source(d.path(), None).is_err());
    }

    #[test]
    fn generated_manifest_requires_staged_outputs() {
        let mut plan = BuildPlan::default();
        plan.analysis.name = Some("example".into());
        assert!(package_manifest(&plan, &BuildResult::default())
            .unwrap_err()
            .to_string()
            .contains("no staged outputs"));
    }
}

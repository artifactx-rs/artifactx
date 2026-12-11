//! Serializable source-build configuration and the resulting analysis and plan.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The optional source-build recipe, independent of the packaging manifest.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct DepRecipe {
    pub source: SourceSpec,
    pub build: BuildSpec,
    pub deps: DepsSpec,
    pub package: PackageSpec,
}

/// Source location and optional integrity and checkout constraints.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct SourceSpec {
    pub path: Option<String>,
    pub rev: Option<String>,
    pub subdir: Option<PathBuf>,
    pub sha256: Option<String>,
}

/// Explicit settings override the detected build system and commands.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct BuildSpec {
    pub ecosystem: Option<String>,
    pub image: Option<String>,
    pub commands: Vec<String>,
    pub outputs: Vec<String>,
}

/// Distribution-specific package names supplied by the user.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct DepsSpec {
    pub build: Vec<String>,
    pub runtime: Vec<String>,
}

/// Optional path to an existing arx-pack manifest.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct PackageSpec {
    pub manifest: Option<PathBuf>,
}

/// Statically observed metadata; dependencies are evidence, not OS package names.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct AnalysisReport {
    pub system: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub dependencies: Vec<String>,
    pub system_packages: Vec<String>,
    pub image: String,
    pub warnings: Vec<String>,
    pub detected_systems: Vec<String>,
    pub build_deps: Vec<String>,
    pub runtime_deps: Vec<String>,
    pub lockfiles: Vec<String>,
    pub default_image: Option<String>,
    pub inferred_commands: Vec<String>,
    pub inferred_outputs: Vec<String>,
}

/// Resolved recipe and metadata presented before execution.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct BuildPlan {
    pub recipe: DepRecipe,
    pub analysis: AnalysisReport,
}

impl DepRecipe {
    /// Read a TOML recipe from disk.
    pub fn from_path(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading recipe {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing recipe {}", path.display()))
    }

    /// Serialize a recipe for inspection or storage.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serializing dependency recipe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_round_trip_and_defaults() {
        let recipe: DepRecipe = toml::from_str("[build]\ncommands = ['make']\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arx-dep.toml");
        std::fs::write(&path, recipe.to_toml_string().unwrap()).unwrap();
        let loaded = DepRecipe::from_path(&path).unwrap();
        assert_eq!(loaded.build.commands, ["make"]);
        assert!(loaded.deps.runtime.is_empty());
    }
}

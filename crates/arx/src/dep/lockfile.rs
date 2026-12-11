//! Offline, static dependency extraction from common ecosystem lockfiles.

use anyhow::{Context, Result};
use std::{collections::BTreeSet, fs, path::Path};

const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "go.sum",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "uv.lock",
    "poetry.lock",
    "gradle.lockfile",
];

pub fn parse_lockfiles(root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut found = Vec::new();
    let mut dependencies = BTreeSet::new();
    for file in LOCKFILES {
        let path = root.join(file);
        if !path.is_file() {
            continue;
        }
        found.push((*file).to_owned());
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading lockfile {}", path.display()))?;
        match *file {
            "Cargo.lock" | "uv.lock" | "poetry.lock" => {
                let doc: toml::Value = toml::from_str(&text)
                    .with_context(|| format!("parsing lockfile {}", path.display()))?;
                if let Some(packages) = doc.get("package").and_then(toml::Value::as_array) {
                    for package in packages {
                        if let (Some(name), Some(version)) = (
                            package.get("name").and_then(toml::Value::as_str),
                            package.get("version").and_then(toml::Value::as_str),
                        ) {
                            dependencies.insert(format!("{name}@{version}"));
                        }
                    }
                }
            }
            "go.sum" => {
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    let mut fields = line.split_whitespace();
                    if let (Some(module), Some(version)) = (fields.next(), fields.next()) {
                        dependencies.insert(format!(
                            "{module}@{}",
                            version.strip_suffix("/go.mod").unwrap_or(version)
                        ));
                    }
                }
            }
            "package-lock.json" => {
                let doc: serde_json::Value = serde_json::from_str(&text)
                    .with_context(|| format!("parsing lockfile {}", path.display()))?;
                if let Some(packages) = doc.get("packages").and_then(serde_json::Value::as_object) {
                    for (path, package) in packages {
                        if path.is_empty() {
                            continue;
                        }
                        if let Some(version) =
                            package.get("version").and_then(serde_json::Value::as_str)
                        {
                            let name = package
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .or_else(|| npm_name_from_path(path));
                            if let Some(name) = name {
                                dependencies.insert(format!("{name}@{version}"));
                            }
                        }
                    }
                }
                if let Some(deps) = doc
                    .get("dependencies")
                    .and_then(serde_json::Value::as_object)
                {
                    collect_npm_dependencies(deps, &mut dependencies);
                }
            }
            "pnpm-lock.yaml" => parse_pnpm(&text, &mut dependencies),
            "yarn.lock" => parse_yarn(&text, &mut dependencies),
            "gradle.lockfile" => {
                for line in text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                {
                    if let Some((coordinate, _)) = line.split_once('=') {
                        let mut parts = coordinate.rsplitn(3, ':');
                        if let (Some(version), Some(artifact), Some(group)) =
                            (parts.next(), parts.next(), parts.next())
                        {
                            dependencies.insert(format!("{group}:{artifact}@{version}"));
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok((found, dependencies.into_iter().collect()))
}

fn collect_npm_dependencies(
    deps: &serde_json::Map<String, serde_json::Value>,
    out: &mut BTreeSet<String>,
) {
    for (name, dep) in deps {
        if let Some(version) = dep.get("version").and_then(serde_json::Value::as_str) {
            out.insert(format!("{name}@{version}"));
        }
        if let Some(children) = dep
            .get("dependencies")
            .and_then(serde_json::Value::as_object)
        {
            collect_npm_dependencies(children, out);
        }
    }
}

fn npm_name_from_path(path: &str) -> Option<String> {
    path.rsplit("node_modules/").next().map(str::to_owned)
}

fn parse_pnpm(text: &str, out: &mut BTreeSet<String>) {
    let mut in_packages = false;
    for line in text.lines() {
        if line == "packages:" {
            in_packages = true;
            continue;
        }
        if in_packages
            && !line.starts_with(' ')
            && !line.starts_with('\t')
            && !line.trim().is_empty()
        {
            in_packages = false;
        }
        if !in_packages {
            continue;
        }
        let entry = line
            .trim()
            .trim_start_matches('-')
            .trim()
            .trim_end_matches(':')
            .trim_matches('\'')
            .trim_matches('"');
        let entry = entry.split('(').next().unwrap_or(entry);
        if let Some((name, version)) = split_package_version(entry) {
            out.insert(format!("{name}@{version}"));
        }
    }
}

fn parse_yarn(text: &str, out: &mut BTreeSet<String>) {
    let mut selectors = Vec::new();
    let mut version = None;
    let flush =
        |selectors: &mut Vec<String>, version: &mut Option<String>, out: &mut BTreeSet<String>| {
            if let Some(version) = version.take() {
                for selector in selectors.drain(..) {
                    if let Some((name, _)) = split_package_version(&selector) {
                        out.insert(format!("{name}@{version}"));
                    }
                }
            } else {
                selectors.clear();
            }
        };
    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with(char::is_whitespace)
            && trimmed.ends_with(':')
            && trimmed != "__metadata:"
        {
            flush(&mut selectors, &mut version, out);
            selectors = trimmed
                .trim_end_matches(':')
                .split(',')
                .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_owned())
                .collect();
        } else if let Some(value) = trimmed
            .strip_prefix("version ")
            .or_else(|| trimmed.strip_prefix("version:"))
        {
            version = Some(value.trim().trim_matches('\'').trim_matches('"').to_owned());
        }
    }
    flush(&mut selectors, &mut version, out);
}

fn split_package_version(value: &str) -> Option<(&str, &str)> {
    let value = value.trim_start_matches('/');
    let at = if value.starts_with('@') {
        value.rfind('@')?
    } else {
        value.find('@')?
    };
    let (name, version) = value.split_at(at);
    let version = version.strip_prefix('@')?;
    (!name.is_empty() && !version.is_empty()).then_some((name, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(file: &str, contents: &str) -> (Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(file), contents).unwrap();
        parse_lockfiles(dir.path()).unwrap()
    }

    #[test]
    fn parses_cargo_lock() {
        let (files, deps) = parse("Cargo.lock", "[[package]]\nname='serde'\nversion='1.0.2'\n");
        assert_eq!(files, ["Cargo.lock"]);
        assert_eq!(deps, ["serde@1.0.2"]);
    }

    #[test]
    fn parses_go_sum_and_deduplicates_go_mod_entries() {
        let (_, deps) = parse(
            "go.sum",
            "github.com/a/b v1.2.0 h1:x\ngithub.com/a/b v1.2.0/go.mod h1:y\n",
        );
        assert_eq!(deps, ["github.com/a/b@v1.2.0"]);
    }

    #[test]
    fn parses_package_lock_v2_packages_and_legacy_tree() {
        let (_, deps) = parse(
            "package-lock.json",
            r#"{"packages":{"node_modules/a":{"version":"1.0"}},"dependencies":{"b":{"version":"2.0","dependencies":{"c":{"version":"3.0"}}}}}"#,
        );
        assert_eq!(deps, ["a@1.0", "b@2.0", "c@3.0"]);
    }

    #[test]
    fn parses_pnpm_lock_package_entries() {
        let (_, deps) = parse("pnpm-lock.yaml", "lockfileVersion: '6.0'\npackages:\n  /foo@1.2.0:\n  /@scope/bar@2.3.0(peer@1):\nimporters:\n");
        assert_eq!(deps, ["@scope/bar@2.3.0", "foo@1.2.0"]);
    }

    #[test]
    fn parses_yarn_lock_selectors() {
        let (_, deps) = parse("yarn.lock", "foo@^1.0.0:\n  version \"1.2.0\"\n\"@scope/bar@^2.0.0\", @scope/bar@^2.0.0:\n  version \"2.1.0\"\n");
        assert_eq!(deps, ["@scope/bar@2.1.0", "foo@1.2.0"]);
    }

    #[test]
    fn parses_uv_lock() {
        let (_, deps) = parse("uv.lock", "[[package]]\nname='httpx'\nversion='0.27.0'\n");
        assert_eq!(deps, ["httpx@0.27.0"]);
    }

    #[test]
    fn parses_poetry_lock() {
        let (_, deps) = parse(
            "poetry.lock",
            "[[package]]\nname = 'requests'\nversion = '2.31.0'\n",
        );
        assert_eq!(deps, ["requests@2.31.0"]);
    }

    #[test]
    fn parses_gradle_lockfile() {
        let (_, deps) = parse(
            "gradle.lockfile",
            "# comment\norg.example:library:1.2.3=compileClasspath,runtimeClasspath\n",
        );
        assert_eq!(deps, ["org.example:library@1.2.3"]);
    }
}

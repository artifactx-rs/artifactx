use super::recipe::AnalysisReport;
use anyhow::{bail, Result};
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildSystem {
    Cargo,
    Go,
    Node,
    Python,
    CMake,
    Meson,
    Autotools,
    Make,
    Maven,
    Gradle,
    Custom,
}

pub fn analyze_source(root: &Path, override_system: Option<BuildSystem>) -> Result<AnalysisReport> {
    let markers = [
        (BuildSystem::Cargo, "Cargo.toml", "cargo"),
        (BuildSystem::Go, "go.mod", "golang"),
        (BuildSystem::Node, "package.json", "node"),
        (BuildSystem::Python, "pyproject.toml", "python"),
        (BuildSystem::Python, "requirements.txt", "python"),
        (BuildSystem::CMake, "CMakeLists.txt", "cmake"),
        (BuildSystem::Meson, "meson.build", "meson"),
        (BuildSystem::Autotools, "configure.ac", "autotools"),
        (BuildSystem::Autotools, "configure.in", "autotools"),
        (BuildSystem::Autotools, "auto/configure", "autotools"),
        (BuildSystem::Maven, "pom.xml", "maven"),
        (BuildSystem::Gradle, "build.gradle", "gradle"),
        (BuildSystem::Make, "Makefile", "make"),
        (BuildSystem::Gradle, "build.gradle.kts", "gradle"),
    ];
    let mut found = Vec::new();
    for (kind, file, _) in markers {
        if root.join(file).is_file() && !found.iter().any(|(k, _)| *k == kind) {
            found.push((kind, file));
        }
    }
    found.sort_by_key(|(system, _)| system_priority(*system));
    if root.join("buildconf").is_file()
        && root.join("CMakeLists.txt").is_file()
        && fs::read_to_string(root.join("CMakeLists.txt"))?.contains(".lib")
    {
        found.sort_by_key(|(system, _)| match system {
            BuildSystem::Autotools => 0,
            BuildSystem::CMake => 1,
            _ => system_priority(*system) + 2,
        });
    }
    if let Some(s) = override_system {
        if !found.iter().any(|(k, _)| *k == s) && s != BuildSystem::Custom {
            bail!("override build system has no matching project marker");
        }
    }
    let system = override_system
        .or_else(|| found.first().map(|x| x.0))
        .ok_or_else(|| anyhow::anyhow!("no supported build system detected"))?;
    let default_image = match system {
        BuildSystem::Cargo => "rust:latest",
        BuildSystem::Go => "golang:latest",
        BuildSystem::Node => "node:latest",
        BuildSystem::Python => "python:latest",
        BuildSystem::CMake | BuildSystem::Make | BuildSystem::Autotools | BuildSystem::Meson => {
            "debian:stable"
        }
        BuildSystem::Maven => "maven:3.9-eclipse-temurin-21",
        BuildSystem::Gradle => "gradle:8-jdk21",
        BuildSystem::Custom => "debian:stable",
    };
    let mut report = AnalysisReport {
        system: format!("{system:?}"),
        image: toolchain_image(root, system)?.unwrap_or_else(|| default_image.into()),
        ..Default::default()
    };
    if found.len() > 1 && override_system.is_none() {
        report.warnings.push(format!(
            "multiple build systems detected ({}); using {system:?} by priority",
            found
                .iter()
                .map(|(k, _)| format!("{k:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let filename = found
        .iter()
        .find(|(k, _)| *k == system)
        .map(|x| x.1)
        .unwrap_or("");
    if filename.ends_with(".toml") || filename == "package.json" {
        let text = fs::read_to_string(root.join(filename))?;
        if filename == "Cargo.toml" {
            let v: toml::Value = toml::from_str(&text)?;
            let (name, version, bin) = cargo_package(&v, root)?;
            report.name = name.clone();
            report.version = version;
            report.lockfiles = has(root, "Cargo.lock");
            report.inferred_commands = vec!["cargo build --release --locked".into()];
            if let Some(bin) = bin.or(name) {
                report.inferred_outputs = vec![format!("target/release/{bin}")];
            }
        } else if filename == "pyproject.toml" {
            let v: toml::Value = toml::from_str(&text)?;
            report.name = v
                .get("project")
                .and_then(|x| x.get("name"))
                .and_then(|x| x.as_str())
                .map(str::to_owned);
            report.version = v
                .get("project")
                .and_then(|x| x.get("version"))
                .and_then(|x| x.as_str())
                .map(str::to_owned);
            report.dependencies = v
                .get("project")
                .and_then(|x| x.get("dependencies"))
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect();
            report.inferred_commands = vec![
                "python -m build --version >/dev/null 2>&1 || python -m pip install --quiet build"
                    .into(),
                "python -m build".into(),
            ];
            report.inferred_outputs = vec!["dist/*".into()];
        } else {
            let v: serde_json::Value = serde_json::from_str(&text)?;
            report.name = v["name"].as_str().map(str::to_owned);
            report.version = v["version"].as_str().map(str::to_owned);
            report.dependencies = v["dependencies"]
                .as_object()
                .into_iter()
                .flat_map(|o| o.keys().cloned())
                .collect();
            report.lockfiles = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"]
                .iter()
                .filter(|f| root.join(f).exists())
                .map(|f| (*f).to_string())
                .collect();
            report.inferred_commands =
                vec!["npm install".into(), "npm run build --if-present".into()];
            report.inferred_outputs = vec!["dist/*".into()];
        }
    } else if filename == "go.mod" {
        let t = fs::read_to_string(root.join(filename))?;
        report.name = t
            .lines()
            .find_map(|l| l.strip_prefix("module "))
            .map(|module| module.rsplit('/').next().unwrap_or(module))
            .map(str::to_owned);
        report.lockfiles = has(root, "go.sum");
        let root_has_go = fs::read_dir(root)?
            .filter_map(std::result::Result::ok)
            .any(|entry| {
                entry.file_type().is_ok_and(|ty| ty.is_file())
                    && entry.path().extension().is_some_and(|ext| ext == "go")
            });
        let cmd_has_go = if root.join("cmd").is_dir() {
            let mut found = false;
            for entry in fs::read_dir(root.join("cmd"))? {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && fs::read_dir(entry.path())?
                        .filter_map(std::result::Result::ok)
                        .any(|file| {
                            file.file_type().is_ok_and(|ty| ty.is_file())
                                && file.path().extension().is_some_and(|ext| ext == "go")
                        })
                {
                    found = true;
                    break;
                }
            }
            found
        } else {
            false
        };
        let target = if !root_has_go && cmd_has_go {
            "./cmd/..."
        } else {
            "."
        };
        report.inferred_commands = vec![
            "mkdir -p build".into(),
            format!("go build -o build/ {target}"),
        ];
        report.inferred_outputs = vec!["build/*".into()];
    } else if filename == "pom.xml" {
        let t = fs::read_to_string(root.join(filename))?;
        let mut r = quick_xml::Reader::from_str(&t);
        r.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut tag = String::new();
        loop {
            match r.read_event_into(&mut buf)? {
                quick_xml::events::Event::Start(e) => {
                    tag = String::from_utf8_lossy(e.name().as_ref()).into_owned()
                }
                quick_xml::events::Event::Text(e) => {
                    let val = e.unescape()?.to_string();
                    if tag == "artifactId" && report.name.is_none() {
                        report.name = Some(val)
                    } else if tag == "version" && report.version.is_none() {
                        report.version = Some(val)
                    }
                }
                quick_xml::events::Event::Eof => break,
                _ => (),
            }
            buf.clear();
        }
        let command = if root.join("mvnw").is_file() {
            "./mvnw -B -DskipTests package"
        } else {
            "mvn -B -DskipTests package"
        };
        report.inferred_commands = vec![command.into()];
        report.inferred_outputs = vec!["target/*.jar".into(), "*/target/*.jar".into()];
    } else {
        let (cmd, out) = match system {
            BuildSystem::CMake => ("cmake -B build -DCMAKE_BUILD_TYPE=Release", "build/*.so*"),
            BuildSystem::Meson => ("", ""),
            BuildSystem::Autotools => ("", ""),
            BuildSystem::Make => ("", ""),
            BuildSystem::Gradle => (
                if root.join("gradlew").is_file() {
                    "./gradlew build -x test"
                } else {
                    "gradle build -x test"
                },
                "build/libs/*.jar",
            ),
            _ => ("", ""),
        };
        report.inferred_commands = if cmd.is_empty() {
            Vec::new()
        } else {
            vec![cmd.into()]
        };
        if system == BuildSystem::CMake {
            report
                .inferred_commands
                .push("cmake --build build --parallel".into());
        }
        if system == BuildSystem::Autotools {
            let mut commands = Vec::new();
            if root.join("auto/configure").is_file() {
                commands.extend([
                    "./auto/configure --prefix=/usr".into(),
                    "make -j$(nproc)".into(),
                    "make DESTDIR=/stage install".into(),
                ]);
            } else {
                if !root.join("configure").is_file() && !root.join("auto/configure").is_file() {
                    if root.join("buildconf").is_file() {
                        let buildconf = fs::read_to_string(root.join("buildconf"))?;
                        commands.push(if buildconf.contains("apr-1-config") {
                            "./buildconf --with-apr=apr-1-config".into()
                        } else {
                            "./buildconf".into()
                        });
                    } else {
                        commands.push("autoreconf -fi".into());
                    }
                }
                commands.extend([
                    "./configure --prefix=/usr".into(),
                    "make -j$(nproc)".into(),
                    "make DESTDIR=/stage install".into(),
                ]);
            }
            report.inferred_commands = commands;
            report.inferred_outputs = vec![
                "/stage/usr/bin/*".into(),
                "/stage/usr/sbin/*".into(),
                "/stage/usr/lib/*".into(),
                "/stage/usr/lib/*/*".into(),
            ];
        }
        if system == BuildSystem::Meson {
            report.inferred_commands = vec![
                "meson setup build --prefix=/usr".into(),
                "meson compile -C build".into(),
                "DESTDIR=/stage meson install -C build".into(),
            ];
            report.inferred_outputs = vec![
                "/stage/usr/bin/*".into(),
                "/stage/usr/sbin/*".into(),
                "/stage/usr/lib/*".into(),
                "/stage/usr/lib/*/*".into(),
            ];
        }
        if system == BuildSystem::Make {
            report.inferred_commands = vec![
                "make -j$(nproc)".into(),
                "make PREFIX=/usr DESTDIR=/stage install".into(),
            ];
        }
        if !out.is_empty() {
            report.inferred_outputs = vec![out.into()];
        }
        if system == BuildSystem::Gradle {
            report.inferred_outputs.push("*/build/libs/*.jar".into());
        }
        if system == BuildSystem::CMake {
            report.inferred_outputs.extend([
                "build/*.a".into(),
                "build/*.dylib".into(),
                "build/lib/*.so*".into(),
                "build/lib/*.a".into(),
            ]);
        }
        report.system_packages = match system {
            BuildSystem::CMake => vec!["build-essential", "cmake", "pkg-config"],
            BuildSystem::Meson => {
                vec!["build-essential", "meson", "ninja-build", "pkg-config"]
            }
            BuildSystem::Autotools if root.join("auto/configure").is_file() => {
                vec![
                    "build-essential",
                    "libpcre2-dev",
                    "libssl-dev",
                    "zlib1g-dev",
                ]
            }
            BuildSystem::Autotools => vec![
                "build-essential",
                "autoconf",
                "automake",
                "libtool",
                "pkg-config",
            ],
            BuildSystem::Make => vec!["build-essential"],
            _ => Vec::new(),
        }
        .into_iter()
        .map(str::to_owned)
        .collect();
    }
    if report.name.is_none() || report.version.is_none() {
        let (name, version) = if root.join("CMakeLists.txt").is_file() {
            extract_cmake_project(&fs::read_to_string(root.join("CMakeLists.txt"))?)
        } else if root.join("meson.build").is_file() {
            extract_meson_project(&fs::read_to_string(root.join("meson.build"))?)
        } else if root.join("configure.ac").is_file() || root.join("configure.in").is_file() {
            let file = if root.join("configure.ac").is_file() {
                "configure.ac"
            } else {
                "configure.in"
            };
            extract_ac_init(&fs::read_to_string(root.join(file))?)
        } else {
            (None, None)
        };
        report.name = report.name.or(name);
        report.version = report.version.or(version);
    }
    if report.name.is_none() {
        report.name = root
            .file_name()
            .and_then(|name| normalize_package_name(&name.to_string_lossy()));
    }
    let (build_deps, mapped_packages) = c_dependencies(root)?;
    report.build_deps = build_deps;
    report.system_packages.extend(mapped_packages);
    report.system_packages.sort();
    report.system_packages.dedup();
    report.detected_systems = found.iter().map(|x| format!("{:?}", x.0)).collect();
    let (lockfiles, dependencies) = super::lockfile::parse_lockfiles(root)?;
    report.lockfiles.extend(lockfiles);
    report.dependencies.extend(dependencies);
    report.lockfiles.extend(
        [
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "go.sum",
            "poetry.lock",
            "Pipfile.lock",
        ]
        .iter()
        .filter(|f| root.join(f).exists())
        .map(|f| (*f).to_string()),
    );
    report.lockfiles.sort();
    report.lockfiles.dedup();
    report.dependencies.sort();
    report.dependencies.dedup();
    report.default_image = Some(report.image.clone());
    Ok(report)
}

fn toolchain_image(root: &Path, system: BuildSystem) -> Result<Option<String>> {
    let image = match system {
        BuildSystem::Go => {
            let path = root.join("go.mod");
            if path.is_file() {
                fs::read_to_string(path)?
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("go "))
                    .and_then(|version| numeric_version(version, 2))
                    .map(|version| format!("golang:{version}-bookworm"))
            } else {
                None
            }
        }
        BuildSystem::Cargo => {
            let path = root.join("rust-toolchain.toml");
            if path.is_file() {
                let doc: toml::Value = toml::from_str(&fs::read_to_string(path)?)?;
                let channel = doc
                    .get("toolchain")
                    .and_then(|t| t.get("channel"))
                    .and_then(toml::Value::as_str)
                    .unwrap_or("");
                let tag = numeric_version(channel, 3).unwrap_or_else(|| "1".into());
                Some(format!("rust:{tag}-bookworm"))
            } else {
                None
            }
        }
        BuildSystem::Node => {
            version_file(root, ".nvmrc", 1, true)?.map(|v| format!("node:{v}-bookworm"))
        }
        BuildSystem::Python => {
            version_file(root, ".python-version", 2, false)?.map(|v| format!("python:{v}-bookworm"))
        }
        _ => None,
    };
    Ok(image)
}

fn version_file(root: &Path, name: &str, parts: usize, strip_v: bool) -> Result<Option<String>> {
    let path = root.join(name);
    if !path.is_file() {
        return Ok(None);
    }
    let value = fs::read_to_string(path)?;
    let value = value.split_whitespace().next().unwrap_or("");
    let value = if strip_v {
        value.strip_prefix('v').unwrap_or(value)
    } else {
        value
    };
    Ok(numeric_version(value, parts))
}

fn numeric_version(value: &str, parts: usize) -> Option<String> {
    let components = value.trim().split('.').take(parts).collect::<Vec<_>>();
    (components.len() == parts
        && components
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
    .then(|| components.join("."))
}

fn c_dependencies(root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut raw = std::collections::BTreeSet::new();
    let mut meson_options = std::collections::HashMap::new();
    let mut cmake_files = vec![root.join("CMakeLists.txt")];
    if root.join("cmake").is_dir() {
        collect_cmake_files(&root.join("cmake"), &mut cmake_files)?;
    }
    for path in cmake_files {
        if !path.is_file() {
            continue;
        }
        let source = uncomment(&fs::read_to_string(path)?);
        for call in [
            "find_package",
            "pkg_check_modules",
            "find_program",
            "find_library",
            "find_path",
        ] {
            for body in macro_calls(&source, call) {
                add_call_dependencies(&mut raw, call, &body, false);
            }
        }
    }
    for (file, calls) in [
        (
            "meson.build",
            &["dependency", "find_program", "find_library"][..],
        ),
        ("configure.ac", &["PKG_CHECK_MODULES", "AC_CHECK_LIB"][..]),
        ("configure.in", &["PKG_CHECK_MODULES", "AC_CHECK_LIB"][..]),
    ] {
        let path = root.join(file);
        if !path.is_file() {
            continue;
        }
        let source = fs::read_to_string(path)?;
        let source = uncomment(&source);
        if file == "configure.ac" || file == "configure.in" {
            let lower = source.to_ascii_lowercase();
            for (needles, dependency) in [
                (&["find_apr.m4", "apr-1-config"][..], "apr"),
                (&["find_apu.m4", "apu-1-config"][..], "apr-util"),
                (&["pcre2", "pcre2-config"][..], "pcre2"),
                (&["expat"][..], "expat"),
            ] {
                if needles.iter().any(|needle| lower.contains(needle)) {
                    raw.insert(dependency.into());
                }
            }
        }
        if file == "meson.build" {
            for options_file in ["meson.options", "meson_options.txt"] {
                let options_path = root.join(options_file);
                if options_path.is_file() {
                    for body in
                        macro_calls(&uncomment(&fs::read_to_string(options_path)?), "option")
                    {
                        let args = tokens(&body);
                        let Some(key) = args.first() else { continue };
                        if let Some(value_at) = args
                            .iter()
                            .position(|arg| arg.eq_ignore_ascii_case("value:"))
                        {
                            let values = args
                                .iter()
                                .skip(value_at + 1)
                                .take_while(|arg| !arg.ends_with(':'))
                                .filter_map(|arg| clean_dependency(arg))
                                .collect::<Vec<_>>();
                            meson_options.insert(
                                key.trim_matches(|c| matches!(c, '\'' | '"'))
                                    .to_ascii_lowercase(),
                                values,
                            );
                        }
                    }
                }
            }
        }
        for call in calls {
            for body in macro_calls(&source, call) {
                if file == "meson.build" && *call == "find_program" {
                    for get_option in macro_calls(&body, "get_option") {
                        if let Some(key) = tokens(&get_option).first() {
                            if let Some(values) = meson_options.get(&key.to_ascii_lowercase()) {
                                raw.extend(values.iter().cloned());
                            }
                        }
                    }
                }
                add_call_dependencies(&mut raw, call, &body, file == "meson.build");
            }
        }
    }
    let packages = raw
        .iter()
        .filter_map(|name| deb_dev_package(name))
        .collect::<std::collections::BTreeSet<_>>();
    Ok((raw.into_iter().collect(), packages.into_iter().collect()))
}

fn collect_cmake_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> Result<()> {
    if files.len() >= 256 {
        return Ok(());
    }
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_cmake_files(&path, files)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "cmake")
        {
            files.push(path);
            if files.len() >= 256 {
                break;
            }
        }
    }
    Ok(())
}

fn add_call_dependencies(
    raw: &mut std::collections::BTreeSet<String>,
    call: &str,
    body: &str,
    is_meson: bool,
) {
    let args = tokens(body);
    let call = call.to_ascii_lowercase();
    match call.as_str() {
        "find_package" | "dependency" => {
            if let Some(name) = args.first().and_then(|name| clean_dependency(name)) {
                raw.insert(name);
            }
        }
        "find_program" | "find_library" | "find_path" => {
            if is_meson {
                let kwargs = ["required", "native", "version", "dirs", "disabler"];
                for arg in &args {
                    if arg.ends_with(':') || kwargs.contains(&arg.to_ascii_lowercase().as_str()) {
                        break;
                    }
                    if let Some(name) = clean_dependency(arg) {
                        raw.insert(name);
                    }
                }
                return;
            }
            let names = args
                .iter()
                .position(|arg| arg.eq_ignore_ascii_case("names"))
                .map(|index| index + 1)
                .unwrap_or_else(|| usize::from(args.len() > 1));
            for name in args.iter().skip(names) {
                if let Some(name) = clean_dependency(name) {
                    raw.insert(name);
                }
            }
        }
        "pkg_check_modules" => {
            for name in args.iter().skip(1).filter_map(|arg| library_name(arg)) {
                raw.insert(name);
            }
        }
        "ac_check_lib" => {
            if let Some(name) = args.first().and_then(|name| clean_dependency(name)) {
                raw.insert(name);
            }
        }
        _ => (),
    }
}

fn clean_dependency(token: &str) -> Option<String> {
    let token = token.trim_matches(|c: char| matches!(c, '\'' | '"'));
    let lower = token.to_ascii_lowercase();
    let noise = ["if", "then", "fi", "do", "for", "case", "in", "no", "test"];
    (!token.is_empty()
        && !noise.contains(&lower.as_str())
        && !token.chars().any(|c| matches!(c, '(' | '[' | ':' | '$'))
        && !token.starts_with(['/', '.', '>', '<', '=', '-'])
        && !token.chars().all(|c| c.is_ascii_digit() || c == '.')
        && ![
            "HINTS",
            "PATHS",
            "NAMES",
            "NO_DEFAULT_PATH",
            "NO_CMAKE_ENVIRONMENT_PATH",
            "NO_SYSTEM_ENVIRONMENT_PATH",
            "REQUIRED",
            "QUIET",
            "OPTIONAL",
            "TRUE",
            "FALSE",
        ]
        .contains(&lower.to_ascii_uppercase().as_str()))
    .then(|| token.to_owned())
}

fn normalize_package_name(raw: &str) -> Option<String> {
    let mut name = String::new();
    for c in raw.trim().chars() {
        if c == '_' || c.is_whitespace() {
            name.push('-');
        } else if c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-') {
            name.push(c.to_ascii_lowercase());
        }
    }
    let mut collapsed = String::new();
    for c in name.chars() {
        if c != '-' || !collapsed.ends_with('-') {
            collapsed.push(c);
        }
    }
    let name = collapsed.trim_matches(['-', '.', '+']);
    (name
        .bytes()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
    .then(|| name.to_owned())
}

fn normalize_package_version(raw: &str) -> Option<String> {
    let version = raw.trim().trim_matches(|c| matches!(c, '\'' | '"')).trim();
    (version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && !version.contains(['\n', '\r'])
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'~' | b':' | b'-')))
    .then(|| version.to_owned())
}

fn uncomment(text: &str) -> String {
    text.lines()
        .map(|line| line.split_once('#').map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

fn macro_calls(text: &str, name: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = lower[cursor..].find(&name_lower) {
        let start = cursor + offset;
        let before_ok = start == 0
            || !lower.as_bytes()[start - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[start - 1] != b'_';
        let rest = &text[start + name.len()..];
        let Some(open_offset) = rest.find('(') else {
            cursor = start + name.len();
            continue;
        };
        let open = start + name.len() + open_offset;
        if !before_ok || !rest[..open_offset].trim().is_empty() {
            cursor = open + 1;
            continue;
        }
        let mut depth = 1;
        let mut quote = None;
        let mut end = None;
        for (i, c) in text[open + 1..].char_indices() {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                continue;
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
            } else if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    end = Some(open + 1 + i);
                    break;
                }
            }
        }
        if let Some(end) = end {
            found.push(text[open + 1..end].to_owned());
            cursor = end + 1;
        } else {
            break;
        }
    }
    found
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|token| token.trim_matches(|c: char| matches!(c, '[' | ']' | '\'' | '"' | '(' | ')')))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn library_name(token: &str) -> Option<String> {
    let token = token.split(['>', '<', '=']).next().unwrap_or(token);
    (clean_dependency(token).is_some()
        && token
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && ![
            "REQUIRED",
            "QUIET",
            "IMPORTED_TARGET",
            "GLOBAL",
            "OPTIONAL",
            "AND",
            "OR",
        ]
        .contains(&token.to_ascii_uppercase().as_str()))
    .then(|| token.to_owned())
}

fn deb_dev_package(name: &str) -> Option<String> {
    let package = match name.to_ascii_lowercase().as_str() {
        "openssl" | "libssl" => "libssl-dev",
        "zlib" | "z" => "zlib1g-dev",
        "curl" | "libcurl" => "libcurl4-openssl-dev",
        "pcre2" => "libpcre2-dev",
        "oniguruma" | "onig" => "libonig-dev",
        "sqlite3" => "libsqlite3-dev",
        "libxml2" => "libxml2-dev",
        "protobuf" => "libprotobuf-dev",
        "yaml" => "libyaml-dev",
        "bison" => "bison",
        "flex" => "flex",
        "libffi" => "libffi-dev",
        "readline" => "libreadline-dev",
        "udev" | "libudev" | "libudev.h" => "libudev-dev",
        "curses" | "ncurses" => "libncurses-dev",
        "expat" => "libexpat1-dev",
        "lz4" => "liblz4-dev",
        "zstd" => "libzstd-dev",
        "bz2" | "bzip2" => "libbz2-dev",
        "xz" | "lzma" => "liblzma-dev",
        "icu" | "icu-uc" | "icu-i18n" => "libicu-dev",
        "apr" | "apr-1" | "libapr-1" | "apr.h" => "libapr1-dev",
        "apr-util" | "aprutil" | "aprutil-1" | "libaprutil-1" | "apu.h" => "libaprutil1-dev",
        "sasl" | "sasl2" | "cyrus-sasl" => "libsasl2-dev",
        "tirpc" | "libtirpc" => "libtirpc-dev",
        "xslt" | "libxslt" => "libxslt1-dev",
        "pam" => "libpam0g-dev",
        "ldap" => "libldap-dev",
        "krb5" | "gssapi" => "libkrb5-dev",
        "uuid" | "ossp-uuid" => "uuid-dev",
        "systemd" | "libsystemd" => "libsystemd-dev",
        "uring" | "liburing" => "liburing-dev",
        "numa" => "libnuma-dev",
        "lua" | "lua51" => "liblua5.1-0-dev",
        "event" | "libevent" => "libevent-dev",
        "uv" | "libuv" => "libuv1-dev",
        "nghttp2" => "libnghttp2-dev",
        "brotli" => "libbrotli-dev",
        "psl" | "libpsl" => "libpsl-dev",
        "idn2" | "libidn2" => "libidn2-dev",
        "ssh2" | "libssh2" => "libssh2-1-dev",
        "yacc" => "bison",
        "perl" => "perl",
        "gawk" => "gawk",
        "m4" => "m4",
        _ => return None,
    };
    Some(package.into())
}

fn extract_cmake_project(source: &str) -> (Option<String>, Option<String>) {
    macro_calls(source, "project")
        .into_iter()
        .find_map(|body| {
            let args = tokens(&body);
            let name = args
                .first()
                .filter(|name| !has_project_placeholder(name))
                .and_then(|name| normalize_package_name(name))?;
            let version = args
                .iter()
                .position(|arg| arg.eq_ignore_ascii_case("VERSION"))
                .and_then(|index| args.get(index + 1))
                .and_then(|version| normalize_package_version(version));
            Some((Some(name), version))
        })
        .unwrap_or_default()
}

fn extract_meson_project(source: &str) -> (Option<String>, Option<String>) {
    macro_calls(source, "project")
        .into_iter()
        .find_map(|body| {
            let args = tokens(&body);
            let name = args
                .first()
                .filter(|name| !has_project_placeholder(name))
                .and_then(|name| normalize_package_name(name))?;
            let version = body.split_once("version:").and_then(|(_, version)| {
                let version = version.trim_start();
                let token = if let Some(quote @ ('\'' | '"')) = version.chars().next() {
                    let rest = &version[quote.len_utf8()..];
                    rest.split(quote).next()?
                } else {
                    version.split([',', ')']).next()?.trim()
                };
                normalize_package_version(token)
            });
            Some((Some(name), version))
        })
        .unwrap_or_default()
}

fn extract_ac_init(source: &str) -> (Option<String>, Option<String>) {
    macro_calls(source, "AC_INIT")
        .into_iter()
        .find_map(|body| {
            let args = body
                .split([',', '[', ']'])
                .map(str::trim)
                .filter(|arg| !arg.is_empty())
                .collect::<Vec<_>>();
            let name = args
                .first()
                .filter(|name| !has_project_placeholder(name))
                .and_then(|name| normalize_package_name(name))?;
            let version = args
                .get(1)
                .and_then(|version| normalize_package_version(version));
            Some((Some(name), version))
        })
        .unwrap_or_default()
}

fn has_project_placeholder(name: &str) -> bool {
    name.chars().any(|c| matches!(c, '$' | '{' | '}' | '@'))
}

fn system_priority(system: BuildSystem) -> u8 {
    match system {
        BuildSystem::Cargo => 0,
        BuildSystem::Go => 1,
        BuildSystem::Node => 2,
        BuildSystem::Python => 3,
        BuildSystem::CMake => 4,
        BuildSystem::Meson => 5,
        BuildSystem::Autotools => 6,
        BuildSystem::Maven => 7,
        BuildSystem::Gradle => 8,
        BuildSystem::Make => 9,
        BuildSystem::Custom => 10,
    }
}

fn cargo_package(
    v: &toml::Value,
    root: &Path,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    if let Some(package) = v.get("package") {
        let name = package
            .get("name")
            .and_then(toml::Value::as_str)
            .map(str::to_owned);
        let version = package
            .get("version")
            .and_then(toml::Value::as_str)
            .map(str::to_owned);
        let bin = v
            .get("bin")
            .and_then(toml::Value::as_array)
            .and_then(|bins| bins.first())
            .and_then(|bin| bin.get("name"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                package
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
            });
        return Ok((name, version, bin));
    }
    let workspace = v.get("workspace").and_then(toml::Value::as_table);
    let members = workspace
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str);
    for member in members {
        let pattern = root.join(member).join("Cargo.toml");
        let pattern = pattern.to_string_lossy();
        for path in glob::glob(&pattern)?.filter_map(std::result::Result::ok) {
            let text = fs::read_to_string(&path)?;
            let member: toml::Value = toml::from_str(&text)?;
            let Some(package) = member.get("package") else {
                continue;
            };
            let has_explicit_bin = member
                .get("bin")
                .and_then(toml::Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_main = path
                .parent()
                .is_some_and(|p| p.join("src/main.rs").is_file());
            if !has_explicit_bin && !has_main {
                continue;
            }
            let name = package
                .get("name")
                .and_then(toml::Value::as_str)
                .map(str::to_owned);
            let version = package
                .get("version")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    workspace
                        .and_then(|w| w.get("package"))
                        .and_then(|p| p.get("version"))
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned)
                });
            let bin = member
                .get("bin")
                .and_then(toml::Value::as_array)
                .and_then(|a| a.first())
                .and_then(|b| b.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .or_else(|| name.as_deref().map(str::to_owned));
            return Ok((name, version, bin));
        }
    }
    Ok((
        None,
        workspace
            .and_then(|w| w.get("package"))
            .and_then(|p| p.get("version"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        None,
    ))
}
fn has(root: &Path, f: &str) -> Vec<String> {
    if root.join(f).is_file() {
        vec![f.into()]
    } else {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cargo_detection() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("Cargo.toml"),
            "[package]\nname='x'\nversion='1.0'\n",
        )
        .unwrap();
        fs::write(
            d.path().join("Cargo.lock"),
            "[[package]]\nname='serde'\nversion='1.0.2'\n",
        )
        .unwrap();
        let r = analyze_source(d.path(), None).unwrap();
        assert_eq!(r.name.as_deref(), Some("x"));
        assert!(r.inferred_commands[0].contains("cargo"));
        assert_eq!(r.lockfiles, ["Cargo.lock"]);
        assert_eq!(r.dependencies, ["serde@1.0.2"]);
    }

    #[test]
    fn detects_supported_ecosystem_markers_and_node_lockfiles() {
        let cases = [
            ("go.mod", "module example.test/app\n", BuildSystem::Go),
            (
                "package.json",
                r#"{"name":"demo","version":"1.0.0"}"#,
                BuildSystem::Node,
            ),
            (
                "pyproject.toml",
                "[project]\nname='demo'\nversion='1.0'\n",
                BuildSystem::Python,
            ),
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.10)\n",
                BuildSystem::CMake,
            ),
            ("meson.build", "project('demo')\n", BuildSystem::Meson),
            (
                "configure.ac",
                "AC_INIT([demo],[1.0])\n",
                BuildSystem::Autotools,
            ),
            ("Makefile", "all:\n\t@true\n", BuildSystem::Make),
            (
                "pom.xml",
                "<project><modelVersion>4.0.0</modelVersion></project>",
                BuildSystem::Maven,
            ),
            ("build.gradle", "plugins {}\n", BuildSystem::Gradle),
        ];
        for (marker, contents, expected) in cases {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join(marker), contents).unwrap();
            let report = analyze_source(d.path(), None).unwrap();
            assert_eq!(report.system, format!("{expected:?}"), "marker {marker}");
        }

        for lockfile in ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"] {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
            fs::write(
                d.path().join(lockfile),
                if lockfile == "package-lock.json" {
                    "{}\n"
                } else {
                    "lock\n"
                },
            )
            .unwrap();
            let report = analyze_source(d.path(), None).unwrap();
            assert!(
                report.lockfiles.iter().any(|f| f == lockfile),
                "lockfile {lockfile}"
            );
        }
    }

    #[test]
    fn python_build_installs_build_module_when_missing() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("pyproject.toml"),
            "[project]\nname='demo'\nversion='1.0'\n",
        )
        .unwrap();

        let report = analyze_source(root.path(), None).unwrap();

        assert_eq!(
            report.inferred_commands,
            [
                "python -m build --version >/dev/null 2>&1 || python -m pip install --quiet build",
                "python -m build"
            ]
        );
    }

    #[test]
    fn maven_uses_toolchain_image_wrapper_and_root_or_nested_jar_outputs() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("pom.xml"), "<project></project>").unwrap();

        let report = analyze_source(root.path(), None).unwrap();
        assert_eq!(report.image, "maven:3.9-eclipse-temurin-21");
        assert_eq!(report.inferred_commands, ["mvn -B -DskipTests package"]);
        assert_eq!(report.inferred_outputs, ["target/*.jar", "*/target/*.jar"]);

        fs::write(root.path().join("mvnw"), "#!/bin/sh\n").unwrap();
        let report = analyze_source(root.path(), None).unwrap();
        assert_eq!(report.inferred_commands, ["./mvnw -B -DskipTests package"]);
    }

    #[test]
    fn gradle_uses_toolchain_image_wrapper_and_root_or_nested_jar_outputs() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("build.gradle"), "plugins {}\n").unwrap();

        let report = analyze_source(root.path(), None).unwrap();
        assert_eq!(report.image, "gradle:8-jdk21");
        assert_eq!(report.inferred_commands, ["gradle build -x test"]);
        assert_eq!(
            report.inferred_outputs,
            ["build/libs/*.jar", "*/build/libs/*.jar"]
        );

        fs::write(root.path().join("gradlew"), "#!/bin/sh\n").unwrap();
        let report = analyze_source(root.path(), None).unwrap();
        assert_eq!(report.inferred_commands, ["./gradlew build -x test"]);
    }

    #[test]
    fn multiple_markers_choose_priority_and_report_all() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("CMakeLists.txt"), "project(demo)\n").unwrap();
        fs::write(d.path().join("meson.build"), "project('demo')\n").unwrap();
        fs::write(d.path().join("Makefile"), "all:\n\t@true\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(report.system, "CMake");
        assert_eq!(report.detected_systems, ["CMake", "Meson", "Make"]);
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("using CMake by priority")));
        assert_eq!(
            report.inferred_commands,
            [
                "cmake -B build -DCMAKE_BUILD_TYPE=Release",
                "cmake --build build --parallel"
            ]
        );
        assert_eq!(
            report.inferred_outputs,
            [
                "build/*.so*",
                "build/*.a",
                "build/*.dylib",
                "build/lib/*.so*",
                "build/lib/*.a"
            ]
        );
        assert_eq!(
            report.system_packages,
            ["build-essential", "cmake", "pkg-config"]
        );
    }

    #[test]
    fn cargo_workspace_selects_binary_member_and_workspace_version() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("Cargo.toml"),
            "[workspace]\nmembers=['crates/*']\n[workspace.package]\nversion='2.4.1'\n",
        )
        .unwrap();
        let member = d.path().join("crates/tool");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname='tool-crate'\nversion.workspace=true\n[[bin]]\nname='tool'\npath='src/main.rs'\n",
        )
        .unwrap();
        fs::write(member.join("src/main.rs"), "fn main() {}\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(report.name.as_deref(), Some("tool-crate"));
        assert_eq!(report.version.as_deref(), Some("2.4.1"));
        assert_eq!(report.inferred_outputs, ["target/release/tool"]);
    }

    #[test]
    fn go_build_stages_a_binary_from_build_directory() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("go.mod"), "module example.test/app\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(
            report.inferred_commands,
            ["mkdir -p build", "go build -o build/ ."]
        );
        assert_eq!(report.inferred_outputs, ["build/*"]);
        assert_eq!(report.name.as_deref(), Some("app"));
    }

    #[test]
    fn go_build_discovers_cmd_subcommands_without_root_go_files() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("go.mod"), "module example.test/app\n").unwrap();
        fs::create_dir_all(d.path().join("cmd/server")).unwrap();
        fs::write(d.path().join("cmd/server/main.go"), "package main\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(
            report.inferred_commands,
            ["mkdir -p build", "go build -o build/ ./cmd/..."]
        );
    }

    #[test]
    fn autotools_runs_autoreconf_only_when_configure_is_missing() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("configure.ac"), "AC_INIT([demo],[1.0])\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(
            report.inferred_commands,
            [
                "autoreconf -fi",
                "./configure --prefix=/usr",
                "make -j$(nproc)",
                "make DESTDIR=/stage install"
            ]
        );
        fs::write(d.path().join("configure"), "#!/bin/sh\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(
            report.inferred_commands,
            [
                "./configure --prefix=/usr",
                "make -j$(nproc)",
                "make DESTDIR=/stage install"
            ]
        );
    }

    #[test]
    fn auto_configure_infers_nginx_build_dependencies_and_outputs() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("auto")).unwrap();
        fs::write(d.path().join("auto/configure"), "#!/bin/sh\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(report.system, "Autotools");
        assert!(report.inferred_commands[0].starts_with("./auto/configure --prefix=/usr"));
        assert_eq!(
            report.system_packages,
            [
                "build-essential",
                "libpcre2-dev",
                "libssl-dev",
                "zlib1g-dev"
            ]
        );
        assert!(report
            .inferred_outputs
            .contains(&"/stage/usr/sbin/*".to_string()));
    }

    #[test]
    fn meson_find_program_collects_names_before_keyword() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("meson.build"),
            "project('demo')\nfind_program(['flex', 'win_flex'], required: true)\n",
        )
        .unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert!(report.system_packages.contains(&"flex".to_string()));
    }

    #[test]
    fn cmake_nested_curses_and_apr_dependencies_map_to_debian_packages() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("cmake")).unwrap();
        fs::write(d.path().join("CMakeLists.txt"), "project(demo)\n").unwrap();
        fs::write(
            d.path().join("cmake/readline.cmake"),
            "find_package(Curses)\nfind_path(APR_INCLUDE_DIR apr.h)\n",
        )
        .unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert!(report
            .system_packages
            .contains(&"libncurses-dev".to_string()));
        assert!(report.system_packages.contains(&"libapr1-dev".to_string()));
    }

    #[test]
    fn c_family_name_and_version_are_inferred_with_directory_fallback() {
        for (marker, text, name, version) in [
            (
                "CMakeLists.txt",
                "project(sample VERSION 1.2.3)\n",
                "sample",
                Some("1.2.3"),
            ),
            (
                "meson.build",
                "project('sample', version: '2.3.4')\n",
                "sample",
                Some("2.3.4"),
            ),
            (
                "configure.ac",
                "AC_INIT([sample],[3.4.5])\n",
                "sample",
                Some("3.4.5"),
            ),
        ] {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join(marker), text).unwrap();
            let report = analyze_source(d.path(), None).unwrap();
            assert_eq!(report.name.as_deref(), Some(name), "{marker}");
            assert_eq!(report.version.as_deref(), version, "{marker}");
        }
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("My_Project")).unwrap();
        let root = d.path().join("My_Project");
        fs::create_dir(root.join("auto")).unwrap();
        fs::write(root.join("auto/configure"), "").unwrap();
        assert_eq!(
            analyze_source(&root, None).unwrap().name.as_deref(),
            Some("my-project")
        );
    }

    #[test]
    fn normalizes_package_names_and_versions() {
        assert_eq!(normalize_package_name("HTTPD"), Some("httpd".into()));
        assert_eq!(
            normalize_package_name("My_Cool_App"),
            Some("my-cool-app".into())
        );
        assert_eq!(
            normalize_package_version(" '20devel' "),
            Some("20devel".into())
        );
    }

    #[test]
    fn multiline_meson_project_normalizes_name_and_version() {
        let (name, version) = extract_meson_project(
            "project('postgresql', ['c'], version: '20devel',\n  license: 'PostgreSQL', ...)\n",
        );
        assert_eq!(name.as_deref(), Some("postgresql"));
        assert_eq!(version.as_deref(), Some("20devel"));
    }

    #[test]
    fn meson_option_program_defaults_map_to_packages() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("meson.options"),
            "option('FLEX', type: 'array', value: ['flex', 'win_flex'])\n",
        )
        .unwrap();
        fs::write(
            d.path().join("meson.build"),
            "project('demo')\nfind_program(get_option('FLEX'), native: true)\n",
        )
        .unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert!(report.system_packages.contains(&"flex".to_string()));
    }

    #[test]
    fn udev_headers_map_to_debian_package() {
        assert_eq!(deb_dev_package("udev").as_deref(), Some("libudev-dev"));
        assert_eq!(deb_dev_package("libudev.h").as_deref(), Some("libudev-dev"));
    }

    #[test]
    fn meson_outputs_use_destdir_staging_not_build_tree() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("meson.build"), "project('demo')\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert!(report
            .inferred_outputs
            .contains(&"/stage/usr/bin/*".to_string()));
        assert!(!report.inferred_outputs.contains(&"build/*".to_string()));
    }

    #[test]
    fn cmake_variable_project_name_uses_directory_fallback() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("mysql-server");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "PROJECT(${MYSQL_PROJECT_NAME})\n",
        )
        .unwrap();
        let report = analyze_source(&root, None).unwrap();
        assert_eq!(report.name.as_deref(), Some("mysql-server"));
    }

    #[test]
    fn buildconf_autotools_precedes_windows_cmake_and_detects_apr_stack() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("CMakeLists.txt"),
            "project(httpd)\nset(LIBRARY_EXTENSION .lib)\n",
        )
        .unwrap();
        fs::write(
            d.path().join("configure.in"),
            "find_apr.m4 find_apu.m4 pcre2\n",
        )
        .unwrap();
        fs::write(d.path().join("buildconf"), "apr-1-config\n").unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(report.system, "Autotools");
        assert!(report
            .inferred_commands
            .contains(&"./buildconf --with-apr=apr-1-config".to_string()));
        for package in ["libapr1-dev", "libaprutil1-dev", "libpcre2-dev"] {
            assert!(
                report.system_packages.contains(&package.to_string()),
                "missing {package}: {:?}",
                report.system_packages
            );
        }
    }

    #[test]
    fn toolchain_version_files_select_bookworm_images() {
        for (marker, toolchain_file, toolchain_value, expected) in [
            (
                "go.mod",
                None,
                "module x\ngo 1.22.3\n",
                "golang:1.22-bookworm",
            ),
            (
                "package.json",
                Some(".nvmrc"),
                "v20.11.1\n",
                "node:20-bookworm",
            ),
            (
                "pyproject.toml",
                Some(".python-version"),
                "3.12.4\n",
                "python:3.12-bookworm",
            ),
            (
                "Cargo.toml",
                Some("rust-toolchain.toml"),
                "[toolchain]\nchannel='1.80.1'\n",
                "rust:1.80.1-bookworm",
            ),
        ] {
            let d = tempfile::tempdir().unwrap();
            let contents = match marker {
                "go.mod" => toolchain_value,
                "package.json" => r#"{"name":"demo"}"#,
                "pyproject.toml" => "[project]\nname='demo'\n",
                _ => "[package]\nname='demo'\nversion='1.0'\n",
            };
            fs::write(d.path().join(marker), contents).unwrap();
            if let Some(file) = toolchain_file {
                fs::write(d.path().join(file), toolchain_value).unwrap();
            }
            assert_eq!(
                analyze_source(d.path(), None).unwrap().image,
                expected,
                "{marker}"
            );
        }
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("Cargo.toml"),
            "[package]\nname='demo'\nversion='1.0'\n",
        )
        .unwrap();
        fs::write(
            d.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel='stable'\n",
        )
        .unwrap();
        assert_eq!(
            analyze_source(d.path(), None).unwrap().image,
            "rust:1-bookworm"
        );
    }

    #[test]
    fn c_manifests_extract_libraries_and_map_debian_dev_packages() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("CMakeLists.txt"), "find_package(OpenSSL REQUIRED)\nfind_package(ZLIB REQUIRED)\npkg_check_modules(PC_CURL REQUIRED libcurl>=7.0)\n").unwrap();
        fs::write(d.path().join("meson.build"), "dependency('oniguruma')\n").unwrap();
        fs::write(
            d.path().join("configure.ac"),
            "PKG_CHECK_MODULES([PC_YAML], [yaml])\nAC_CHECK_LIB([bz2], [BZ2_bzRead])\n",
        )
        .unwrap();
        let report = analyze_source(d.path(), None).unwrap();
        assert_eq!(
            report.build_deps,
            ["OpenSSL", "ZLIB", "bz2", "libcurl", "oniguruma", "yaml"]
        );
        for package in [
            "libssl-dev",
            "zlib1g-dev",
            "libbz2-dev",
            "libcurl4-openssl-dev",
            "libonig-dev",
            "libyaml-dev",
        ] {
            assert!(
                report.system_packages.iter().any(|p| p == package),
                "missing {package}: {:?}",
                report.system_packages
            );
        }
    }

    #[test]
    fn c_family_system_packages_match_detected_builder() {
        for (marker, expected) in [
            (
                "CMakeLists.txt",
                vec!["build-essential", "cmake", "pkg-config"],
            ),
            (
                "meson.build",
                vec!["build-essential", "meson", "ninja-build", "pkg-config"],
            ),
            (
                "configure.ac",
                vec![
                    "autoconf",
                    "automake",
                    "build-essential",
                    "libtool",
                    "pkg-config",
                ],
            ),
            ("Makefile", vec!["build-essential"]),
        ] {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join(marker), "").unwrap();
            let report = analyze_source(d.path(), None).unwrap();
            assert_eq!(report.system_packages, expected, "marker {marker}");
        }
    }
}

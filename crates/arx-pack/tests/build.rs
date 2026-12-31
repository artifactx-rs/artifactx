//! Integration tests for the `arx-pack` crate.
//!
//! These build real package artifacts from a sample manifest and read them back
//! to assert the metadata round-trips. The `.deb` is re-parsed inline with
//! `ar`, `tar`, and `flate2` (no dependency on the sibling `arx-debrepo` crate)
//! to keep this crate standalone.

use std::io::Read;
use std::path::Path;

use arx_pack::{Backend, CargoManifestOptions, Format, Manifest};

/// Write a sample payload file and return a manifest referencing it.
fn sample_manifest(dir: &Path) -> Manifest {
    let payload = dir.join("hello");
    std::fs::write(&payload, b"#!/bin/sh\necho hello\n").unwrap();

    let toml = format!(
        r#"
        name = "hello"
        version = "1.2.3"
        arch = "amd64"
        maintainer = "Jane Dev <jane@example.com>"
        description = "A friendly greeter"
        license = "MIT"
        section = "utils"
        depends = ["libc6"]

        [[files]]
        source = "{}"
        dest = "/usr/bin/hello"
        mode = "0755"
        "#,
        payload.display()
    );
    Manifest::from_toml_str(&toml).expect("manifest parses")
}

#[test]
fn cargo_toml_derives_manifest() {
    let cargo = r#"
        [package]
        name = "greeter"
        version = "0.3.0"
        edition = "2021"
        description = "A friendly greeter"
        license = "MIT"
        authors = ["Jane Dev <jane@example.com>"]

        [package.metadata.arx]
        section = "utils"
        depends = ["libc6"]
        provides = ["greet"]
    "#;
    let m = Manifest::from_cargo_toml(cargo).unwrap();
    assert_eq!(m.name, "greeter");
    assert_eq!(m.version, "0.3.0");
    assert_eq!(m.maintainer, "Jane Dev <jane@example.com>"); // from authors
    assert_eq!(m.section.as_deref(), Some("utils"));
    assert_eq!(m.depends, vec!["libc6".to_string()]);
    assert_eq!(m.provides, vec!["greet".to_string()]);
    // Convention: with no [[files]], default to .../target/release/<name> →
    // /usr/bin/<name>. In a workspace the target dir is at the workspace root.
    // The bin name is the package name (no [[bin]] override in test input).
    assert_eq!(m.files.len(), 1);
    assert!(
        m.files[0].source.ends_with("target/release/greeter"),
        "source should end with target/release/greeter, got: {}",
        m.files[0].source
    );
    assert_eq!(m.files[0].dest, "/usr/bin/greeter");
}

#[test]
fn cargo_toml_options_select_target_profile_and_target_dir() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("custom-target");
    let cargo = r#"
        [package]
        name = "greeter"
        version = "0.3.0"
        edition = "2021"
        description = "A friendly greeter"
        license = "MIT"

        [[bin]]
        name = "hello-greeter"
        path = "src/main.rs"

        [package.metadata.arx]
        maintainer = "Jane Dev <jane@example.com>"
    "#;
    let options = CargoManifestOptions {
        target_dir: Some(target_dir.clone()),
        target: Some("aarch64-unknown-linux-gnu".to_string()),
        profile: "dev".to_string(),
    };

    let m = Manifest::from_cargo_toml_at_with_options(cargo, dir.path(), &options).unwrap();

    assert_eq!(m.files.len(), 1);
    assert_eq!(
        m.files[0].source,
        target_dir
            .join("aarch64-unknown-linux-gnu")
            .join("debug")
            .join("hello-greeter")
            .to_string_lossy()
    );
    assert_eq!(m.files[0].dest, "/usr/bin/hello-greeter");
}

#[test]
fn cargo_toml_reads_config_target_dir_from_crate_root() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "[build]\ntarget-dir = \"build-cache\"\n",
    )
    .unwrap();
    let cargo = r#"
        [package]
        name = "configured"
        version = "0.3.0"
        edition = "2021"
        description = "configured target"
        license = "MIT"

        [package.metadata.arx]
        maintainer = "Jane Dev <jane@example.com>"
    "#;

    let m = Manifest::from_cargo_toml_at(cargo, dir.path()).unwrap();

    assert_eq!(
        m.files[0].source,
        dir.path()
            .join("build-cache")
            .join("release")
            .join("configured")
            .to_string_lossy()
    );
}

#[test]
fn cargo_toml_resolves_workspace_inherited_fields_from_root() {
    let dir = tempfile::tempdir().unwrap();
    let crate_root = dir.path().join("crates/app");
    std::fs::create_dir_all(&crate_root).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        r#"
        [workspace]
        members = ["crates/app"]

        [workspace.package]
        version = "1.2.3"
        license = "Apache-2.0"
        authors = ["Workspace Dev <workspace@example.com>"]
        description = "Workspace description"
        "#,
    )
    .unwrap();
    let cargo = r#"
        [package]
        name = "workspace-app"
        version.workspace = true
        license.workspace = true
        authors.workspace = true
        description.workspace = true
        edition = "2021"
    "#;

    let m = Manifest::from_cargo_toml_at(cargo, &crate_root).unwrap();

    assert_eq!(m.version, "1.2.3");
    assert_eq!(m.license, "Apache-2.0");
    assert_eq!(m.description, "Workspace description");
    assert_eq!(m.maintainer, "Workspace Dev <workspace@example.com>");
    assert!(
        m.files[0].source.ends_with("target/release/workspace-app"),
        "workspace default source should use workspace target dir, got {}",
        m.files[0].source
    );
}

#[test]
fn cargo_toml_multiple_bins_require_explicit_files() {
    let dir = tempfile::tempdir().unwrap();
    let cargo = r#"
        [package]
        name = "multi"
        version = "0.3.0"
        edition = "2021"
        description = "multi"
        license = "MIT"

        [[bin]]
        name = "one"
        path = "src/one.rs"

        [[bin]]
        name = "two"
        path = "src/two.rs"
    "#;

    let err = Manifest::from_cargo_toml_at(cargo, dir.path()).unwrap_err();

    assert!(
        err.to_string().contains("multiple [[bin]]"),
        "expected multiple-bin guidance, got: {err}"
    );
}

#[test]
fn cargo_toml_multiple_bins_allow_explicit_files() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"payload\n").unwrap();
    let cargo = format!(
        r#"
        [package]
        name = "multi"
        version = "0.3.0"
        edition = "2021"
        description = "multi"
        license = "MIT"

        [[bin]]
        name = "one"
        path = "src/one.rs"

        [[bin]]
        name = "two"
        path = "src/two.rs"

        [[package.metadata.arx.files]]
        source = "{}"
        dest = "/usr/bin/one"
        mode = "0755"
        "#,
        payload.display()
    );

    let m = Manifest::from_cargo_toml_at(&cargo, dir.path()).unwrap();

    assert_eq!(m.files.len(), 1);
    assert_eq!(m.files[0].source, payload.to_string_lossy());
}

#[test]
fn cargo_toml_without_package_errors() {
    // A workspace root has no [package].
    let err = Manifest::from_cargo_toml("[workspace]\nmembers = []\n").unwrap_err();
    assert!(err.to_string().contains("no [package]"));
}

#[test]
fn cargo_toml_reads_cargo_deb_metadata_assets_and_relationships() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("cargo-out");
    let cargo = r#"
        [package]
        name = "greeter"
        version = "1.2.3"
        edition = "2021"

        [package.metadata.deb]
        maintainer = "Deb Packager <deb@example.com>"
        section = "utils"
        depends = "$auto, libc6 (>= 2.34)"
        conflicts = ["old-greeter"]
        provides = "greeter-cli"
        replaces = ["legacy-greeter"]
        conf-files = ["/usr/share/doc/greeter/README"]
        assets = [
          ["target/release/greeter", "usr/bin/", "755"],
          ["README.md", "/usr/share/doc/greeter/README", "644"],
        ]
    "#;
    let options = CargoManifestOptions {
        target_dir: Some(target_dir.clone()),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        profile: "release".to_string(),
    };

    let m = Manifest::from_cargo_toml_at_with_options(cargo, dir.path(), &options).unwrap();

    assert_eq!(m.maintainer, "Deb Packager <deb@example.com>");
    assert_eq!(m.section.as_deref(), Some("utils"));
    assert_eq!(m.depends, vec!["libc6 (>= 2.34)".to_string()]);
    assert_eq!(m.conflicts, vec!["old-greeter".to_string()]);
    assert_eq!(m.provides, vec!["greeter-cli".to_string()]);
    assert_eq!(m.replaces, vec!["legacy-greeter".to_string()]);
    assert_eq!(
        m.config_files,
        vec!["/usr/share/doc/greeter/README".to_string()]
    );
    assert_eq!(m.files.len(), 2);
    assert_eq!(
        m.files[0].source,
        target_dir
            .join("x86_64-unknown-linux-gnu")
            .join("release")
            .join("greeter")
            .to_string_lossy()
    );
    assert_eq!(m.files[0].dest, "/usr/bin/greeter");
    assert_eq!(m.files[0].mode, "0755");
    assert_eq!(
        m.files[1].source,
        dir.path().join("README.md").to_string_lossy()
    );
    assert_eq!(m.files[1].dest, "/usr/share/doc/greeter/README");
    assert_eq!(m.files[1].mode, "0644");
}

#[test]
fn cargo_toml_reads_generate_rpm_metadata_assets() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("cargo-out");
    let cargo = r#"
        [package]
        name = "rpmtool"
        version = "1.2.3"
        edition = "2021"

        [package.metadata.generate-rpm]
        summary = "RPM tool package"
        license = "Apache-2.0"
        requires = ["libc"]
        conflicts = ["oldrpm"]
        provides = ["rpmtool"]
        obsoletes = ["oldtool"]

        [[package.metadata.generate-rpm.assets]]
        source = "target/release/rpmtool"
        dest = "/usr/bin/rpmtool"
        mode = "755"
        config = true
    "#;
    let options = CargoManifestOptions {
        target_dir: Some(target_dir.clone()),
        target: None,
        profile: "release".to_string(),
    };

    let m = Manifest::from_cargo_toml_at_with_options(cargo, dir.path(), &options).unwrap();

    assert_eq!(m.description, "RPM tool package");
    assert_eq!(m.license, "Apache-2.0");
    assert_eq!(m.depends, vec!["libc".to_string()]);
    assert_eq!(m.conflicts, vec!["oldrpm".to_string()]);
    assert_eq!(m.provides, vec!["rpmtool".to_string()]);
    assert_eq!(m.replaces, vec!["oldtool".to_string()]);
    assert_eq!(m.files.len(), 1);
    assert_eq!(
        m.files[0].source,
        target_dir.join("release").join("rpmtool").to_string_lossy()
    );
    assert_eq!(m.files[0].dest, "/usr/bin/rpmtool");
    assert_eq!(m.files[0].mode, "0755");
    assert!(m.files[0].config);
}

#[test]
fn cargo_toml_reads_legacy_rpm_files_and_targets() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("cargo-out");
    let cargo = r#"
        [package]
        name = "legacytool"
        version = "1.2.3"
        edition = "2021"

        [package.metadata.rpm]
        summary = "Legacy RPM package"
        group = "Applications/System"
        requires = { bash = "*" }

        [package.metadata.rpm.files]
        "etc/legacy.conf" = { path = "/etc/legacy.conf", mode = "600", config = true }

        [package.metadata.rpm.targets]
        legacytool = { path = "/usr/bin/legacytool" }
    "#;
    let options = CargoManifestOptions {
        target_dir: Some(target_dir.clone()),
        target: None,
        profile: "release".to_string(),
    };

    let m = Manifest::from_cargo_toml_at_with_options(cargo, dir.path(), &options).unwrap();

    assert_eq!(m.description, "Legacy RPM package");
    assert_eq!(m.rpm_group(), Some("Applications/System"));
    assert_eq!(m.depends, vec!["bash".to_string()]);
    assert_eq!(m.files.len(), 2);
    assert_eq!(
        m.files[0].source,
        dir.path().join("etc/legacy.conf").to_string_lossy()
    );
    assert_eq!(m.files[0].dest, "/etc/legacy.conf");
    assert_eq!(m.files[0].mode, "0600");
    assert!(m.files[0].config);
    assert_eq!(
        m.files[1].source,
        target_dir
            .join("release")
            .join("legacytool")
            .to_string_lossy()
    );
    assert_eq!(m.files[1].dest, "/usr/bin/legacytool");
    assert_eq!(m.files[1].mode, "0755");
}

#[test]
fn arx_metadata_overlays_compat_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("arx-bin");
    std::fs::write(&payload, b"#!/bin/sh\n").unwrap();
    let cargo = format!(
        r#"
        [package]
        name = "overlay"
        version = "1.2.3"
        edition = "2021"

        [package.metadata.deb]
        maintainer = "Compat Packager <compat@example.com>"
        section = "compat"
        depends = ["compat-lib"]
        assets = [["target/release/overlay", "/usr/bin/compat-overlay", "755"]]

        [package.metadata.arx]
        maintainer = "Arx Packager <arx@example.com>"
        section = "arx"
        depends = ["arx-lib"]

        [[package.metadata.arx.files]]
        source = "{}"
        dest = "/usr/bin/arx-overlay"
        mode = "0755"
        "#,
        payload.display()
    );

    let m = Manifest::from_cargo_toml_at(&cargo, dir.path()).unwrap();

    assert_eq!(m.maintainer, "Arx Packager <arx@example.com>");
    assert_eq!(m.section.as_deref(), Some("arx"));
    assert_eq!(m.depends, vec!["arx-lib".to_string()]);
    assert_eq!(m.files.len(), 1);
    assert_eq!(m.files[0].source, payload.to_string_lossy());
    assert_eq!(m.files[0].dest, "/usr/bin/arx-overlay");
}

#[test]
fn manifest_round_trip() {
    let toml = r#"
        name = "demo"
        version = "0.1.0"
        arch = "x86_64"
        maintainer = "Dev <dev@example.com>"
        description = "line one\nline two"
        license = "Apache-2.0"

        [[files]]
        source = "/tmp/x"
        dest = "/opt/demo/x"
        mode = "0644"
    "#;
    let m = Manifest::from_toml_str(toml).unwrap();
    assert_eq!(m.name, "demo");
    assert_eq!(m.version, "0.1.0");
    assert_eq!(m.arch, "x86_64");
    assert_eq!(m.files.len(), 1);
    assert_eq!(m.files[0].dest, "/opt/demo/x");
    assert_eq!(m.files[0].mode_bits().unwrap(), 0o644);
}

#[test]
fn deb_is_byte_reproducible() {
    let dir = tempfile::tempdir().unwrap();
    let m = sample_manifest(dir.path());
    let a = arx_pack::build_deb(&m, &dir.path().join("a")).unwrap();
    let b = arx_pack::build_deb(&m, &dir.path().join("b")).unwrap();
    assert_eq!(
        std::fs::read(&a).unwrap(),
        std::fs::read(&b).unwrap(),
        ".deb must be byte-for-byte reproducible across builds"
    );
}

#[test]
fn rpm_is_byte_reproducible_and_has_fixed_build_time() {
    let dir = tempfile::tempdir().unwrap();
    let m = sample_manifest(dir.path());
    let a = arx_pack::build_rpm(&m, &dir.path().join("a")).unwrap();
    let b = arx_pack::build_rpm(&m, &dir.path().join("b")).unwrap();
    assert_eq!(
        std::fs::read(&a).unwrap(),
        std::fs::read(&b).unwrap(),
        ".rpm must be byte-for-byte reproducible across builds"
    );
    // Verify the build time is the deterministic epoch, not wall-clock. Nix and
    // other reproducible-build environments may set SOURCE_DATE_EPOCH globally.
    let expected_epoch = u64::from(arx_pack::resolve_source_epoch());
    let pkg = rpm::Package::open(&a).expect("rpm re-opens for timestamp check");
    let build_time = pkg
        .metadata
        .get_build_time()
        .expect("rpm must have a build_time header");
    assert_eq!(
        build_time, expected_epoch,
        "rpm build_time must follow SOURCE_DATE_EPOCH/default reproducibility epoch"
    );
}

#[test]
fn unknown_arch_is_rejected_not_silently_defaulted() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("x");
    std::fs::write(&src, b"x").unwrap();
    let m = Manifest::from_toml_str(&format!(
        "name='a'\nversion='1'\narch='bogus42'\nmaintainer='T<t@x>'\ndescription='d'\nlicense='MIT'\n[[files]]\nsource='{}'\ndest='/x'\nmode='0644'\n",
        src.display()
    )).unwrap();
    let err = arx_pack::build_deb(&m, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("unknown architecture"),
        "expected 'unknown architecture' error, got: {err}"
    );
    let err = arx_pack::build_rpm(&m, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("unknown architecture"),
        "expected 'unknown architecture' error, got: {err}"
    );
}

#[test]
fn non_regular_file_source_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let sym = dir.path().join("link");
    std::os::unix::fs::symlink("/tmp", &sym).unwrap();
    let m = Manifest::from_toml_str(&format!(
        "name='a'\nversion='1'\narch='amd64'\nmaintainer='T<t@x>'\ndescription='d'\nlicense='MIT'\n[[files]]\nsource='{}'\ndest='/x'\nmode='0644'\n",
        sym.display()
    )).unwrap();
    let err = arx_pack::build_deb(&m, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("symbolic link"),
        "expected 'symbolic link' error, got: {err}"
    );
}

#[test]
fn builds_and_reparses_deb() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());

    let deb_path = arx_pack::build_deb(&manifest, dir.path()).expect("deb builds");
    assert!(deb_path.exists());
    assert_eq!(
        deb_path.file_name().unwrap().to_str().unwrap(),
        "hello_1.2.3_amd64.deb"
    );

    let control = read_deb_control(&deb_path);
    assert!(
        control.contains("Package: hello"),
        "control missing Package:\n{control}"
    );
    assert!(
        control.contains("Version: 1.2.3"),
        "control missing Version:\n{control}"
    );
    assert!(
        control.contains("Architecture: amd64"),
        "control missing Architecture:\n{control}"
    );
    assert!(
        control.contains("Depends: libc6"),
        "control missing Depends:\n{control}"
    );

    // The data tarball must carry the file at its install path.
    let data_names = read_deb_data_names(&deb_path);
    assert!(
        data_names.iter().any(|n| n.ends_with("usr/bin/hello")),
        "data.tar.gz missing the installed file: {data_names:?}"
    );
}

#[test]
fn builds_and_reparses_rpm() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());

    let rpm_path = arx_pack::build_rpm(&manifest, dir.path()).expect("rpm builds");
    assert!(rpm_path.exists());

    let pkg = rpm::Package::open(&rpm_path).expect("rpm re-opens");
    assert_eq!(pkg.metadata.get_name().unwrap(), "hello");
    assert_eq!(pkg.metadata.get_version().unwrap(), "1.2.3");
    assert_eq!(pkg.metadata.get_arch().unwrap(), "x86_64");
}

#[test]
fn rpm_preserves_rich_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("rich");
    std::fs::write(&payload, b"#!/bin/sh\n").unwrap();

    let manifest = Manifest::from_toml_str(&format!(
        r#"
        name = "rich"
        version = "1.0.0"
        arch = "x86_64"
        maintainer = "Dev <dev@example.com>"
        description = "rich dependency"
        license = "MIT"
        depends = ["(pkgBB >= 2.0 or pkgCC >= 3.0)"]

        [[files]]
        source = "{}"
        dest = "/usr/bin/rich"
        mode = "0755"
        "#,
        payload.display(),
    ))
    .unwrap();

    let rpm_path = arx_pack::build_rpm(&manifest, dir.path()).expect("rpm builds");
    let pkg = rpm::Package::open(&rpm_path).expect("rpm re-opens");
    let requires = pkg.metadata.get_requires().expect("requires readable");

    let rich = requires
        .iter()
        .find(|dep| dep.name == "(pkgBB >= 2.0 or pkgCC >= 3.0)")
        .expect("rich dependency kept verbatim");
    assert_eq!(rich.flags, rpm::DependencyFlags::ANY, "{rich:?}");
    assert!(rich.version.is_empty(), "{rich:?}");
}

#[test]
fn rpm_encodes_versioned_requires() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("versioned");
    std::fs::write(&payload, b"#!/bin/sh\n").unwrap();

    let manifest = Manifest::from_toml_str(&format!(
        r#"
        name = "versioned"
        version = "1.0.0"
        arch = "x86_64"
        maintainer = "Dev <dev@example.com>"
        description = "versioned dependencies"
        license = "MIT"
        depends = ["postgresql-18 >= 18.7", "libc"]

        [[files]]
        source = "{}"
        dest = "/usr/bin/versioned"
        mode = "0755"
        "#,
        payload.display(),
    ))
    .unwrap();

    let rpm_path = arx_pack::build_rpm(&manifest, dir.path()).expect("rpm builds");
    let pkg = rpm::Package::open(&rpm_path).expect("rpm re-opens");
    let requires = pkg.metadata.get_requires().expect("requires readable");

    let pg = requires
        .iter()
        .find(|dep| dep.name == "postgresql-18")
        .expect("versioned requires entry present");
    assert_eq!(pg.version, "18.7", "{pg:?}");
    assert_eq!(
        pg.flags,
        rpm::DependencyFlags::GREATER | rpm::DependencyFlags::EQUAL,
        "{pg:?}"
    );

    let libc = requires
        .iter()
        .find(|dep| dep.name == "libc")
        .expect("unversioned requires entry present");
    assert_eq!(libc.flags, rpm::DependencyFlags::ANY, "{libc:?}");
}

#[test]
fn builds_apk() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let apk_path = arx_pack::build_apk(&manifest, dir.path()).expect("apk builds");
    assert!(apk_path.exists());
    // APK is a gzipped tar — verify the structure.
    let data = std::fs::read(&apk_path).unwrap();
    let gz = flate2::read::MultiGzDecoder::new(data.as_slice());
    let mut archive = tar::Archive::new(gz);
    let mut has_pkinfo = false;
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        if name == ".PKGINFO" {
            has_pkinfo = true;
            use std::io::Read;
            let mut s = String::new();
            entry.take(1024).read_to_string(&mut s).unwrap();
            assert!(s.contains("pkgname = hello"), "PKGINFO: {s}");
            assert!(s.contains("pkgver = 1.2.3-r0"));
            // Without a size, apk installs nothing and still reports success.
            assert!(s.contains("size = 21"), "PKGINFO: {s}");
        }
    }
    assert!(has_pkinfo, "APK must contain .PKGINFO");
}

#[test]
fn builds_arch_pkg() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let arch_path = arx_pack::build_arch_pkg(&manifest, dir.path()).expect("arch pkg builds");
    assert!(arch_path.exists());
    assert!(arch_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("hello-1.2.3-1-x86_64.pkg.tar.zst"));

    let (names, pkginfo, buildinfo, mtree) = read_arch_package(&arch_path);
    assert!(names.iter().any(|name| name == ".BUILDINFO"), "{names:?}");
    assert!(names.iter().any(|name| name == ".MTREE"), "{names:?}");
    assert!(names.iter().any(|name| name == ".PKGINFO"), "{names:?}");
    assert!(
        names.iter().any(|name| name == "usr/bin/hello"),
        "{names:?}"
    );
    assert!(pkginfo.contains("pkgname = hello"), "PKGINFO:\n{pkginfo}");
    assert!(
        pkginfo.contains("xdata = pkgtype=pkg"),
        "PKGINFO:\n{pkginfo}"
    );
    assert!(pkginfo.contains("pkgver = 1.2.3-1"), "PKGINFO:\n{pkginfo}");
    assert!(pkginfo.contains("arch = x86_64"), "PKGINFO:\n{pkginfo}");
    assert!(pkginfo.contains("depend = libc6"), "PKGINFO:\n{pkginfo}");
    assert!(buildinfo.contains("format = 2"), "BUILDINFO:\n{buildinfo}");
    assert!(
        mtree.contains("./usr/bin/hello type=file"),
        "MTREE:\n{mtree}"
    );
    assert!(
        mtree.contains("sha256digest="),
        "MTREE should carry file digests:\n{mtree}"
    );
}

#[test]
fn arch_pkg_wraps_maintainer_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("hello");
    let postinst = dir.path().join("postinst.sh");
    std::fs::write(&payload, b"#!/bin/sh\necho hello\n").unwrap();
    std::fs::write(&postinst, b"cat <<EOF\ninstalled\nEOF\n").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        r#"
        name = "scripted"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "scripted"
        license = "MIT"

        [[files]]
        source = "{}"
        dest = "/usr/bin/scripted"
        mode = "0755"

        [scripts]
        postinst = "{}"
        "#,
        payload.display(),
        postinst.display()
    ))
    .unwrap();

    let arch = arx_pack::build_arch_pkg(&manifest, dir.path()).unwrap();
    let install = read_arch_text_entry(&arch, ".INSTALL");
    assert!(
        install.contains("post_install()"),
        "INSTALL missing post_install wrapper:\n{install}"
    );
    assert!(
        install.contains("cat <<EOF\ninstalled\nEOF\n"),
        "INSTALL missing verbatim script body:\n{install}"
    );
    let (_, _, _, mtree) = read_arch_package(&arch);
    assert!(mtree.contains("./.INSTALL type=file"), "MTREE:\n{mtree}");
}

#[test]
fn config_file_marking_maps_to_deb_conffiles_and_rpm_flags() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("app.conf");
    let bin = dir.path().join("demo");
    std::fs::write(&conf, b"listen = 127.0.0.1\n").unwrap();
    std::fs::write(&bin, b"#!/bin/sh\n").unwrap();

    let toml = format!(
        r#"
        name = "config-demo"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "config demo"
        license = "MIT"

        [[files]]
        source = "{}"
        dest = "/etc/config-demo/app.conf"
        mode = "0644"
        config = true

        [[files]]
        source = "{}"
        dest = "/usr/bin/config-demo"
        mode = "0755"
        "#,
        conf.display(),
        bin.display()
    );
    let manifest = Manifest::from_toml_str(&toml).unwrap();

    let deb = arx_pack::build_deb(&manifest, &dir.path().join("deb")).unwrap();
    let conffiles = read_deb_control_entry(&deb, "conffiles");
    assert_eq!(conffiles, "/etc/config-demo/app.conf\n");

    let rpm = arx_pack::build_rpm(&manifest, &dir.path().join("rpm")).unwrap();
    let pkg = rpm::Package::open(&rpm).unwrap();
    let entries = pkg.metadata.get_file_entries().unwrap();
    let rpm_conf = entries
        .iter()
        .find(|f| f.path() == Path::new("/etc/config-demo/app.conf"))
        .unwrap_or_else(|| panic!("rpm missing config file entry: {entries:?}"));
    assert_eq!(
        rpm_conf.flags(),
        rpm::FileFlags::CONFIG | rpm::FileFlags::NOREPLACE
    );

    // APK has no package-level config marker in the package metadata we emit;
    // the config flag is intentionally a no-op there until Alpine-specific
    // backup semantics are designed.
    let apk = arx_pack::build_apk(&manifest, &dir.path().join("apk")).unwrap();
    let apk_names = read_apk_names(&apk);
    assert!(
        apk_names.iter().any(|n| n == "etc/config-demo/app.conf"),
        "apk should still carry the config file as a normal payload: {apk_names:?}"
    );

    let arch = arx_pack::build_arch_pkg(&manifest, &dir.path().join("arch")).unwrap();
    let (_, pkginfo, _, _) = read_arch_package(&arch);
    assert!(
        pkginfo.contains("backup = etc/config-demo/app.conf"),
        "Arch PKGINFO should mark config files as backup entries:\n{pkginfo}"
    );
}

#[test]
fn config_files_marks_expanded_directory_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc");
    std::fs::create_dir_all(&etc).unwrap();
    std::fs::write(etc.join("settings.toml"), b"enabled = true\n").unwrap();
    std::fs::write(etc.join("runtime.toml"), b"workers = 2\n").unwrap();

    let toml = format!(
        r#"
        name = "dir-config"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "dir config"
        license = "MIT"
        config_files = ["/etc/dir-config/settings.toml"]

        [[dirs]]
        source = "{}"
        dest = "/etc/dir-config"
        "#,
        etc.display()
    );
    let manifest = Manifest::from_toml_str(&toml).unwrap();
    let deb = arx_pack::build_deb(&manifest, &dir.path().join("deb")).unwrap();
    let conffiles = read_deb_control_entry(&deb, "conffiles");
    assert_eq!(conffiles, "/etc/dir-config/settings.toml\n");
}

#[test]
fn config_files_paths_are_validated_against_installed_files() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"x\n").unwrap();

    let missing = Manifest::from_toml_str(&format!(
        r#"
        name = "bad-config"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "bad config"
        license = "MIT"
        config_files = ["/etc/bad-config/missing.toml"]

        [[files]]
        source = "{}"
        dest = "/etc/bad-config/present.toml"
        mode = "0644"
        "#,
        payload.display()
    ))
    .unwrap();
    let err = arx_pack::validate_sources(&missing).unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match any installed file"),
        "missing config path should fail loud, got: {err}"
    );

    let relative = Manifest::from_toml_str(&format!(
        r#"
        name = "relative-config"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "relative config"
        license = "MIT"
        config_files = ["etc/relative.conf"]

        [[files]]
        source = "{}"
        dest = "/etc/relative.conf"
        mode = "0644"
        "#,
        payload.display()
    ))
    .unwrap();
    let err = arx_pack::validate_sources(&relative).unwrap_err();
    assert!(
        err.to_string().contains("must be an absolute package path"),
        "relative config path should fail loud, got: {err}"
    );
}

#[test]
fn directory_entries_expand_into_all_native_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    std::fs::create_dir_all(assets.join("css")).unwrap();
    std::fs::write(assets.join("index.html"), b"<h1>Hello</h1>\n").unwrap();
    std::fs::write(assets.join("css/style.css"), b"body { color: #222; }\n").unwrap();

    let toml = format!(
        r#"
        name = "web-assets"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "static assets"
        license = "MIT"

        [[dirs]]
        source = "{}"
        dest = "/usr/share/web-assets"
        file_mode = "0644"
        dir_mode = "0755"
        "#,
        assets.display()
    );
    let manifest = Manifest::from_toml_str(&toml).unwrap();
    assert_eq!(manifest.dirs.len(), 1);
    assert_eq!(manifest.dirs[0].file_mode_bits().unwrap(), 0o644);
    assert_eq!(manifest.dirs[0].dir_mode_bits().unwrap(), 0o755);

    let deb = arx_pack::build_deb(&manifest, &dir.path().join("deb")).unwrap();
    let deb_names = read_deb_data_names(&deb);
    assert!(
        deb_names
            .iter()
            .any(|n| n.trim_start_matches("./") == "usr/share/web-assets/"),
        "deb data.tar missing expanded root dir: {deb_names:?}"
    );
    assert!(
        deb_names
            .iter()
            .any(|n| n.trim_start_matches("./") == "usr/share/web-assets/css/style.css"),
        "deb data.tar missing expanded nested file: {deb_names:?}"
    );

    let rpm = arx_pack::build_rpm(&manifest, &dir.path().join("rpm")).unwrap();
    let rpm_pkg = rpm::Package::open(&rpm).unwrap();
    let rpm_paths = rpm_pkg.metadata.get_file_paths().unwrap();
    assert!(
        rpm_paths
            .iter()
            .any(|p| p == Path::new("/usr/share/web-assets/index.html")),
        "rpm missing expanded directory file: {rpm_paths:?}"
    );
    assert!(
        rpm_paths
            .iter()
            .any(|p| p == Path::new("/usr/share/web-assets/css/style.css")),
        "rpm missing expanded nested file: {rpm_paths:?}"
    );

    let apk = arx_pack::build_apk(&manifest, &dir.path().join("apk")).unwrap();
    let apk_names = read_apk_names(&apk);
    assert!(
        apk_names.iter().any(|n| n == "usr/share/web-assets/"),
        "apk missing expanded root dir: {apk_names:?}"
    );
    assert!(
        apk_names
            .iter()
            .any(|n| n == "usr/share/web-assets/css/style.css"),
        "apk missing expanded nested file: {apk_names:?}"
    );

    let arch = arx_pack::build_arch_pkg(&manifest, &dir.path().join("arch")).unwrap();
    let (arch_names, _, _, arch_mtree) = read_arch_package(&arch);
    assert!(
        arch_names.iter().any(|n| n == "usr/share/web-assets"),
        "Arch package missing expanded root dir: {arch_names:?}"
    );
    assert!(
        arch_names
            .iter()
            .any(|n| n == "usr/share/web-assets/css/style.css"),
        "Arch package missing expanded nested file: {arch_names:?}"
    );
    assert!(
        arch_mtree.contains("./usr/share/web-assets/css/style.css type=file"),
        "Arch mtree missing expanded nested file: {arch_mtree}"
    );
}

#[test]
fn directory_entries_reject_symlinks_and_duplicate_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("app.conf"), b"from dir\n").unwrap();
    std::os::unix::fs::symlink("app.conf", assets.join("link.conf")).unwrap();

    let symlink_manifest = Manifest::from_toml_str(&format!(
        "name='a'\nversion='1'\narch='amd64'\nmaintainer='T<t@x>'\ndescription='d'\nlicense='MIT'\n[[dirs]]\nsource='{}'\ndest='/etc/a'\n",
        assets.display()
    ))
    .unwrap();
    let err = arx_pack::build_deb(&symlink_manifest, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("symbolic link"),
        "expected symlink rejection, got: {err}"
    );

    std::fs::remove_file(assets.join("link.conf")).unwrap();
    let explicit = dir.path().join("explicit.conf");
    std::fs::write(&explicit, b"explicit\n").unwrap();
    let duplicate_manifest = Manifest::from_toml_str(&format!(
        "name='a'\nversion='1'\narch='amd64'\nmaintainer='T<t@x>'\ndescription='d'\nlicense='MIT'\n[[files]]\nsource='{}'\ndest='/etc/a/app.conf'\nmode='0644'\n[[dirs]]\nsource='{}'\ndest='/etc/a'\n",
        explicit.display(),
        assets.display()
    ))
    .unwrap();
    let err = arx_pack::build_deb(&duplicate_manifest, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("duplicate package destination"),
        "expected duplicate destination rejection, got: {err}"
    );
}

#[test]
fn backend_native_builds_all_formats() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let backend = Backend::Native;
    let deb = backend.build(&manifest, Format::Deb, dir.path()).unwrap();
    let rpm = backend.build(&manifest, Format::Rpm, dir.path()).unwrap();
    let apk = backend.build(&manifest, Format::Apk, dir.path()).unwrap();
    let arch = backend.build(&manifest, Format::Arch, dir.path()).unwrap();
    assert!(deb.exists() && rpm.exists() && apk.exists() && arch.exists());
    // Definitions are rendered directly; `Format` stays archive-only so the
    // public enum does not grow (source compatibility, ADR-0030).
    let nix = arx_pack::build_nix(&manifest, dir.path()).unwrap();
    let guix = arx_pack::build_guix(&manifest, dir.path()).unwrap();
    assert!(nix.exists() && guix.exists());
}

#[test]
fn backend_docker_builds_in_container() {
    // Docker backend requires docker CLI + arx binary. Skip if absent.
    if !std::process::Command::new("docker")
        .arg("version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        eprintln!("skipping — docker not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let backend = Backend::Docker {
        image: "debian:bookworm-slim".into(),
    };
    match backend.build(&manifest, Format::Deb, dir.path()) {
        Ok(deb_path) => {
            assert!(deb_path.exists());
            // Verify the output is a valid .deb.
            let control = read_deb_control(&deb_path);
            assert!(
                control.contains("Package: hello"),
                "container-built deb: {control}"
            );
        }
        Err(e) => {
            // May fail if image not pulled, Docker not running, etc. Skip.
            eprintln!("Docker build skipped: {e}");
        }
    }
}

#[test]
fn relationship_fields_and_scripts_in_deb() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello"), b"#!/bin/sh\n").unwrap();
    let postinst = dir.path().join("postinst.sh");
    std::fs::write(&postinst, b"#!/bin/sh\nset -e\n").unwrap();

    let toml = format!(
        r#"
        name = "hello"
        version = "1.0.0"
        arch = "amd64"
        maintainer = "Dev <dev@example.com>"
        description = "greeter"
        license = "MIT"
        depends = ["libc6"]
        conflicts = ["hello-old"]
        provides = ["greeter"]
        replaces = ["hello-old"]

        [scripts]
        postinst = "{postinst}"

        [[files]]
        source = "{payload}"
        dest = "/usr/bin/hello"
        mode = "0755"
        "#,
        postinst = postinst.display(),
        payload = dir.path().join("hello").display(),
    );
    let manifest = Manifest::from_toml_str(&toml).unwrap();
    let deb = arx_pack::build_deb(&manifest, dir.path()).unwrap();

    let control = read_deb_control(&deb);
    assert!(control.contains("Conflicts: hello-old"), "{control}");
    assert!(control.contains("Provides: greeter"), "{control}");
    assert!(control.contains("Replaces: hello-old"), "{control}");

    // The maintainer script must be embedded in control.tar.gz.
    let names = read_control_tar_names(&deb);
    assert!(
        names
            .iter()
            .any(|n| n.trim_start_matches("./") == "postinst"),
        "control.tar missing postinst: {names:?}"
    );
}

// --- inline .deb re-parsing helpers (ar + tar + flate2) ---

/// Return the entry names inside an `.apk` tarball.
fn read_apk_names(path: &Path) -> Vec<String> {
    let data = std::fs::read(path).unwrap();
    let gz = flate2::read::MultiGzDecoder::new(data.as_slice());
    let mut archive = tar::Archive::new(gz);
    archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// Return entry names and key text metadata from an Arch `.pkg.tar.zst`.
fn read_arch_package(path: &Path) -> (Vec<String>, String, String, String) {
    let data = std::fs::read(path).unwrap();
    let tar_bytes = zstd::stream::decode_all(data.as_slice()).unwrap();
    let mut archive = tar::Archive::new(tar_bytes.as_slice());
    let mut names = Vec::new();
    let mut pkginfo = String::new();
    let mut buildinfo = String::new();
    let mut mtree = String::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        names.push(name.clone());
        match name.as_str() {
            ".PKGINFO" => {
                entry.read_to_string(&mut pkginfo).unwrap();
            }
            ".BUILDINFO" => {
                entry.read_to_string(&mut buildinfo).unwrap();
            }
            ".MTREE" => {
                let mut gz = Vec::new();
                entry.read_to_end(&mut gz).unwrap();
                let mut decoder = flate2::read::GzDecoder::new(gz.as_slice());
                decoder.read_to_string(&mut mtree).unwrap();
            }
            _ => {}
        }
    }
    (names, pkginfo, buildinfo, mtree)
}

fn read_arch_text_entry(path: &Path, wanted: &str) -> String {
    let data = std::fs::read(path).unwrap();
    let tar_bytes = zstd::stream::decode_all(data.as_slice()).unwrap();
    let mut archive = tar::Archive::new(tar_bytes.as_slice());
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        if name == wanted {
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            return text;
        }
    }
    panic!("{wanted} entry not found in {}", path.display());
}

/// Return the entry names inside a `.deb`'s `control.tar.gz`.
fn read_control_tar_names(path: &Path) -> Vec<String> {
    let tar_gz = read_ar_member(path, "control.tar.gz");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz.as_slice()));
    archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// Extract and return the `control` file text from a `.deb`.
fn read_deb_control(path: &Path) -> String {
    read_deb_control_entry(path, "control")
}

/// Extract a named text file from a `.deb`'s `control.tar.gz`.
fn read_deb_control_entry(path: &Path, wanted: &str) -> String {
    let tar_gz = read_ar_member(path, "control.tar.gz");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz.as_slice()));
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        if name.trim_start_matches("./") == wanted {
            let mut s = String::new();
            entry.read_to_string(&mut s).unwrap();
            return s;
        }
    }
    panic!("{wanted} file not found in control.tar.gz");
}

/// Return the entry names inside a `.deb`'s `data.tar.gz`.
fn read_deb_data_names(path: &Path) -> Vec<String> {
    let tar_gz = read_ar_member(path, "data.tar.gz");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz.as_slice()));
    archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// Read a single `ar` member's bytes from a `.deb`, tolerating identifier padding.
fn read_ar_member(path: &Path, member: &str) -> Vec<u8> {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = ar::Archive::new(file);
    while let Some(entry) = archive.next_entry() {
        let mut entry = entry.unwrap();
        let name = String::from_utf8_lossy(entry.header().identifier()).into_owned();
        if name.trim_end_matches('/') == member {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            return buf;
        }
    }
    panic!("ar member {member} not found in {}", path.display());
}

#[test]
fn native_arx_files_resolve_through_cargo_options() {
    // #132: native [package.metadata.arx].files with source = "target/release/foo"
    // must resolve through --target-dir / --target like compat assets, not CWD.
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("custom-target");
    let cargo = r#"
        [package]
        name = "hello"
        version = "1.0.0"
        edition = "2021"
        description = "test"
        license = "MIT"

        [package.metadata.arx]
        maintainer = "x <x@x.com>"

        [[package.metadata.arx.files]]
        source = "target/release/hello"
        dest = "/usr/bin/hello"
        mode = "0755"
    "#;
    let options = CargoManifestOptions {
        target_dir: Some(target_dir.clone()),
        target: Some("aarch64-unknown-linux-musl".to_string()),
        profile: "release".to_string(),
    };
    let crate_root = dir.path();
    let m = Manifest::from_cargo_toml_at_with_options(cargo, crate_root, &options).unwrap();
    assert_eq!(m.files.len(), 1);
    // Must resolve to target-dir/target-triple/profile/hello, not CWD/target/release/hello.
    assert_eq!(
        m.files[0].source,
        target_dir
            .join("aarch64-unknown-linux-musl")
            .join("release")
            .join("hello")
            .to_string_lossy()
            .as_ref()
    );
}

#[test]
fn native_arx_files_relative_source_anchors_to_crate_root() {
    // #132: a relative source that is NOT target/release/... must anchor to
    // crate_root (where Cargo.toml lives), not CWD.
    let dir = tempfile::tempdir().unwrap();
    let cargo = r#"
        [package]
        name = "hello"
        version = "1.0.0"
        edition = "2021"
        description = "test"
        license = "MIT"

        [package.metadata.arx]
        maintainer = "x <x@x.com>"

        [[package.metadata.arx.files]]
        source = "extra/config.conf"
        dest = "/etc/hello/config.conf"
        mode = "0644"
    "#;
    let options = CargoManifestOptions::default();
    let crate_root = dir.path();
    let m = Manifest::from_cargo_toml_at_with_options(cargo, crate_root, &options).unwrap();
    assert_eq!(m.files.len(), 1);
    assert_eq!(
        m.files[0].source,
        crate_root
            .join("extra/config.conf")
            .to_string_lossy()
            .as_ref()
    );
}

// ---------------------------------------------------------------------------
// Nix and Guix definitions (ADR-0030)
// ---------------------------------------------------------------------------

fn decode_base64(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            other => panic!("unexpected base64 byte {other}"),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}

/// Payload heredocs in a Nix expression (real newlines, column 0).
fn nix_payloads(text: &str) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if !line.ends_with("<<'ARX_PAYLOAD_EOF'") {
            continue;
        }
        let mut body = String::new();
        for line in lines.by_ref() {
            if line.trim_end() == "ARX_PAYLOAD_EOF" {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        payloads.push(decode_base64(&body));
    }
    payloads
}

/// Payload heredocs inside the Guix definition's escaped shell string.
fn guix_payloads(text: &str) -> Vec<Vec<u8>> {
    const OPEN: &str = "<<'ARX_PAYLOAD_EOF'\\n";
    const CLOSE: &str = "\\nARX_PAYLOAD_EOF";
    let mut payloads = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find(OPEN) {
        let after_open = &rest[open + OPEN.len()..];
        let close = after_open
            .find(CLOSE)
            .unwrap_or_else(|| panic!("unterminated payload in:\n{text}"));
        payloads.push(decode_base64(&after_open[..close].replace("\\n", "\n")));
        rest = &after_open[close + CLOSE.len()..];
    }
    payloads
}

#[test]
fn nix_definition_renders_manifest_and_payload() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let path = arx_pack::build_nix(&manifest, dir.path()).unwrap();
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("hello-1.2.3-x86_64-linux.nix")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    for expected in [
        "{ lib, stdenv }:\n",
        "stdenv.mkDerivation {",
        "pname = \"hello\";",
        "version = \"1.2.3\";",
        "dontUnpack = true;",
        "dontFixup = true;",
        "installPhase = ''",
        "mkdir -p \"$out/bin\"",
        "chmod 0755 \"$out/bin\"",
        "chmod 0755 \"$out/bin/hello\"",
        "description = \"A friendly greeter\";",
        "license = lib.licenses.mit;",
        "platforms = [ \"x86_64-linux\" ];",
        "#   maintainer: Jane Dev <jane@example.com>",
        "#   depends: libc6",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    assert_eq!(
        nix_payloads(&text),
        vec![b"#!/bin/sh\necho hello\n".to_vec()]
    );
}

#[test]
fn guix_definition_renders_manifest_and_payload() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let path = arx_pack::build_guix(&manifest, dir.path()).unwrap();
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("hello-1.2.3-x86_64-linux.scm")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    for expected in [
        "(use-modules (gnu packages base)",
        "(guix build-system trivial)",
        "(guix licenses)",
        "(plain-file \"arx-install.sh\"",
        "(name \"hello\")",
        "(version \"1.2.3\")",
        "(source #f)",
        "(build-system trivial-build-system)",
        "(setenv \"PATH\"",
        "(synopsis \"A friendly greeter\")",
        "(description \"A friendly greeter\")",
        "(home-page #f)",
        "(license expat)",
        "(supported-systems '(\"x86_64-linux\"))",
        ";;;   depends: libc6",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    assert_eq!(
        guix_payloads(&text),
        vec![b"#!/bin/sh\necho hello\n".to_vec()]
    );
}

#[test]
fn definitions_are_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    for build in [arx_pack::build_nix, arx_pack::build_guix] {
        let a = build(&manifest, &first).unwrap();
        let b = build(&manifest, &second).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    }
}

#[test]
fn definitions_map_licenses_and_any_arch() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("hello");
    std::fs::write(&payload, b"#!/bin/sh\n").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = 'hello'\nversion = '1.0'\narch = 'all'\n\
         maintainer = 'T <t@localhost>'\ndescription = 'd'\n\
         license = 'MIT OR Apache-2.0'\n\
         [[files]]\nsource = '{}'\ndest = '/usr/bin/hello'\nmode = '0755'\n",
        payload.display()
    ))
    .unwrap();

    let nix = arx_pack::build_nix(&manifest, dir.path()).unwrap();
    assert!(nix.to_string_lossy().ends_with("-any.nix"));
    let text = std::fs::read_to_string(&nix).unwrap();
    assert!(
        text.contains("license = [ lib.licenses.mit lib.licenses.asl20 ];"),
        "{text}"
    );
    assert!(text.contains("platforms = lib.platforms.all;"), "{text}");

    let guix = arx_pack::build_guix(&manifest, dir.path()).unwrap();
    assert!(guix.to_string_lossy().ends_with("-any.scm"));
    let text = std::fs::read_to_string(&guix).unwrap();
    assert!(text.contains("(license (list expat asl2.0))"), "{text}");
    assert!(!text.contains("supported-systems"), "{text}");
}

#[test]
fn definitions_keep_unmapped_licenses_visible() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("hello");
    std::fs::write(&payload, b"#!/bin/sh\n").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = 'hello'\nversion = '1.0'\narch = 'amd64'\n\
         maintainer = 'T <t@localhost>'\ndescription = 'd'\n\
         license = 'MIT OR LicenseRef-Custom'\n\
         [[files]]\nsource = '{}'\ndest = '/usr/bin/hello'\nmode = '0755'\n",
        payload.display()
    ))
    .unwrap();

    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(!text.contains("license = lib.licenses"), "{text}");
    assert!(
        text.contains("# license \"MIT OR LicenseRef-Custom\" has no lib.licenses mapping"),
        "{text}"
    );

    let text =
        std::fs::read_to_string(arx_pack::build_guix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains("(license #f)"), "{text}");
    assert!(
        text.contains(
            ";; license \"MIT OR LicenseRef-Custom\" has no Guix license variable mapping"
        ),
        "{text}"
    );
}

#[test]
fn nix_definition_escapes_indented_string_metacharacters() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("quoted");
    std::fs::write(&payload, b"quoted\n").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"quoted\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/share/it''s/${{x}}\"\nmode = \"0644\"\n",
        payload.display()
    ))
    .unwrap();

    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains("share/it'''s/"), "{text}");
    assert!(text.contains("\\''${x}"), "{text}");
}

#[test]
fn comments_keep_manifest_values_on_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("hello");
    std::fs::write(&payload, b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"hello\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"A <a@b>\\nB <b@b>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/bin/hello\"\nmode = \"0755\"\n",
        payload.display()
    ))
    .unwrap();

    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains("#   maintainer: A <a@b> B <b@b>"), "{text}");
    let text =
        std::fs::read_to_string(arx_pack::build_guix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains(";;;   maintainer: A <a@b> B <b@b>"), "{text}");
}

#[test]
fn definitions_reject_destinations_that_collide_after_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"collide\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/bin/tool\"\nmode = \"0755\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/bin/tool\"\nmode = \"0755\"\n",
        payload.display(),
        payload.display()
    ))
    .unwrap();
    let err = arx_pack::build_nix(&manifest, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("collapse onto the same path"),
        "{err}"
    );

    let assets = dir.path().join("assets");
    std::fs::create_dir_all(assets.join("app")).unwrap();
    std::fs::write(assets.join("app/data"), b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"collide\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/share/app\"\nmode = \"0644\"\n\
         [[dirs]]\nsource = \"{}\"\ndest = \"/usr/share\"\n",
        payload.display(),
        assets.display()
    ))
    .unwrap();
    let err = arx_pack::build_nix(&manifest, dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("also a directory under $out"),
        "{err}"
    );
}

#[test]
fn definitions_reject_conflicting_directory_modes() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"modes\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[dirs]]\nsource = \"{}\"\ndest = \"/usr/bin\"\ndir_mode = \"0700\"\n\
         [[dirs]]\nsource = \"{}\"\ndest = \"/bin\"\ndir_mode = \"0777\"\n",
        first.display(),
        second.display()
    ))
    .unwrap();
    let err = arx_pack::build_nix(&manifest, dir.path()).unwrap_err();
    assert!(err.to_string().contains("different modes"), "{err}");
}

#[test]
fn definitions_reject_a_file_at_the_usr_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"prefix\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr\"\nmode = \"0644\"\n",
        payload.display()
    ))
    .unwrap();
    let err = arx_pack::build_nix(&manifest, dir.path()).unwrap_err();
    assert!(
        err.to_string()
            .contains("resolves to the output prefix itself"),
        "{err}"
    );
}

#[test]
fn definitions_handle_empty_and_zero_byte_payloads() {
    let dir = tempfile::tempdir().unwrap();

    let empty = Manifest::from_toml_str(
        "name = \"empty\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n",
    )
    .unwrap();
    let text = std::fs::read_to_string(arx_pack::build_nix(&empty, dir.path()).unwrap()).unwrap();
    assert!(text.contains("mkdir -p \"$out\""), "{text}");
    assert!(!text.contains("ARX_PAYLOAD_EOF"), "{text}");

    let zero = dir.path().join("zero");
    std::fs::write(&zero, b"").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"zero\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/share/empty\"\nmode = \"0644\"\n",
        zero.display()
    ))
    .unwrap();
    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    assert_eq!(nix_payloads(&text), vec![Vec::<u8>::new()]);
}

#[test]
fn guix_definition_escapes_control_characters() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"control\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"bell \\u001B char\"\n\
         license = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/bin/control\"\nmode = \"0755\"\n",
        payload.display()
    ))
    .unwrap();
    let text =
        std::fs::read_to_string(arx_pack::build_guix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains("bell \\x1b; char"), "{text}");
}

#[test]
fn guix_definition_uses_guix_system_names() {
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("payload");
    std::fs::write(&payload, b"x").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"arms\"\nversion = \"1\"\narch = \"armhf\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/bin/arms\"\nmode = \"0755\"\n",
        payload.display()
    ))
    .unwrap();
    let path = arx_pack::build_guix(&manifest, dir.path()).unwrap();
    assert!(
        path.to_string_lossy().ends_with("-armhf-linux.scm"),
        "{path:?}"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("(supported-systems '(\"armhf-linux\"))"),
        "{text}"
    );
    // Nix keeps its own spelling for the same manifest.
    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    assert!(text.contains("platforms = [ \"armv7l-linux\" ];"), "{text}");

    let s390x = Manifest::from_toml_str(&format!(
        "name = \"big\"\nversion = \"1\"\narch = \"s390x\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[files]]\nsource = \"{}\"\ndest = \"/usr/bin/big\"\nmode = \"0755\"\n",
        payload.display()
    ))
    .unwrap();
    let err = arx_pack::build_guix(&s390x, dir.path()).unwrap_err();
    assert!(err.to_string().contains("no s390x"), "{err}");
    assert!(arx_pack::build_nix(&s390x, dir.path()).is_ok());
}

#[test]
fn readonly_directory_modes_are_applied_after_the_payload() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("tool"), b"#!/bin/sh\n").unwrap();
    let manifest = Manifest::from_toml_str(&format!(
        "name = \"ro\"\nversion = \"1\"\narch = \"amd64\"\n\
         maintainer = \"T <t@localhost>\"\ndescription = \"d\"\nlicense = \"MIT\"\n\
         [[dirs]]\nsource = \"{}\"\ndest = \"/usr/libexec\"\n\
         file_mode = \"0755\"\ndir_mode = \"0555\"\n",
        assets.display()
    ))
    .unwrap();

    let text =
        std::fs::read_to_string(arx_pack::build_nix(&manifest, dir.path()).unwrap()).unwrap();
    let mkdir_at = text.find("mkdir -p \"$out/libexec\"").expect("mkdir line");
    let file_at = text
        .find("base64 --decode > \"$out/libexec/tool\"")
        .expect("payload line");
    let chmod_at = text
        .find("chmod 0555 \"$out/libexec\"")
        .expect("directory chmod");
    assert!(mkdir_at < file_at, "{text}");
    assert!(
        file_at < chmod_at,
        "a read-only directory mode must be applied after the payload is written:\n{text}"
    );
}

/// A `[[dirs]]` tree with a private mode, an empty directory and version conditions.
fn tree_manifest(dir: &Path) -> Manifest {
    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::create_dir_all(tree.join("empty")).unwrap();
    std::fs::write(tree.join("sub/file"), "x").unwrap();
    Manifest::from_toml_str(&format!(
        r#"
        name = "tree"
        version = "1.0.0"
        arch = "x86_64"
        maintainer = "Dev <dev@example.com>"
        description = "tree"
        license = "MIT"
        depends = ["a>=1", "b = 2", "c <= 3", "perl(Foo) > 4", "libc6 (>= 2.3)", "/opt/a=b"]
        provides = ["v = 5"]
        conflicts = ["w < 6"]
        replaces = ["x < 7"]

        [[dirs]]
        source = "{}"
        dest = "/opt/tree"
        dir_mode = "0700"
        "#,
        tree.display(),
    ))
    .unwrap()
}

#[test]
fn rpm_encodes_every_version_operator() {
    use rpm::DependencyFlags as F;

    let dir = tempfile::tempdir().unwrap();
    let path = arx_pack::build_rpm(&tree_manifest(dir.path()), dir.path()).unwrap();
    let meta = rpm::Package::open(&path).unwrap().metadata;
    let check = |deps: Vec<rpm::Dependency>, name: &str, flags: F, version: &str| {
        assert!(
            deps.iter()
                .any(|d| d.name == name && d.flags == flags && d.version == version),
            "{name} {flags:?} {version} not in {deps:?}"
        );
    };
    let requires = || meta.get_requires().unwrap();
    check(requires(), "a", F::GREATER | F::EQUAL, "1");
    check(requires(), "b", F::EQUAL, "2");
    check(requires(), "c", F::LESS | F::EQUAL, "3");
    check(requires(), "perl(Foo)", F::GREATER, "4");
    check(requires(), "libc6 (>= 2.3)", F::ANY, "");
    check(requires(), "/opt/a=b", F::ANY, "");
    check(meta.get_provides().unwrap(), "v", F::EQUAL, "5");
    check(meta.get_conflicts().unwrap(), "w", F::LESS, "6");
    check(meta.get_obsoletes().unwrap(), "x", F::LESS, "7");
}

#[test]
fn rpm_lists_only_directories_that_rpm_would_not_recreate() {
    let dir = tempfile::tempdir().unwrap();
    let mut manifest = tree_manifest(dir.path());
    let listed_dirs = |manifest: &Manifest| -> Vec<(String, u16)> {
        let path = arx_pack::build_rpm(manifest, dir.path()).unwrap();
        let entries = rpm::Package::open(&path).unwrap().metadata;
        let entries = entries.get_file_entries().unwrap();
        entries
            .iter()
            .filter(|e| e.mode().file_type() == rpm::FileType::Dir)
            .map(|e| (e.path().display().to_string(), e.mode().permissions()))
            .collect()
    };
    let private = |path: &str| (path.to_string(), 0o700);
    assert_eq!(
        listed_dirs(&manifest),
        [
            private("/opt/tree"),
            private("/opt/tree/empty"),
            private("/opt/tree/sub")
        ]
    );

    // Owning a shared directory such as /usr/bin can clash with other packages.
    manifest.dirs[0].dir_mode = "0755".to_string();
    assert_eq!(
        listed_dirs(&manifest),
        [("/opt/tree/empty".to_string(), 0o755)]
    );
}

/// Directory and file names with their modes, from a gzip-compressed tarball.
fn tar_entries(gz: &[u8]) -> Vec<(String, u32)> {
    let mut archive = tar::Archive::new(flate2::read::MultiGzDecoder::new(gz));
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            (name, entry.header().mode().unwrap())
        })
        .collect()
}

#[test]
fn directory_mode_does_not_reach_the_parents_and_apk_paths_are_plain() {
    let dir = tempfile::tempdir().unwrap();
    let mut manifest = tree_manifest(dir.path());
    manifest.depends.clear();
    let expected = [
        ("opt/", 0o755),
        ("opt/tree/", 0o700),
        ("opt/tree/empty/", 0o700),
        ("opt/tree/sub/", 0o700),
        ("opt/tree/sub/file", 0o644),
    ];

    let apk = arx_pack::build_apk(&manifest, dir.path()).unwrap();
    let entries = tar_entries(&std::fs::read(apk).unwrap());
    let entries: Vec<_> = entries.iter().map(|(n, m)| (n.as_str(), *m)).collect();
    assert_eq!(entries[0].0, ".PKGINFO");
    // apk treats names that start with a dot as metadata and does not install them.
    assert_eq!(entries[1..], expected);

    let deb = arx_pack::build_deb(&manifest, dir.path()).unwrap();
    let mut archive = ar::Archive::new(std::fs::File::open(deb).unwrap());
    let mut data = Vec::new();
    while let Some(member) = archive.next_entry() {
        let mut member = member.unwrap();
        if member.header().identifier() == b"data.tar.gz" {
            member.read_to_end(&mut data).unwrap();
        }
    }
    let entries = tar_entries(&data);
    let entries: Vec<_> = entries
        .iter()
        .map(|(n, m)| (n.trim_start_matches("./"), *m))
        .collect();
    assert_eq!(entries, expected);
}

#[test]
fn finished_builds_leave_only_the_package() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = sample_manifest(dir.path());
    let out = dir.path().join("out");
    arx_pack::build_deb(&manifest, &out).unwrap();
    arx_pack::build_rpm(&manifest, &out).unwrap();
    arx_pack::build_apk(&manifest, &out).unwrap();
    arx_pack::build_arch_pkg(&manifest, &out).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "hello-1.2.3-1-x86_64.pkg.tar.zst",
            "hello-1.2.3-1.x86_64.rpm",
            "hello-1.2.3-r0.x86_64.apk",
            "hello_1.2.3_amd64.deb"
        ]
    );
}

/// The unpacked text of an apk's `.PKGINFO`.
fn read_pkginfo(apk: &Path) -> String {
    let data = std::fs::read(apk).unwrap();
    let mut archive = tar::Archive::new(flate2::read::MultiGzDecoder::new(data.as_slice()));
    let mut text = String::new();
    let mut first = archive.entries().unwrap().next().unwrap().unwrap();
    first.read_to_string(&mut text).unwrap();
    text
}

#[test]
fn apk_writes_relations_scripts_and_long_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut manifest = sample_manifest(dir.path());
    let script = dir.path().join("script");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    let script = Some(script.display().to_string());
    manifest.scripts.prerm = script.clone();
    manifest.scripts.postrm = script;
    let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    manifest.depends = words(&[
        "a",
        "b >= 1",
        "c (<< 2)",
        "so:libd.so.1",
        "h = 1.2_rc1-r3",
        "i = 1.2a",
    ]);
    manifest.conflicts = words(&["e < 3"]);
    manifest.provides = words(&["f = 4"]);
    manifest.replaces = words(&["g"]);
    let long = format!("usr/share/{}/file", "d".repeat(120));
    manifest.files[0].dest = format!("/{long}");

    let apk = arx_pack::build_apk(&manifest, dir.path()).unwrap();
    let info = read_pkginfo(&apk);
    for line in [
        "depend = a",
        "depend = b>=1",
        "depend = c<2",
        "depend = so:libd.so.1",
        "depend = h=1.2_rc1-r3",
        "depend = i=1.2a",
        "depend = !e<3",
        "provides = f=4",
        "replaces = g",
    ] {
        assert!(info.lines().any(|l| l == line), "{line} not in {info}");
    }
    let names: Vec<_> = tar_entries(&std::fs::read(&apk).unwrap())
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for name in [".pre-deinstall", ".post-deinstall", &long] {
        assert!(names.iter().any(|n| n == name), "{name} not in {names:?}");
    }

    for bad in [
        "a | b",
        "(a or b)",
        "a b",
        "a >=",
        "a (>= 1",
        "a = 1.0-1",
        "a = 1:2",
        "a!=1",
        "a = 1.2rc1",
        "a = 1.2_foo",
        "a = 1.",
    ] {
        manifest.depends = words(&[bad]);
        assert!(arx_pack::build_apk(&manifest, dir.path()).is_err(), "{bad}");
    }
    manifest.depends.clear();
    manifest.files[0].dest = "/.hidden".to_string();
    assert!(arx_pack::build_apk(&manifest, dir.path()).is_err());
    let mut manifest = tree_manifest(dir.path());
    manifest.depends.clear();
    manifest.dirs[0].dest = "/.cache".to_string();
    std::fs::remove_file(dir.path().join("tree/sub/file")).unwrap();
    assert!(arx_pack::build_apk(&manifest, dir.path()).is_err());
}

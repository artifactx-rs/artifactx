//! Full CLI regression smoke tests for functionality not covered by narrower
//! unit tests. These tests intentionally drive the built `arx` binary so the
//! user-facing command wiring stays covered.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

mod common;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct StaticServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

static SERVE_TEST_LOCK: Mutex<()> = Mutex::new(());

impl Drop for StaticServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = flate2::write::GzEncoder::new(&mut out, flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap();
    out
}

fn xz(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = xz2::write::XzEncoder::new(&mut out, 6);
    e.write_all(data).unwrap();
    e.finish().unwrap();
    out
}

fn write_deb(path: &Path, name: &str, version: &str, arch: &str) {
    let control = format!(
        "Package: {name}\nVersion: {version}\nArchitecture: {arch}\nMaintainer: T <t@localhost>\nDescription: test\n"
    );
    let mut control_tar = Vec::new();
    {
        let mut tb = tar::Builder::new(&mut control_tar);
        let bytes = control.as_bytes();
        let mut h = tar::Header::new_gnu();
        h.set_path("./control").unwrap();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tb.append(&h, bytes).unwrap();
        tb.finish().unwrap();
    }
    let control_gz = gzip(&control_tar);
    let mut data_tar = Vec::new();
    tar::Builder::new(&mut data_tar).finish().unwrap();
    let data_gz = gzip(&data_tar);

    let file = std::fs::File::create(path).unwrap();
    let mut b = ar::Builder::new(file);
    b.append(
        &ar::Header::new(b"debian-binary".to_vec(), 4),
        &b"2.0\n"[..],
    )
    .unwrap();
    b.append(
        &ar::Header::new(b"control.tar.gz".to_vec(), control_gz.len() as u64),
        &control_gz[..],
    )
    .unwrap();
    b.append(
        &ar::Header::new(b"data.tar.gz".to_vec(), data_gz.len() as u64),
        &data_gz[..],
    )
    .unwrap();
}

fn write_pack_manifest(path: &Path, payload: &Path, name: &str, version: &str) {
    write_pack_manifest_for_arch(path, payload, name, version, "x86_64");
}

fn write_pack_manifest_for_arch(
    path: &Path,
    payload: &Path,
    name: &str,
    version: &str,
    arch: &str,
) {
    std::fs::write(
        path,
        format!(
            "name = \"{name}\"\n\
             version = \"{version}\"\n\
             arch = \"{arch}\"\n\
             maintainer = \"T <t@localhost>\"\n\
             description = \"test package\"\n\
             license = \"MIT\"\n\
             [[files]]\n\
             source = \"{}\"\n\
             dest = \"/usr/bin/{name}\"\n\
             mode = \"0755\"\n",
            payload.display()
        ),
    )
    .unwrap();
}

fn arx_output(args: &[&str]) -> std::process::Output {
    common::arx_command().args(args).output().unwrap()
}

fn arx_ok(args: &[&str]) {
    let output = arx_output(args);
    assert!(
        output.status.success(),
        "arx {args:?} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn append_config(root: &Path, text: &str) {
    use std::io::Write as _;

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(root.join("arx.toml"))
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    hex::encode(Sha256::digest(&bytes))
}

fn start_static_server(root: PathBuf) -> StaticServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // macOS hands the listener's non-blocking mode on to the stream.
                    stream.set_nonblocking(false).unwrap();
                    serve_one(&root, &mut stream)
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    StaticServer {
        base_url: format!("http://{addr}"),
        stop,
        handle: Some(handle),
    }
}

fn serve_one(root: &Path, stream: &mut TcpStream) {
    let mut buf = [0_u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return,
    };
    let request = String::from_utf8_lossy(&buf[..n]);
    let Some(path) = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
    else {
        return;
    };
    let rel = path.trim_start_matches('/');
    if rel.contains("..") {
        write_response(stream, 400, b"bad request");
        return;
    }
    let file = root.join(rel);
    match std::fs::read(&file) {
        Ok(body) => write_response(stream, 200, &body),
        Err(_) => write_response(stream, 404, b"not found"),
    }
}

fn write_response(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let reason = if status == 200 { "OK" } else { "ERR" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn wait_for<F: Fn() -> bool>(label: &str, timeout: Duration, f: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {label}");
}

fn wait_for_static_path(server: &StaticServer, path: &str) {
    let url = format!("{}/{}", server.base_url, path.trim_start_matches('/'));
    wait_for(
        &format!("static fixture {path}"),
        Duration::from_secs(10),
        || {
            reqwest::blocking::get(url.as_str())
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        },
    );
}

#[test]
fn every_cli_subcommand_is_wired_into_help() {
    let output = arx_output(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for cmd in [
        "init",
        "key",
        "add",
        "publish",
        "rollback",
        "history",
        "pack",
        "push",
        "rm",
        "import",
        "search",
        "gc",
        "promote",
        "serve",
        "daemonize",
        "mirror",
        "watch",
        "compose",
        "export",
        "cutover",
    ] {
        assert!(
            help.contains(cmd),
            "help output missing command {cmd}:\n{help}"
        );
    }
}

#[test]
fn nested_base_dirs_publish_into_a_web_root_subdirectory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&[
        "init",
        root.to_str().unwrap(),
        "--no-key",
        "--apt-base-dir",
        "public/apt",
        "--yum-base-dir",
        "public/yum",
    ]);

    let deb = tmp.path().join("hello_1.0_amd64.deb");
    write_deb(&deb, "hello", "1.0", "amd64");
    let payload = tmp.path().join("payload");
    std::fs::write(&payload, b"#!/bin/sh\necho hi\n").unwrap();
    let manifest = tmp.path().join("m.toml");
    write_pack_manifest(&manifest, &payload, "greeter", "1.2.3");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--rpm",
        "--out",
        tmp.path().join("dist").to_str().unwrap(),
    ]);
    let rpm = std::fs::read_dir(tmp.path().join("dist"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("rpm"))
        .expect("pack should emit an .rpm");

    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        rpm.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    arx_ok(&["publish", "--root", root.to_str().unwrap()]);

    assert!(
        root.join("public/apt/pool/main/hello_1.0_amd64.deb")
            .exists(),
        "add must place .deb files under the configured apt base dir"
    );
    assert!(
        root.join("public/apt/dists/stable/Release").is_file(),
        "publish must write apt metadata under the configured apt base dir"
    );
    assert!(
        root.join("public/yum/myrepo/x86_64/repodata/repomd.xml")
            .is_file(),
        "publish must write yum metadata under the configured yum base dir"
    );
    assert!(
        !root.join("apt").exists() && !root.join("yum").exists(),
        "the default apt/yum directories must not be created when base_dir is set"
    );

    // Rollback state discovery has to follow the configured base dirs too.
    let history = arx_output(&["history", "--root", root.to_str().unwrap()]);
    assert!(history.status.success(), "arx history failed: {history:?}");
    let listed = String::from_utf8_lossy(&history.stdout);
    assert!(
        listed.contains("stable") && listed.contains("myrepo/x86_64"),
        "history must find targets under nested base dirs:\n{listed}"
    );
}

#[test]
fn version_output_includes_build_metadata() {
    let output = arx_output(&["--version"]);
    assert!(output.status.success());
    let version = String::from_utf8_lossy(&output.stdout);
    let expected_prefix = format!("arx {} (", env!("CARGO_PKG_VERSION"));
    assert!(version.starts_with(&expected_prefix), "{version}");
    assert!(version.contains(", built "), "{version}");
    assert!(version.contains(", rustc "), "{version}");
    assert!(version.trim_end().ends_with(')'), "{version}");
}

#[test]
fn daemonize_dry_run_generates_unit_and_token_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo root");
    let env_file = tmp.path().join("arx.env");
    let apt_live = tmp.path().join("public deb");
    let yum_live = tmp.path().join("public-repo");
    let output = arx_output(&[
        "daemonize",
        "--dry-run",
        "--root",
        root.to_str().unwrap(),
        "--apt-live",
        apt_live.to_str().unwrap(),
        "--yum-flat-live",
        yum_live.to_str().unwrap(),
        "--env-file",
        env_file.to_str().unwrap(),
        "--unit",
        "arx-test",
    ]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ARX_SERVE_TOKEN="), "{stdout}");
    assert!(
        stdout.contains("ExecStart=/usr/bin/arx serve \\"),
        "{stdout}"
    );
    assert!(stdout.contains("--root "), "{stdout}");
    assert!(stdout.contains("--apt-live "), "{stdout}");
    assert!(stdout.contains("--yum-flat-live "), "{stdout}");
    assert!(stdout.contains("ReadOnlyPaths="), "{stdout}");
    assert!(stdout.contains("arx-test.service"), "{stdout}");
    assert!(!env_file.exists(), "dry-run must not write env file");
}

#[test]
fn cutover_exports_validates_and_switches_live_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let public = tmp.path().join("public");
    let live = public.join("deb");
    let staging = tmp.path().join("cutovers");
    let first = tmp.path().join("cutover_1.0-1_amd64.deb");
    let second = tmp.path().join("cutover_2.0-1_amd64.deb");
    write_deb(&first, "cutover", "1.0-1", "amd64");
    write_deb(&second, "cutover", "2.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        first.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);

    arx_ok(&[
        "cutover",
        "--root",
        repo.to_str().unwrap(),
        "--apt-live",
        live.to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
    ]);

    assert!(
        std::fs::symlink_metadata(&live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "live path should be an atomically switched symlink"
    );
    assert!(live.join("dists/stable/Release").exists());
    assert!(!public.join("deb.previous").exists());

    arx_ok(&[
        "add",
        second.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    arx_ok(&[
        "cutover",
        "--root",
        repo.to_str().unwrap(),
        "--apt-live",
        live.to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
    ]);

    assert!(live.join("dists/stable/Release").exists());
    assert!(
        std::fs::symlink_metadata(public.join("deb.previous"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "second cutover should leave a rollback pointer"
    );
}

#[cfg(unix)]
#[test]
fn cutover_links_packages_and_replacing_one_keeps_the_live_export() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let live = tmp.path().join("public/deb");
    let deb = tmp.path().join("linked_1.0-1_amd64.deb");
    let repo_arg = repo.to_str().unwrap();
    arx_ok(&["init", repo_arg, "--no-key"]);
    let add = || arx_ok(&["add", deb.to_str().unwrap(), "--root", repo_arg]);
    let cutover = || {
        arx_ok(&[
            "cutover",
            "--root",
            repo_arg,
            "--apt-live",
            live.to_str().unwrap(),
        ])
    };

    write_deb(&deb, "linked", "1.0-1", "amd64");
    add();
    cutover();
    let exported = live.join("pool/main/linked_1.0-1_amd64.deb");
    let pooled = repo.join("apt/pool/main/linked_1.0-1_amd64.deb");
    let old_bytes = std::fs::read(&exported).unwrap();
    assert_eq!(
        std::fs::metadata(&exported).unwrap().ino(),
        std::fs::metadata(&pooled).unwrap().ino(),
        "the export should be a hard link to the pool, not a copy"
    );

    // Same file name, other content.
    write_deb(&deb, "linked", "2.0-1", "amd64");
    add();
    assert_ne!(std::fs::read(&pooled).unwrap(), old_bytes);
    assert_eq!(
        std::fs::read(&exported).unwrap(),
        old_bytes,
        "adding a package must not change what is live before the next cutover"
    );
    cutover();
    assert_ne!(std::fs::read(&exported).unwrap(), old_bytes);
}

#[cfg(unix)]
#[test]
fn cutover_with_new_dates_keeps_the_displaced_export_for_one_run() {
    let tmp = tempfile::tempdir().unwrap();
    let deb = tmp.path().join("dates_1.0-1_amd64.deb");
    write_deb(&deb, "dates", "1.0-1", "amd64");
    arx_ok(&[
        "init",
        tmp.path().join("repo").to_str().unwrap(),
        "--no-key",
    ]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        tmp.path().join("repo").to_str().unwrap(),
    ]);
    // A live path without a directory is relative to the working directory.
    let cutover = |live: &str| {
        std::thread::sleep(Duration::from_secs(1));
        let status = common::arx_command()
            .current_dir(tmp.path())
            .args(["cutover", "--root", "repo", "--apt-live", live])
            .args(["--staging-dir", "./cutovers", "--keep-cutovers", "0"])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::canonicalize(tmp.path().join(live)).unwrap()
    };
    let first = cutover("deb");
    let second = cutover("deb");
    assert_ne!(first, second, "apt must serve the new dates");
    assert!(first.exists(), "mirrors may still be reading it");
    let third = cutover("deb");
    assert!(!first.exists());
    assert!(second.exists() && third.exists());

    // With a directory, the link must still lead to the export; so must one made by hand.
    let live = tmp.path().join("public/deb");
    let current = cutover("./public/deb");
    assert!(current.join("dists").exists());
    std::fs::remove_file(&live).unwrap();
    let version = current.parent().unwrap().file_name().unwrap();
    let by_hand = Path::new("../cutovers").join(version).join("deb");
    std::os::unix::fs::symlink(by_hand, &live).unwrap();
    cutover("./public/deb");
    assert!(current.exists(), "the displaced export stays for one run");
}

#[cfg(unix)]
#[test]
fn cutover_without_changes_keeps_live_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let repo_arg = repo.to_str().unwrap();
    let apt_live = tmp.path().join("public/deb");
    let yum_live = tmp.path().join("public/repo");
    let staging = tmp.path().join("cutovers");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm.toml");
    let dist = tmp.path().join("dist");
    std::fs::write(&payload, "#!/bin/sh\n").unwrap();
    let add = |version: &str| {
        let deb = tmp.path().join(format!("same_{version}_amd64.deb"));
        write_deb(&deb, "same", version, "amd64");
        arx_ok(&["add", deb.to_str().unwrap(), "--root", repo_arg]);
        write_pack_manifest(&manifest, &payload, "same-rpm", version);
        arx_ok(&[
            "pack",
            manifest.to_str().unwrap(),
            "--rpm",
            "--add",
            "--root",
            repo_arg,
            "--out",
            dist.to_str().unwrap(),
        ]);
        arx_ok(&["publish", "--root", repo_arg]);
    };
    // Where live and rollback point, for apt and yum, and how many exports exist.
    let cutover = || {
        arx_ok(&[
            "cutover",
            "--no-publish",
            "--root",
            repo_arg,
            "--apt-live",
            apt_live.to_str().unwrap(),
            "--yum-flat-live",
            yum_live.to_str().unwrap(),
            "--staging-dir",
            staging.to_str().unwrap(),
        ]);
        let target = |link: &Path| std::fs::read_link(link).ok();
        (
            [
                target(&apt_live),
                target(&apt_live.with_extension("previous")),
            ],
            [
                target(&yum_live),
                target(&yum_live.with_extension("previous")),
            ],
            std::fs::read_dir(&staging).unwrap().count(),
        )
    };

    arx_ok(&["init", repo_arg]);
    add("1.0.0");
    let first = cutover();
    add("2.0.0");
    let second = cutover();
    assert_eq!(second.0[1], first.0[0]);
    assert_eq!(second.1[1], first.1[0]);

    assert_eq!(cutover(), second, "nothing changed, so nothing may move");

    // A damaged live signature must be replaced, although no package changed.
    std::fs::write(yum_live.join("repodata/repomd.xml.asc"), "broken").unwrap();
    let repaired = cutover();
    assert_eq!(repaired.0, second.0, "apt did not change");
    assert_ne!(repaired.1[0], second.1[0], "yum must switch");
    assert_eq!(repaired.1[1], second.1[1], "same packages, same rollback");

    // The same goes for a signature made with a key that is no longer in use.
    arx_ok(&["key", "rotate", "--root", repo_arg]);
    let rotated = cutover();
    assert_ne!(
        rotated.1[0], repaired.1[0],
        "yum must switch to the new key"
    );
    assert_eq!(rotated.1[1], second.1[1], "same packages, same rollback");

    // Publishing renews the apt dates: go live with them, but keep the rollback version.
    std::thread::sleep(Duration::from_secs(1));
    arx_ok(&["publish", "--root", repo_arg]);
    let renewed = cutover();
    assert_ne!(renewed.0[0], rotated.0[0], "apt must serve the new dates");
    assert_eq!(renewed.0[1], second.0[1], "same packages, same rollback");

    // A run for yum alone must not remove the export that apt is serving.
    for version in ["3.0.0", "4.0.0"] {
        add(version);
        arx_ok(&[
            "cutover",
            "--root",
            repo_arg,
            "--yum-flat-live",
            yum_live.to_str().unwrap(),
            "--staging-dir",
            staging.to_str().unwrap(),
            "--keep-cutovers",
            "0",
        ]);
    }
    assert!(apt_live.join("dists/stable/Release").exists());

    // Leftovers of an interrupted add stay out of the export.
    std::fs::write(repo.join("apt/pool/main/.x.deb.incoming-1"), "x").unwrap();
    add("5.0.0");
    cutover();
    assert!(apt_live.join("pool/main/same_5.0.0_amd64.deb").exists());
    assert!(!apt_live.join("pool/main/.x.deb.incoming-1").exists());
}

#[test]
fn cutover_prunes_stale_unreferenced_staging_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let public = tmp.path().join("public");
    let live = public.join("deb");
    let staging = tmp.path().join("cutovers");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    for version in ["1.0-1", "2.0-1", "3.0-1", "4.0-1"] {
        let deb = tmp.path().join(format!(
            "cutover-prune_{}_amd64.deb",
            version.replace('.', "_")
        ));
        write_deb(&deb, "cutover-prune", version, "amd64");
        arx_ok(&[
            "add",
            deb.to_str().unwrap(),
            "--root",
            repo.to_str().unwrap(),
        ]);
        arx_ok(&[
            "cutover",
            "--root",
            repo.to_str().unwrap(),
            "--apt-live",
            live.to_str().unwrap(),
            "--staging-dir",
            staging.to_str().unwrap(),
            "--keep-cutovers",
            "0",
        ]);
    }

    let retained: Vec<_> = std::fs::read_dir(&staging)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("cutover-"))
        })
        .collect();
    assert_eq!(
        retained.len(),
        2,
        "retention should keep only current live and previous rollback export roots when --keep-cutovers=0: {retained:?}"
    );

    let live_target = std::fs::read_link(&live).expect("live symlink target");
    let previous_target =
        std::fs::read_link(public.join("deb.previous")).expect("previous rollback symlink target");
    assert!(
        live_target.exists(),
        "current live target should not be pruned: {}",
        live_target.display()
    );
    assert!(
        previous_target.exists(),
        "previous rollback target should not be pruned: {}",
        previous_target.display()
    );
}

#[test]
fn publish_can_export_and_switch_live_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let public = tmp.path().join("public");
    let apt_live = public.join("deb");
    let yum_live = public.join("repo");
    let staging = tmp.path().join("publish-cutovers");
    let deb = tmp.path().join("publish_live_1.0-1_amd64.deb");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm.toml");
    write_deb(&deb, "publish-live", "1.0-1", "amd64");
    std::fs::write(&payload, "#!/bin/sh\necho publish-live\n").unwrap();
    write_pack_manifest(&manifest, &payload, "publish-live-rpm", "1.0.0");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--rpm",
        "--add",
        "--root",
        repo.to_str().unwrap(),
        "--out",
        tmp.path().join("dist").to_str().unwrap(),
    ]);

    arx_ok(&[
        "publish",
        "--root",
        repo.to_str().unwrap(),
        "--apt-live",
        apt_live.to_str().unwrap(),
        "--yum-flat-live",
        yum_live.to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
    ]);

    assert!(
        std::fs::symlink_metadata(&apt_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "publish --apt-live should atomically switch the live symlink"
    );
    assert!(
        std::fs::symlink_metadata(&yum_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "publish --yum-flat-live should atomically switch the live symlink"
    );
    assert!(apt_live.join("dists/stable/Release").exists());
    assert!(yum_live.join("repodata/repomd.xml").exists());
    assert!(yum_live
        .join("publish-live-rpm-1.0.0-1.x86_64.rpm")
        .exists());
    let packages =
        std::fs::read_to_string(apt_live.join("dists/stable/main/binary-amd64/Packages"))
            .expect("published Packages index");
    assert!(packages.contains("Package: publish-live"), "{packages}");
}

#[test]
fn publish_switches_live_symlinks_from_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let apt_live = tmp.path().join("public").join("deb");
    let staging = tmp.path().join("configured-cutovers");
    let deb = tmp.path().join("config_live_1.0-1_amd64.deb");
    write_deb(&deb, "config-live", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        &format!(
            "\n[publish]\napt_live = \"{}\"\nstaging_dir = \"{}\"\n",
            apt_live.display(),
            staging.display()
        ),
    );

    arx_ok(&["publish", "--root", repo.to_str().unwrap()]);

    assert!(
        std::fs::symlink_metadata(&apt_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "bare publish must honour [publish].apt_live"
    );
    assert!(apt_live.join("dists/stable/Release").exists());
    assert!(
        staging.is_dir(),
        "[publish].staging_dir must receive the cutover export"
    );
}

#[test]
fn publish_no_live_ignores_configured_live_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let apt_live = tmp.path().join("public").join("deb");
    let deb = tmp.path().join("no_live_1.0-1_amd64.deb");
    write_deb(&deb, "no-live", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        &format!("\n[publish]\napt_live = \"{}\"\n", apt_live.display()),
    );

    arx_ok(&["publish", "--root", repo.to_str().unwrap(), "--no-live"]);

    assert!(
        std::fs::symlink_metadata(&apt_live).is_err(),
        "--no-live must not touch the configured live path"
    );
    assert!(
        repo.join("apt/dists/stable/Release").exists(),
        "--no-live must still publish metadata under the root"
    );
}

#[test]
fn cli_live_flag_replaces_configured_live_set() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let configured_apt = tmp.path().join("public").join("deb");
    let configured_yum = tmp.path().join("public").join("repo");
    let cli_apt = tmp.path().join("public").join("deb-cli");
    let deb = tmp.path().join("takeover_1.0-1_amd64.deb");
    write_deb(&deb, "takeover", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        &format!(
            "\n[publish]\napt_live = \"{}\"\nyum_flat_live = \"{}\"\n",
            configured_apt.display(),
            configured_yum.display()
        ),
    );

    arx_ok(&[
        "publish",
        "--root",
        repo.to_str().unwrap(),
        "--apt-live",
        cli_apt.to_str().unwrap(),
    ]);

    assert!(
        std::fs::symlink_metadata(&cli_apt)
            .unwrap()
            .file_type()
            .is_symlink(),
        "--apt-live must override [publish].apt_live"
    );
    assert!(
        std::fs::symlink_metadata(&configured_apt).is_err(),
        "the overridden config path must stay untouched"
    );
    assert!(
        std::fs::symlink_metadata(&configured_yum).is_err(),
        "naming a live path on the CLI must take over the whole live set"
    );
}

/// A CLI live path must not write its export into the staging directory that
/// serves another live pointer. Otherwise the other live target is absent from
/// this run's protected set and `prune_staging_exports` can delete the
/// directory it is still serving.
#[test]
fn cli_live_flag_isolates_staging_from_configured_target() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let configured_apt = tmp.path().join("prod").join("deb");
    let configured_staging = tmp.path().join("prod").join(".arx-cutovers");
    let cli_apt = tmp.path().join("probe").join("deb");
    let deb = tmp.path().join("isolate_1.0-1_amd64.deb");
    write_deb(&deb, "isolate", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        &format!(
            "\n[publish]\napt_live = \"{}\"\nstaging_dir = \"{}\"\n",
            configured_apt.display(),
            configured_staging.display()
        ),
    );

    // Establish the configured live target and its staging history.
    arx_ok(&["publish", "--root", repo.to_str().unwrap()]);
    let baseline: Vec<_> = std::fs::read_dir(&configured_staging)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        baseline.len(),
        1,
        "configured publish should create exactly one cutover export"
    );

    // A CLI live path takes over, so it must stage beside itself.
    arx_ok(&[
        "publish",
        "--root",
        repo.to_str().unwrap(),
        "--apt-live",
        cli_apt.to_str().unwrap(),
    ]);

    let after: Vec<_> = std::fs::read_dir(&configured_staging)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        after, baseline,
        "a CLI live path must not add or prune exports in the configured staging dir"
    );
    assert!(
        tmp.path().join("probe").join(".arx-cutovers").is_dir(),
        "the CLI live path must stage beside itself"
    );
    assert!(
        std::fs::symlink_metadata(&configured_apt)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the configured live symlink must survive untouched"
    );
    assert!(
        configured_apt.join("dists/stable/Release").exists(),
        "the configured live target must still resolve to a real export"
    );
}

#[test]
fn publish_dir_switches_live_symlink_from_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let apt_live = tmp.path().join("public").join("deb");
    let deb = drop.join("pdir_cfg_1.0-1_amd64.deb");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "pdir-cfg", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    append_config(
        &repo,
        &format!("\n[publish]\napt_live = \"{}\"\n", apt_live.display()),
    );

    arx_ok(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
    ]);

    assert!(
        std::fs::symlink_metadata(&apt_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "publish-dir must honour [publish].apt_live"
    );
    let packages =
        std::fs::read_to_string(apt_live.join("dists/stable/main/binary-amd64/Packages"))
            .expect("published Packages index");
    assert!(packages.contains("Package: pdir-cfg"), "{packages}");
}

#[test]
fn publish_dir_dist_flag_scopes_suite_and_no_op_state() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let deb = drop.join("pdir_dist_1.0-1_amd64.deb");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "pdir-dist", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    let run = |dist: &str| {
        arx_output(&[
            "publish-dir",
            drop.to_str().unwrap(),
            "--root",
            repo.to_str().unwrap(),
            "--apt",
            "--dist",
            dist,
        ])
    };

    let nightly = run("nightly");
    assert!(
        nightly.status.success(),
        "publish-dir --dist nightly failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&nightly.stdout),
        String::from_utf8_lossy(&nightly.stderr)
    );
    let release =
        std::fs::read_to_string(repo.join("apt/dists/nightly/Release")).expect("nightly Release");
    assert!(release.contains("Suite: nightly"), "{release}");
    assert!(release.contains("Codename: nightly"), "{release}");
    assert!(
        !repo.join("apt/dists/stable/Release").exists(),
        "--dist must not publish the configured default dist"
    );

    // The same drop directory published to another dist must not be skipped by
    // the nightly run's no-op state.
    let stable = run("stable");
    assert!(
        stable.status.success(),
        "publish-dir --dist stable failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stable.stdout),
        String::from_utf8_lossy(&stable.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&stable.stdout).contains("no-op"),
        "switching dists must republish: {}",
        String::from_utf8_lossy(&stable.stdout)
    );
    let release =
        std::fs::read_to_string(repo.join("apt/dists/stable/Release")).expect("stable Release");
    assert!(release.contains("Suite: stable"), "{release}");

    // The stable run must leave the nightly no-op state intact.
    let nightly_again = run("nightly");
    assert!(
        nightly_again.status.success(),
        "second publish-dir --dist nightly failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&nightly_again.stdout),
        String::from_utf8_lossy(&nightly_again.stderr)
    );
    assert!(
        String::from_utf8_lossy(&nightly_again.stdout).contains("fast no-op"),
        "unchanged nightly inputs should still be a fast no-op: {}",
        String::from_utf8_lossy(&nightly_again.stdout)
    );
}

#[test]
fn publish_dir_release_identity_change_is_not_a_no_op() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let deb = drop.join("pdir_identity_1.0-1_amd64.deb");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "pdir-identity", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    // A repository that keeps its configured Suite/Codename separate from the
    // dist directory name.
    let config_path = repo.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace(
            "[apt.release]\n",
            "[apt.release]\nsuite = \"oldstable\"\ncodename = \"bullseye\"\n",
        ),
    )
    .unwrap();

    let run = |extra: &[&str]| {
        let mut args = vec![
            "publish-dir",
            drop.to_str().unwrap(),
            "--root",
            repo.to_str().unwrap(),
            "--apt",
        ];
        args.extend_from_slice(extra);
        arx_output(&args)
    };

    let configured = run(&[]);
    assert!(
        configured.status.success(),
        "publish-dir with configured identity failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&configured.stdout),
        String::from_utf8_lossy(&configured.stderr)
    );
    let release =
        std::fs::read_to_string(repo.join("apt/dists/stable/Release")).expect("stable Release");
    assert!(release.contains("Suite: oldstable"), "{release}");
    assert!(release.contains("Codename: bullseye"), "{release}");

    // Same dist name, different Release identity: it must republish, not be
    // skipped as a fast no-op.
    let overridden = run(&["--dist", "stable"]);
    assert!(
        overridden.status.success(),
        "publish-dir --dist stable failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&overridden.stdout),
        String::from_utf8_lossy(&overridden.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&overridden.stdout).contains("no-op"),
        "--dist must update Release identity even when the dist name is unchanged: {}",
        String::from_utf8_lossy(&overridden.stdout)
    );
    let release =
        std::fs::read_to_string(repo.join("apt/dists/stable/Release")).expect("stable Release");
    assert!(release.contains("Suite: stable"), "{release}");
    assert!(release.contains("Codename: stable"), "{release}");

    // Dropping --dist must restore the configured identity.
    let restored = run(&[]);
    assert!(
        restored.status.success(),
        "publish-dir without --dist failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&restored.stdout),
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&restored.stdout).contains("no-op"),
        "removing --dist must restore the configured Suite/Codename: {}",
        String::from_utf8_lossy(&restored.stdout)
    );
    let release =
        std::fs::read_to_string(repo.join("apt/dists/stable/Release")).expect("stable Release");
    assert!(release.contains("Suite: oldstable"), "{release}");
    assert!(release.contains("Codename: bullseye"), "{release}");
}

#[test]
fn publish_dir_arm64_drop_is_a_no_op_on_second_run() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let deb = drop.join("pdir_arm64_1.0-1_arm64.deb");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "pdir-arm64", "1.0-1", "arm64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    arx_ok(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
    ]);
    assert!(
        repo.join("apt/dists/stable/main/binary-arm64/Packages.gz")
            .is_file(),
        "stage_dist should publish an arm64 index"
    );

    let second = arx_output(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
    ]);
    assert!(
        second.status.success(),
        "second publish-dir failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("fast no-op"),
        "unchanged arm64 drop should be a fast no-op: {}",
        String::from_utf8_lossy(&second.stdout)
    );
}

#[test]
fn publish_dir_repairs_a_missing_arch_index() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(
        &drop.join("multi_1.0-1_amd64.deb"),
        "multi",
        "1.0-1",
        "amd64",
    );
    write_deb(
        &drop.join("multi_1.0-1_arm64.deb"),
        "multi",
        "1.0-1",
        "arm64",
    );
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    arx_ok(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
    ]);

    let amd64 = repo.join("apt/dists/stable/main/binary-amd64/Packages.gz");
    let arm64 = repo.join("apt/dists/stable/main/binary-arm64/Packages.gz");
    assert!(amd64.is_file(), "amd64 index missing after publish");
    assert!(arm64.is_file(), "arm64 index missing after publish");

    // A partially deleted multi-arch layout must not be accepted as complete.
    std::fs::remove_file(&amd64).unwrap();

    let second = arx_output(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
    ]);
    assert!(
        second.status.success(),
        "second publish-dir failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&second.stdout).contains("no-op"),
        "a missing architecture index must force a republish: {}",
        String::from_utf8_lossy(&second.stdout)
    );
    assert!(
        amd64.is_file(),
        "publish-dir must restore the missing amd64 index"
    );
}

#[test]
fn publish_dir_rejects_configured_dist_path_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let deb = drop.join("pdir_escape_1.0-1_amd64.deb");
    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "pdir-escape", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    let config_path = repo.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace("dist = \"stable\"", "dist = \"../../../../escaped\""),
    )
    .unwrap();

    // `--yum` never reaches the apt publish path, so a configured dist used to
    // flow into the state path unchecked and escape the cache directory.
    let output = arx_output(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--yum",
    ]);
    assert!(
        !output.status.success(),
        "an unsafe configured dist must be rejected\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("apt dist"), "{stderr}");
    assert!(
        !tmp.path().join("escaped").exists(),
        "state must never be read or written outside the cache directory"
    );
}

#[test]
fn cutover_uses_live_targets_from_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let apt_live = tmp.path().join("public").join("deb");
    let deb = tmp.path().join("cutover_cfg_1.0-1_amd64.deb");
    write_deb(&deb, "cutover-cfg", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    // Publish metadata first so `--no-publish` has something to cut over to.
    arx_ok(&["publish", "--root", repo.to_str().unwrap()]);
    append_config(
        &repo,
        &format!("\n[publish]\napt_live = \"{}\"\n", apt_live.display()),
    );

    let output = arx_output(&["cutover", "--root", repo.to_str().unwrap(), "--no-publish"]);
    assert!(
        output.status.success(),
        "cutover should resolve live targets from config\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("apt live target:"),
        "cutover must print the resolved live target\n{stdout}"
    );
    assert!(
        std::fs::symlink_metadata(&apt_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "cutover must honour [publish].apt_live"
    );
    assert!(apt_live.join("dists/stable/Release").exists());
}

#[test]
fn publish_dir_ingests_cutovers_and_skips_unchanged_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let public = tmp.path().join("public");
    let apt_live = public.join("deb");
    let staging = tmp.path().join("publish-dir-cutovers");
    let sync_marker = tmp.path().join("sync.log");
    let deb = drop.join("publish_dir_1.0-1_amd64.deb");

    std::fs::create_dir_all(&drop).unwrap();
    write_deb(&deb, "publish-dir", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);

    let sync_cmd = format!(
        "printf 'sync:%s:%s\\n' \"$ARX_PACKAGE_COUNT\" \"$ARX_SOURCE_DIR\" >> {}",
        sync_marker.display()
    );
    arx_ok(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
        "--apt-live",
        apt_live.to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
        "--sync-cmd",
        &sync_cmd,
    ]);

    assert!(
        std::fs::symlink_metadata(&apt_live)
            .unwrap()
            .file_type()
            .is_symlink(),
        "publish-dir should switch the live apt symlink"
    );
    let packages =
        std::fs::read_to_string(apt_live.join("dists/stable/main/binary-amd64/Packages"))
            .expect("published Packages index");
    assert!(packages.contains("Package: publish-dir"), "{packages}");
    assert_eq!(
        std::fs::read_to_string(&sync_marker).unwrap(),
        format!("sync:1:{}\n", drop.display())
    );

    let no_op = arx_output(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--apt",
        "--apt-live",
        apt_live.to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
        "--sync-cmd",
        &sync_cmd,
    ]);
    assert!(
        no_op.status.success(),
        "second publish-dir failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&no_op.stdout),
        String::from_utf8_lossy(&no_op.stderr)
    );
    assert!(
        String::from_utf8_lossy(&no_op.stdout).contains("fast no-op"),
        "unchanged publish-dir run should be a fast no-op: {}",
        String::from_utf8_lossy(&no_op.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(&sync_marker).unwrap(),
        format!("sync:1:{}\n", drop.display()),
        "sync command should not run for no-op inputs"
    );
}

#[test]
fn publish_dir_rpm_sign_cmd_runs_before_strict_payload_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let drop = tmp.path().join("drop");
    let public = tmp.path().join("public");
    let marker = tmp.path().join("rpm-sign-marker.txt");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm.toml");

    std::fs::create_dir_all(&drop).unwrap();
    std::fs::write(&payload, "#!/bin/sh\necho publish-dir-sign\n").unwrap();
    write_pack_manifest(&manifest, &payload, "publish-dir-sign", "1.0.0");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--rpm",
        "--out",
        drop.to_str().unwrap(),
    ]);

    let sign_cmd = format!(
        "printf '%s:%s\\n' \"$ARX_ROOT\" \"$ARX_RPM_PATH\" > {}",
        marker.display()
    );
    let output = arx_output(&[
        "publish-dir",
        drop.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
        "--yum",
        "--yum-flat-live",
        public.join("repo").to_str().unwrap(),
        "--staging-dir",
        tmp.path().join("cutovers").to_str().unwrap(),
        "--require-signed-rpms",
        "--rpm-sign-cmd",
        &sign_cmd,
    ]);

    assert!(
        !output.status.success(),
        "fake signer should not satisfy strict RPM payload signing"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("still unsigned"),
        "publish-dir should verify the signer actually signed the payload: {stderr}"
    );
    let marker_text = std::fs::read_to_string(&marker).expect("sign command marker");
    assert!(
        marker_text.contains(repo.to_str().unwrap()) && marker_text.contains(".rpm"),
        "sign command should receive repository and rpm path context: {marker_text}"
    );
    assert!(
        !public.join("repo").exists(),
        "failed RPM signing must leave live yum path untouched"
    );
}

#[test]
fn cutover_require_signed_rpms_blocks_unsigned_payloads() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let public = tmp.path().join("public");
    let staging = tmp.path().join("cutovers");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm.toml");
    std::fs::write(&payload, "#!/bin/sh\necho cutover\n").unwrap();
    write_pack_manifest(&manifest, &payload, "unsigned-cutover", "1.0.0");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--rpm",
        "--add",
        "--root",
        repo.to_str().unwrap(),
        "--out",
        tmp.path().join("dist").to_str().unwrap(),
    ]);

    let output = arx_output(&[
        "cutover",
        "--root",
        repo.to_str().unwrap(),
        "--yum-flat-live",
        public.join("repo").to_str().unwrap(),
        "--staging-dir",
        staging.to_str().unwrap(),
        "--require-signed-rpms",
    ]);

    assert!(
        !output.status.success(),
        "unsigned RPM payloads should block strict yum cutover"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unsigned RPM payload"),
        "failure should distinguish RPM payload signatures from repo metadata signatures: {stderr}"
    );
    assert!(
        !public.join("repo").exists(),
        "failed preflight must leave live yum path untouched"
    );
}

#[test]
fn publish_pre_hook_failure_blocks_metadata_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let deb = tmp.path().join("hooked_1.0-1_amd64.deb");
    write_deb(&deb, "hooked", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        r#"

[[hooks.pre_publish]]
command = "sh"
args = ["-c", "printf '%s:%s' \"$ARX_HOOK\" \"$ARX_FORMATS\" > pre-hook.txt; exit 23"]
"#,
    );

    let output = arx_output(&["publish", "--root", repo.to_str().unwrap(), "--apt"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("hook pre_publish[0] failed"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(repo.join("pre-hook.txt")).unwrap(),
        "pre_publish:apt"
    );
    assert!(
        !repo.join("apt/dists/stable/Release").exists(),
        "pre hook failure must leave client metadata untouched"
    );
}

#[test]
fn publish_post_hook_runs_after_success_with_context() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let deb = tmp.path().join("hooked_1.0-1_amd64.deb");
    write_deb(&deb, "hooked", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        r#"

[[hooks.post_publish]]
command = "sh"
args = ["-c", "test -f apt/dists/stable/Release && printf '%s:%s:%s' \"$ARX_HOOK\" \"$ARX_FORMATS\" \"$ARX_ROOT\" > post-hook.txt"]
"#,
    );

    arx_ok(&["publish", "--root", repo.to_str().unwrap(), "--apt"]);

    let marker = std::fs::read_to_string(repo.join("post-hook.txt")).unwrap();
    assert!(marker.starts_with("post_publish:apt:"), "{marker}");
    assert!(
        marker.ends_with(repo.to_str().unwrap()),
        "ARX_ROOT should be the repository root: {marker}"
    );
    assert!(repo.join("apt/dists/stable/Release").exists());
}

#[test]
fn api_publish_runs_configured_post_hook() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let deb = tmp.path().join("apihook_1.0-1_amd64.deb");
    write_deb(&deb, "apihook", "1.0-1", "amd64");
    arx_ok(&["init", repo.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        repo.to_str().unwrap(),
    ]);
    append_config(
        &repo,
        r#"

[[hooks.post_publish]]
command = "sh"
args = ["-c", "test -f apt/dists/stable/Release && printf '%s:%s' \"$ARX_HOOK\" \"$ARX_FORMATS\" > api-post-hook.txt"]
"#,
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                repo.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let published: serde_json::Value = reqwest::blocking::Client::new()
        .post(format!("{base}/api/v1/publish"))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();

    assert!(
        published["apt"].as_str().unwrap().contains("apt:"),
        "API publish response should include apt summary: {published}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("api-post-hook.txt")).unwrap(),
        "post_publish:apt,yum"
    );
    let _ = child.0.kill();
}

#[test]
fn import_and_mirror_download_from_upstream_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = tmp.path().join("upstream");
    let pool = upstream.join("pool/main");
    let packages_dir = upstream.join("dists/stable/main/binary-amd64");
    std::fs::create_dir_all(&pool).unwrap();
    std::fs::create_dir_all(&packages_dir).unwrap();
    let deb = pool.join("hello_1.0-1_amd64.deb");
    write_deb(&deb, "hello", "1.0-1", "amd64");
    let size = std::fs::metadata(&deb).unwrap().len();
    let sha = sha256_hex(&deb);
    std::fs::write(
        packages_dir.join("Packages"),
        format!(
            "Package: hello\nVersion: 1.0-1\nArchitecture: amd64\nFilename: pool/main/hello_1.0-1_amd64.deb\nSize: {size}\nSHA256: {sha}\n\n"
        ),
    )
    .unwrap();
    let server = start_static_server(upstream);
    wait_for_static_path(&server, "dists/stable/main/binary-amd64/Packages");

    let import_root = tmp.path().join("import-root");
    arx_ok(&["init", import_root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "import",
        &server.base_url,
        "--apt",
        "--root",
        import_root.to_str().unwrap(),
        "--dist",
        "stable",
        "--component",
        "main",
        "--arch",
        "amd64",
    ]);
    assert!(
        import_root
            .join("apt/pool/main/hello_1.0-1_amd64.deb")
            .exists(),
        "import should store downloaded .deb in the apt pool"
    );

    let mirror_root = tmp.path().join("mirror-root");
    arx_ok(&["init", mirror_root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "mirror",
        &server.base_url,
        "--root",
        mirror_root.to_str().unwrap(),
        "--dist",
        "stable",
        "--component",
        "main",
        "--arch",
        "amd64",
    ]);
    assert!(
        mirror_root
            .join("apt/pool/main/hello_1.0-1_amd64.deb")
            .exists(),
        "mirror should store synced .deb in the apt pool"
    );
    assert!(
        mirror_root.join("apt/pool/main/.arx-mirror.toml").exists(),
        "mirror should persist incremental state"
    );
}

#[test]
fn import_accepts_aptly_hash_prefixed_deb_filenames() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = tmp.path().join("upstream");
    let pool = upstream.join("pool/12/9a");
    let packages_dir = upstream.join("dists/stable/main/binary-amd64");
    std::fs::create_dir_all(&pool).unwrap();
    std::fs::create_dir_all(&packages_dir).unwrap();
    std::fs::write(
        upstream.join("dists/stable/Release"),
        "Origin: Example Repository\nLabel: Example Repository\nSuite: oldstable\nCodename: bullseye\n",
    )
    .unwrap();

    let hashed_name = "c54d87724b58ea5cff53b05a4858_hello_1.0-1_amd64.deb";
    let deb = pool.join(hashed_name);
    write_deb(&deb, "hello", "1.0-1", "amd64");
    let size = std::fs::metadata(&deb).unwrap().len();
    let sha = sha256_hex(&deb);
    let packages = format!(
        "Package: hello\nVersion: 1.0-1\nArchitecture: amd64\nFilename: pool/12/9a/{hashed_name}\nSize: {size}\nSHA256: {sha}\n\n"
    );
    std::fs::write(packages_dir.join("Packages.xz"), xz(packages.as_bytes())).unwrap();
    let server = start_static_server(upstream);
    wait_for_static_path(&server, "dists/stable/Release");
    wait_for_static_path(&server, "dists/stable/main/binary-amd64/Packages.xz");
    wait_for_static_path(&server, format!("pool/12/9a/{hashed_name}").as_str());

    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    let import = arx_output(&[
        "import",
        &server.base_url,
        "--apt",
        "--root",
        root.to_str().unwrap(),
        "--dist",
        "stable",
        "--component",
        "main",
        "--arch",
        "amd64",
        "--publish",
    ]);
    assert!(
        import.status.success(),
        "arx import --publish failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&import.stdout),
        String::from_utf8_lossy(&import.stderr)
    );
    let import_stdout = String::from_utf8_lossy(&import.stdout);
    assert!(
        import_stdout.contains("Published: apt:"),
        "import --publish should report published apt metadata:\n{import_stdout}"
    );

    let imported = root.join("apt/pool/main").join(hashed_name);
    assert!(
        imported.exists(),
        "import should preserve upstream aptly-style hash-prefixed basename"
    );

    let config = std::fs::read_to_string(root.join("arx.toml")).unwrap();
    assert!(config.contains("[apt.release]"), "{config}");
    assert!(
        !config.contains("[repo]"),
        "new apt imports should not write legacy [repo]: {config}"
    );
    assert!(config.contains("origin = \"Example Repository\""));
    assert!(config.contains("label = \"Example Repository\""));
    assert!(config.contains("suite = \"oldstable\""));
    assert!(config.contains("codename = \"bullseye\""));

    let published_packages =
        std::fs::read_to_string(root.join("apt/dists/stable/main/binary-amd64/Packages")).unwrap();
    assert!(
        published_packages.contains("Package: hello\n"),
        "publish should read identity from .deb control fields, not the hash-prefixed filename:\n{published_packages}"
    );
    assert!(
        published_packages.contains(&format!("Filename: pool/main/{hashed_name}\n")),
        "publish should emit the imported pool path in Packages metadata:\n{published_packages}"
    );

    let release = std::fs::read_to_string(root.join("apt/dists/stable/Release")).unwrap();
    assert!(release.contains("Origin: Example Repository"));
    assert!(release.contains("Label: Example Repository"));
    assert!(release.contains("Suite: oldstable"));
    assert!(release.contains("Codename: bullseye"));
}

#[test]
fn publish_dist_override_adds_a_second_dist_with_matching_release_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    // Imported repositories carry their own Suite/Codename identity; publishing
    // another dist must not advertise the configured one (ADR-0022).
    let config_path = root.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace(
            "[apt.release]\n",
            "[apt.release]\nsuite = \"oldstable\"\ncodename = \"bullseye\"\n",
        ),
    )
    .unwrap();

    let deb = tmp.path().join("hello_1.0_amd64.deb");
    write_deb(&deb, "hello", "1.0", "amd64");
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);

    arx_ok(&["publish", "--apt", "--root", root.to_str().unwrap()]);
    arx_ok(&[
        "publish",
        "--apt",
        "--dist",
        "trixie",
        "--root",
        root.to_str().unwrap(),
    ]);

    let configured = std::fs::read_to_string(root.join("apt/dists/stable/Release")).unwrap();
    assert!(configured.contains("Suite: oldstable"), "{configured}");
    assert!(configured.contains("Codename: bullseye"), "{configured}");

    let overridden = std::fs::read_to_string(root.join("apt/dists/trixie/Release")).unwrap();
    assert!(
        overridden.contains("Suite: trixie") && overridden.contains("Codename: trixie"),
        "--dist must keep Release identity consistent with the published dist:\n{overridden}"
    );
    assert!(
        overridden.contains("Origin: ArtifactX"),
        "--dist must not reset the configured Origin:\n{overridden}"
    );
    assert!(
        root.join("apt/dists/trixie/main/binary-amd64/Packages")
            .exists(),
        "--dist publish should index the pool under the overridden dist"
    );
    assert!(
        std::fs::read_to_string(&config_path)
            .unwrap()
            .contains("dist = \"stable\""),
        "--dist is a publish-time override and must not rewrite arx.toml"
    );

    let rejected = arx_output(&[
        "publish",
        "--yum",
        "--dist",
        "trixie",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!rejected.status.success(), "--yum --dist must be rejected");
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("no effect with --yum"),
        "stderr should explain that --dist is apt-only: {}",
        String::from_utf8_lossy(&rejected.stderr)
    );
}

#[test]
fn import_api_publish_true_imports_and_publishes_apt_metadata() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let upstream = tmp.path().join("upstream");
    let pool = upstream.join("pool/main");
    let packages_dir = upstream.join("dists/stable/main/binary-amd64");
    std::fs::create_dir_all(&pool).unwrap();
    std::fs::create_dir_all(&packages_dir).unwrap();
    let deb = pool.join("apiimport_1.0-1_amd64.deb");
    write_deb(&deb, "apiimport", "1.0-1", "amd64");
    let size = std::fs::metadata(&deb).unwrap().len();
    let sha = sha256_hex(&deb);
    std::fs::write(
        packages_dir.join("Packages"),
        format!(
            "Package: apiimport\nVersion: 1.0-1\nArchitecture: amd64\nFilename: pool/main/apiimport_1.0-1_amd64.deb\nSize: {size}\nSHA256: {sha}\n\n"
        ),
    )
    .unwrap();
    let upstream_server = start_static_server(upstream);
    wait_for_static_path(&upstream_server, "dists/stable/main/binary-amd64/Packages");

    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    let config_path = root.join("arx.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config = config.replace(
        "allow_private_imports = false",
        "allow_private_imports = true",
    );
    std::fs::write(config_path, config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let import_response = reqwest::blocking::Client::new()
        .post(format!("{base}/api/v1/import"))
        .bearer_auth("test-token")
        .query(&[
            ("url", upstream_server.base_url.as_str()),
            ("apt", "true"),
            ("dist", "stable"),
            ("component", "main"),
            ("publish", "true"),
        ])
        .send()
        .unwrap();
    let import_status = import_response.status();
    let import_body = import_response.text().unwrap();
    assert!(
        import_status.is_success(),
        "API import failed with {import_status}:\n{import_body}"
    );
    let imported: serde_json::Value = serde_json::from_str(&import_body).unwrap();
    assert_eq!(imported["imported"], 1, "import response: {imported}");
    assert!(
        imported["published"].as_str().unwrap().contains("apt:"),
        "publish=true should return apt publish summary: {imported}"
    );
    assert!(
        root.join("apt/dists/stable/Release").exists(),
        "API import publish=true should make apt metadata immediately available"
    );

    let _ = child.0.kill();
}

#[test]
fn export_builds_legacy_apt_and_centos7_friendly_flat_yum_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let deb = tmp.path().join("hello_1.0-1_amd64.deb");
    write_deb(&deb, "hello", "1.0-1", "amd64");

    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm-export.toml");
    let rpm_dist = tmp.path().join("rpm-dist");
    std::fs::write(&payload, b"#!/bin/sh\necho export\n").unwrap();
    write_pack_manifest(&manifest, &payload, "rpmexport", "1.0.0");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        rpm_dist.to_str().unwrap(),
        "--rpm",
    ]);
    let rpm = rpm_dist.join("rpmexport-1.0.0-1.x86_64.rpm");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        rpm.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--component",
        "main",
        "--repo",
        "example",
    ]);
    arx_ok(&["publish", "--root", root.to_str().unwrap(), "--full"]);

    // Fixed fixture suffixes for deterministic export path assertions in this test.
    // These are intentionally arbitrary and not intended to represent a current date.
    const APT_EXPORT_DIR: &str = "public-deb-19700101";
    const YUM_EXPORT_DIR: &str = "public-repo-19700101";
    let apt_export = tmp.path().join(APT_EXPORT_DIR);
    let yum_export = tmp.path().join(YUM_EXPORT_DIR);
    arx_ok(&[
        "export",
        "--root",
        root.to_str().unwrap(),
        "--apt-out",
        apt_export.to_str().unwrap(),
        "--yum-flat-out",
        yum_export.to_str().unwrap(),
        "--repo",
        "example",
        "--arch",
        "x86_64",
    ]);

    assert!(
        apt_export.join("dists/stable/Release").exists(),
        "apt export must expose dists/stable/Release for deb http://host/deb stable main"
    );
    assert!(
        apt_export.join("pool/main/hello_1.0-1_amd64.deb").exists(),
        "apt export must expose the pool under /pool/main"
    );
    let packages =
        std::fs::read_to_string(apt_export.join("dists/stable/main/binary-amd64/Packages"))
            .unwrap();
    assert!(
        packages.contains("Filename: pool/main/hello_1.0-1_amd64.deb"),
        "exported Packages must keep public /pool paths: {packages}"
    );

    assert!(
        yum_export.join("rpmexport-1.0.0-1.x86_64.rpm").exists(),
        "flat yum export must put rpm payloads directly under the public repo root"
    );
    let repomd = std::fs::read_to_string(yum_export.join("repodata/repomd.xml")).unwrap();
    assert!(
        repomd.contains("primary.xml.gz"),
        "CentOS 7 compatibility requires gzip yum metadata: {repomd}"
    );
    assert!(
        !repomd.contains(".xml.xz"),
        "flat export must not switch production metadata to xz-only for CentOS 7: {repomd}"
    );
    assert!(
        yum_export.join("repodata/sha256-primary.xml.gz").exists(),
        "primary metadata must be gzip-compressed"
    );
    assert!(
        !std::fs::symlink_metadata(yum_export.join("repodata"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "public flat yum export should materialize repodata instead of exposing internal state symlinks"
    );
    assert!(
        !yum_export.join(".states").exists(),
        "public flat yum export should not expose internal rollback states"
    );
    assert!(
        !apt_export.join("dists/.states").exists(),
        "public apt export should not expose internal rollback states"
    );
}

#[test]
fn yum_import_accepts_noncanonical_rpm_filenames_and_xz_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let upstream = tmp.path().join("upstream");
    let object_dir = upstream.join("objects/aa");
    let repodata = upstream.join("repodata");
    std::fs::create_dir_all(&object_dir).unwrap();
    std::fs::create_dir_all(&repodata).unwrap();

    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm-import.toml");
    let out = tmp.path().join("dist");
    std::fs::write(&payload, b"#!/bin/sh\necho rpm-import\n").unwrap();
    write_pack_manifest(&manifest, &payload, "rpmimport", "1.0.0");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--rpm",
    ]);

    let rpm_name = "sha256-deadbeef-not-nevra.rpm";
    let upstream_rpm = object_dir.join(rpm_name);
    std::fs::copy(out.join("rpmimport-1.0.0-1.x86_64.rpm"), &upstream_rpm).unwrap();
    let size = std::fs::metadata(&upstream_rpm).unwrap().len();
    let sha = sha256_hex(&upstream_rpm);

    let server = start_static_server(upstream);
    let primary = format!(
        r#"<metadata packages="1">
  <package type="rpm">
    <name>rpmimport</name>
    <arch>x86_64</arch>
    <version epoch="0" ver="1.0.0" rel="1"/>
    <checksum type="sha256" pkgid="YES">{sha}</checksum>
    <size package="{size}" installed="{size}" archive="{size}"/>
    <location href="{}/objects/aa/{rpm_name}"/>
  </package>
</metadata>
"#,
        server.base_url
    );
    std::fs::write(repodata.join("primary.xml.xz"), xz(primary.as_bytes())).unwrap();
    std::fs::write(
        repodata.join("repomd.xml"),
        r#"<repomd><data type="primary"><location href="repodata/primary.xml.xz"/></data></repomd>
"#,
    )
    .unwrap();

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    let import = arx_output(&[
        "import",
        &server.base_url,
        "--yum",
        "--root",
        root.to_str().unwrap(),
        "--component",
        "staging",
        "--publish",
    ]);
    assert!(
        import.status.success(),
        "arx import --publish --yum failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&import.stdout),
        String::from_utf8_lossy(&import.stderr)
    );
    let import_stdout = String::from_utf8_lossy(&import.stdout);
    assert!(
        import_stdout.contains("Published: yum:"),
        "import --publish should report published yum metadata:\n{import_stdout}"
    );

    assert!(
        root.join("yum/staging/x86_64").join(rpm_name).exists(),
        "yum import should preserve upstream basename but place rpm under the package arch dir"
    );
    assert!(
        root.join("yum/staging/x86_64/repodata/repomd.xml").exists(),
        "imported rpm should publish as a normal yum repository"
    );
    let imported_rpm = root.join("yum/staging/x86_64").join(rpm_name);
    let imported_sha = sha256_hex(&imported_rpm);
    let duplicate = arx_output(&[
        "import",
        &server.base_url,
        "--yum",
        "--root",
        root.to_str().unwrap(),
        "--component",
        "staging",
    ]);
    assert!(
        duplicate.status.success(),
        "default repeated import failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&duplicate.stdout),
        String::from_utf8_lossy(&duplicate.stderr)
    );
    assert!(
        String::from_utf8_lossy(&duplicate.stdout).contains("Imported 0 package(s)."),
        "default repeated import should skip identical upstream bytes:\n{}",
        String::from_utf8_lossy(&duplicate.stdout)
    );
    assert_eq!(
        sha256_hex(&imported_rpm),
        imported_sha,
        "default import must preserve the existing RPM bytes"
    );

    let existing_target = common::arx_command()
        .args([
            "import",
            &server.base_url,
            "--yum",
            "--strict",
            "--resign-rpms",
            "--root",
            root.to_str().unwrap(),
            "--component",
            "staging",
        ])
        .output()
        .unwrap();
    assert!(
        !existing_target.status.success(),
        "strict re-sign must refuse to replace an existing RPM"
    );
    let existing_stderr = String::from_utf8_lossy(&existing_target.stderr);
    assert!(
        existing_stderr.contains("refusing to replace an RPM"),
        "existing-target failure should explain the safe path:\n{existing_stderr}"
    );
    assert_eq!(
        sha256_hex(&imported_rpm),
        imported_sha,
        "re-signing must not mutate a package already in the repository"
    );

    let empty_path = tmp.path().join("empty-path");
    std::fs::create_dir(&empty_path).unwrap();
    let resign = common::arx_command()
        .args([
            "import",
            &server.base_url,
            "--yum",
            "--strict",
            "--resign-rpms",
            "--root",
            root.to_str().unwrap(),
            "--component",
            "resigned",
        ])
        .env("PATH", &empty_path)
        .output()
        .unwrap();
    assert!(
        !resign.status.success(),
        "strict import must fail when rpmsign is unavailable"
    );
    let resign_stderr = String::from_utf8_lossy(&resign.stderr);
    assert!(
        resign_stderr.contains("rpmsign --resign"),
        "signer failure should identify rpmsign --resign:\n{resign_stderr}"
    );
    assert!(
        !root
            .join("yum/resigned")
            .join(format!(".incoming-{rpm_name}"))
            .exists(),
        "failed signer must clean its temporary RPM"
    );
    assert!(
        !root.join("yum/resigned/x86_64").join(rpm_name).exists(),
        "a failed re-sign must not publish an unmodified RPM"
    );
    assert_eq!(
        sha256_hex(&imported_rpm),
        imported_sha,
        "a failed re-sign must leave the existing RPM unchanged"
    );
}

#[test]
fn yum_import_skips_invalid_metadata_entries_and_keeps_importing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let upstream = tmp.path().join("upstream");
    let repodata = upstream.join("repodata");
    std::fs::create_dir_all(&repodata).unwrap();

    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm-import.toml");
    let out = tmp.path().join("dist");
    std::fs::write(&payload, b"#!/bin/sh\necho rpm-import\n").unwrap();
    write_pack_manifest(&manifest, &payload, "rpmimport", "1.0.0");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--rpm",
    ]);

    let rpm_name = "rpmimport-1.0.0-1.x86_64.rpm";
    let upstream_rpm = upstream.join(rpm_name);
    std::fs::copy(out.join(rpm_name), &upstream_rpm).unwrap();
    let size = std::fs::metadata(&upstream_rpm).unwrap().len();
    let sha = sha256_hex(&upstream_rpm);
    let bad_size = size + 1;

    let server = start_static_server(upstream);
    let primary = format!(
        r#"<metadata packages="2">
  <package type="rpm">
    <name>rpmimport</name>
    <arch>x86_64</arch>
    <version epoch="0" ver="1.0.0" rel="1"/>
    <checksum type="sha256" pkgid="YES">{sha}</checksum>
    <size package="{bad_size}" installed="{bad_size}" archive="{bad_size}"/>
    <location href="{rpm_name}"/>
  </package>
  <package type="rpm">
    <name>rpmimport</name>
    <arch>x86_64</arch>
    <version epoch="0" ver="1.0.0" rel="1"/>
    <checksum type="sha256" pkgid="YES">{sha}</checksum>
    <size package="{size}" installed="{size}" archive="{size}"/>
    <location href="{rpm_name}"/>
  </package>
</metadata>
"#
    );
    std::fs::write(repodata.join("primary.xml.gz"), gzip(primary.as_bytes())).unwrap();
    std::fs::write(
        repodata.join("repomd.xml"),
        r#"<repomd><data type="primary"><location href="repodata/primary.xml.gz"/></data></repomd>
"#,
    )
    .unwrap();

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    let output = arx_output(&[
        "import",
        &server.base_url,
        "--yum",
        "--root",
        root.to_str().unwrap(),
        "--component",
        "staging",
    ]);
    assert!(
        output.status.success(),
        "yum import should skip the bad entry and keep importing\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        root.join("yum/staging/x86_64").join(rpm_name).exists(),
        "valid entry should still be imported"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WARNING: skipped 1 invalid yum metadata entry during import"),
        "best-effort import should summarize the accepted metadata delta: {stderr}"
    );
    assert!(
        stderr.contains("use --strict to fail"),
        "best-effort summary should point operators at the cutover gate: {stderr}"
    );

    let strict_root = tmp.path().join("repo-strict");
    arx_ok(&["init", strict_root.to_str().unwrap(), "--no-key"]);
    let strict = arx_output(&[
        "import",
        &server.base_url,
        "--yum",
        "--strict",
        "--root",
        strict_root.to_str().unwrap(),
        "--component",
        "staging",
    ]);
    assert!(
        !strict.status.success(),
        "strict yum import must fail when upstream metadata has invalid entries"
    );
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(
        stderr.contains("strict yum import refused"),
        "strict failure should explain skipped metadata entries: {stderr}"
    );
}

#[test]
fn publish_history_and_rollback_cli_work_together() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let pkg1 = tmp.path().join("hello_1.0-1_amd64.deb");
    let pkg2 = tmp.path().join("hello_2.0-1_amd64.deb");
    write_deb(&pkg1, "hello", "1.0-1", "amd64");
    write_deb(&pkg2, "hello", "2.0-1", "amd64");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        pkg1.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--component",
        "main",
    ]);
    arx_ok(&["publish", "--apt", "--root", root.to_str().unwrap()]);
    let first_release = std::fs::read_to_string(root.join("apt/dists/stable/Release")).unwrap();

    std::thread::sleep(Duration::from_millis(1100));
    arx_ok(&[
        "add",
        pkg2.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--component",
        "main",
    ]);
    arx_ok(&["publish", "--apt", "--root", root.to_str().unwrap()]);
    let second_release = std::fs::read_to_string(root.join("apt/dists/stable/Release")).unwrap();
    assert_ne!(
        first_release, second_release,
        "second publish should update Release"
    );

    let history = arx_output(&["history", "stable", "--root", root.to_str().unwrap()]);
    assert!(history.status.success());
    let history_text = String::from_utf8_lossy(&history.stdout);
    assert!(
        history_text.contains("stable"),
        "history output: {history_text}"
    );

    arx_ok(&["rollback", "stable", "--root", root.to_str().unwrap()]);
    let rolled_back = std::fs::read_to_string(root.join("apt/dists/stable/Release")).unwrap();
    assert_eq!(
        rolled_back, first_release,
        "rollback should restore previous state"
    );
}

#[test]
fn serve_and_push_round_trip_a_deb_package() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let pkg = tmp.path().join("hello_1.0-1_amd64.deb");
    write_deb(&pkg, "hello", "1.0-1", "amd64");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    arx_ok(&[
        "push",
        pkg.to_str().unwrap(),
        "--url",
        &base,
        "--token",
        "test-token",
        "--component",
        "main",
    ]);
    assert!(root.join("apt/pool/main/hello_1.0-1_amd64.deb").exists());
    assert!(root.join("apt/dists/stable/Release").exists());

    let _ = child.0.kill();
}

#[test]
fn package_list_api_supports_search_filters() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let first = tmp.path().join("api-demo_1.0-1_amd64.deb");
    let second = tmp.path().join("api-other_1.0-1_amd64.deb");
    write_deb(&first, "api-demo", "1.0-1", "amd64");
    write_deb(&second, "api-other", "1.0-1", "amd64");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        first.to_str().unwrap(),
        second.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let response: serde_json::Value =
        reqwest::blocking::get(format!("{base}/api/v1/packages?q=demo&apt=true&scope=main"))
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
    let packages = response.as_array().expect("array response");
    assert_eq!(packages.len(), 1, "filtered package list: {response}");
    assert_eq!(packages[0]["name"], "api-demo");
    assert_eq!(packages[0]["kind"], "apt");

    let _ = child.0.kill();
}

#[test]
fn gc_api_supports_package_scope_and_retention_fields() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    for v in ["1.0", "2.0", "3.0"] {
        let target = tmp.path().join(format!("api-gc_{v}_amd64.deb"));
        let other = tmp.path().join(format!("api-keep_{v}_amd64.deb"));
        write_deb(&target, "api-gc", &format!("{v}-1"), "amd64");
        write_deb(&other, "api-keep", &format!("{v}-1"), "amd64");
        arx_ok(&[
            "add",
            target.to_str().unwrap(),
            other.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
        ]);
        std::thread::sleep(Duration::from_millis(1100));
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });
    let client = reqwest::blocking::Client::new();

    let dry_run: serde_json::Value = client
        .post(format!(
            "{base}/api/v1/gc?name=api-gc&keep=1&apt=true&dry_run=true"
        ))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(dry_run["dry_run"], true);
    assert_eq!(dry_run["retained_for_rollback"], 0);
    assert_eq!(dry_run["deferred"], 0);
    assert!(dry_run["bytes_freed"].as_u64().unwrap() > 0);
    assert_eq!(dry_run["published"], serde_json::Value::Null);
    assert_eq!(
        dry_run["pruned"].as_array().unwrap().len(),
        2,
        "dry-run should report old target versions only: {dry_run}"
    );
    assert!(root.join("apt/pool/main/api-gc_1.0_amd64.deb").exists());

    let pruned: serde_json::Value = client
        .post(format!("{base}/api/v1/gc?name=api-gc&keep=1&apt=true"))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(pruned["dry_run"], false);
    assert_eq!(pruned["pruned"].as_array().unwrap().len(), 2);
    assert!(
        pruned["published"].as_str().unwrap().contains("apt:"),
        "non-dry-run API GC should republish: {pruned}"
    );
    assert!(!root.join("apt/pool/main/api-gc_1.0_amd64.deb").exists());
    assert!(root.join("apt/pool/main/api-gc_3.0_amd64.deb").exists());
    assert!(
        root.join("apt/pool/main/api-keep_1.0_amd64.deb").exists(),
        "name-scoped API GC must not prune unrelated packages"
    );

    let _ = child.0.kill();
}

#[test]
fn api_workflow_covers_documented_publish_history_rollback_and_promote() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let first = tmp.path().join("api-flow_1.0-1_amd64.deb");
    let second = tmp.path().join("api-flow_2.0-1_amd64.deb");
    let staged = tmp.path().join("api-promote_1.0-1_amd64.deb");
    write_deb(&first, "api-flow", "1.0-1", "amd64");
    write_deb(&second, "api-flow", "2.0-1", "amd64");
    write_deb(&staged, "api-promote", "1.0-1", "amd64");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });
    let client = reqwest::blocking::Client::new();

    for (path, filename, component) in [
        (&first, "api-flow_1.0-1_amd64.deb", "main"),
        (&second, "api-flow_2.0-1_amd64.deb", "main"),
        (&staged, "api-promote_1.0-1_amd64.deb", "staging"),
    ] {
        let response: serde_json::Value = client
            .post(format!("{base}/api/v1/packages"))
            .bearer_auth("test-token")
            .header("X-Arx-Filename", filename)
            .header("X-Arx-Component", component)
            .body(std::fs::read(path).unwrap())
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert!(
            response["published"].as_str().unwrap().contains("apt:"),
            "upload should publish apt metadata: {response}"
        );
    }

    let filtered: serde_json::Value = client
        .get(format!(
            "{base}/api/v1/packages?q=api-flow&apt=true&scope=main"
        ))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        filtered.as_array().unwrap().len(),
        2,
        "API search should find both uploaded versions: {filtered}"
    );

    let dry_run: serde_json::Value = client
        .post(format!(
            "{base}/api/v1/gc?name=api-flow&keep=1&apt=true&dry_run=true&ignore_rollback_states=true"
        ))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(dry_run["dry_run"], true);
    assert_eq!(
        dry_run["published"],
        serde_json::Value::Null,
        "dry-run GC must not publish: {dry_run}"
    );
    assert_eq!(
        dry_run["pruned"].as_array().unwrap().len(),
        1,
        "dry-run GC should report the old version: {dry_run}"
    );

    let promoted: serde_json::Value = client
        .post(format!(
            "{base}/api/v1/promote?name=api-promote&from=staging&to=main&version=1.0-1&apt=true"
        ))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(promoted["moved"], 1, "promote response: {promoted}");

    let published: serde_json::Value = client
        .post(format!("{base}/api/v1/publish"))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        published["apt"].as_str().unwrap().contains("apt:"),
        "publish response should include apt summary: {published}"
    );

    let history: serde_json::Value = client
        .get(format!("{base}/api/v1/history/stable"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        history.as_array().unwrap().len() >= 2,
        "API history should expose retained published states: {history}"
    );

    let rollback: serde_json::Value = client
        .post(format!("{base}/api/v1/rollback/stable"))
        .bearer_auth("test-token")
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        rollback["previous"], "stable",
        "rollback response: {rollback}"
    );
    assert!(
        !rollback["current"].as_str().unwrap().is_empty(),
        "rollback should report the restored state id: {rollback}"
    );

    let _ = child.0.kill();
}

#[test]
fn serve_rejects_uploaded_deb_with_control_character_without_touching_the_pool() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let good = tmp.path().join("cr-api_1.0-1_amd64.deb");
    let bad = tmp.path().join("cr-api-bad-upload.deb");
    write_deb(&good, "cr-api", "1.0-1", "amd64");
    write_deb(&bad, "cr-api", "1.0\r-1", "amd64");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        good.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    arx_ok(&["publish", "--root", root.to_str().unwrap(), "--no-live"]);

    let pool = root.join("apt/pool/main/cr-api_1.0-1_amd64.deb");
    let pool_before = std::fs::read(&pool).unwrap();
    let packages = root.join("apt/dists/stable/main/binary-amd64/Packages");
    let index_before = std::fs::read_to_string(&packages).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let _child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    // `arx push` / POST /api/v1/packages is a second ingest path: a same-name
    // upload must not overwrite the valid package before validation runs.
    let response = reqwest::blocking::Client::new()
        .post(format!("{base}/api/v1/packages"))
        .bearer_auth("test-token")
        .header("X-Arx-Filename", "cr-api_1.0-1_amd64.deb")
        .header("X-Arx-Component", "main")
        .body(std::fs::read(&bad).unwrap())
        .send()
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "a control character in the uploaded control file is a client error"
    );
    let body = response.text().unwrap();
    assert!(
        body.contains("U+000D"),
        "error should name the offending byte: {body}"
    );

    assert_eq!(
        std::fs::read(&pool).unwrap(),
        pool_before,
        "an existing valid package must not be overwritten by a rejected upload"
    );
    assert_eq!(
        std::fs::read_to_string(&packages).unwrap(),
        index_before,
        "the published index must not change after a rejected upload"
    );
}

#[test]
fn serve_rejects_unauthenticated_write_when_token_is_configured() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let client = reqwest::blocking::Client::new();
    let public_health = client.get(format!("{base}/api/v1/health")).send().unwrap();
    assert_eq!(public_health.status(), reqwest::StatusCode::OK);
    let openapi = client
        .get(format!("{base}/api/openapi.yaml"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .unwrap();
    assert!(openapi.starts_with("openapi: 3.1.0"), "{openapi}");
    let docs = client
        .get(format!("{base}/api/docs"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .unwrap();
    assert!(docs.contains("SwaggerUIBundle"), "{docs}");

    let unauthenticated_write = client.post(format!("{base}/api/v1/gc")).send().unwrap();
    assert_eq!(
        unauthenticated_write.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "token-configured writes must reject missing Authorization"
    );

    let wrong_token_write = client
        .post(format!("{base}/api/v1/gc"))
        .bearer_auth("wrong-token")
        .send()
        .unwrap();
    assert_eq!(
        wrong_token_write.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    let authed_write = client
        .post(format!("{base}/api/v1/gc?dry_run=true"))
        .bearer_auth("test-token")
        .send()
        .unwrap();
    assert!(
        authed_write.status().is_success(),
        "correct token should pass middleware, got {}",
        authed_write.status()
    );

    let _ = child.0.kill();
}

#[test]
fn serve_does_not_expose_private_signing_keys() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    std::fs::create_dir_all(root.join("keys")).unwrap();
    std::fs::write(
        root.join("keys/private.asc"),
        b"private key must not be served",
    )
    .unwrap();
    std::fs::write(
        root.join("keys/private.asc.old"),
        b"old private key must not be served",
    )
    .unwrap();
    std::fs::write(root.join("keys/public.asc"), b"public key may be served").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let client = reqwest::blocking::Client::new();
    for path in [
        "keys/private.asc",
        "keys/private.asc.old",
        "keys/private%2Easc",
    ] {
        let response = client.get(format!("{base}/{path}")).send().unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "sensitive path {path} must not be served"
        );
    }

    let public = client
        .get(format!("{base}/keys/public.asc"))
        .send()
        .unwrap();
    assert_eq!(public.status(), reqwest::StatusCode::OK);

    let _ = child.0.kill();
}

#[test]
fn serve_can_mount_legacy_live_dirs_without_changing_api_root() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let apt_live = tmp.path().join("public-deb");
    let yum_live = tmp.path().join("public-repo");
    let deb = tmp.path().join("servedlive_1.0-1_amd64.deb");
    let payload = tmp.path().join("servedlive.sh");
    let manifest = tmp.path().join("servedlive-rpm.toml");
    write_deb(&deb, "servedlive", "1.0-1", "amd64");
    std::fs::write(&payload, b"#!/bin/sh\necho servedlive\n").unwrap();
    write_pack_manifest(&manifest, &payload, "servedlive", "1.0.0");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "add",
        deb.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--rpm",
        "--add",
        "--root",
        root.to_str().unwrap(),
        "--repo",
        "servedrepo",
        "--out",
        tmp.path().join("dist").to_str().unwrap(),
    ]);
    arx_ok(&[
        "publish",
        "--root",
        root.to_str().unwrap(),
        "--apt-live",
        apt_live.to_str().unwrap(),
        "--yum-flat-live",
        yum_live.to_str().unwrap(),
        "--repo",
        "servedrepo",
        "--arch",
        "x86_64",
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--apt-live",
                apt_live.to_str().unwrap(),
                "--yum-flat-live",
                yum_live.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let client = reqwest::blocking::Client::new();
    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/v1/packages"))
        .header(reqwest::header::ORIGIN, "https://ted.example")
        .header(reqwest::header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(
            reqwest::header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization, content-type",
        )
        .send()
        .unwrap();
    assert_eq!(preflight.status(), reqwest::StatusCode::OK);
    assert_eq!(
        preflight
            .headers()
            .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("*")
    );
    let allowed_headers = preflight
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_HEADERS)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(allowed_headers.contains("authorization"));
    assert!(allowed_headers.contains("content-type"));

    let canonical_apt = client
        .get(format!("{base}/apt/dists/stable/Release"))
        .send()
        .unwrap();
    assert_eq!(canonical_apt.status(), reqwest::StatusCode::OK);

    let legacy_apt = client
        .get(format!("{base}/deb/dists/stable/Release"))
        .send()
        .unwrap();
    assert_eq!(legacy_apt.status(), reqwest::StatusCode::OK);

    let legacy_yum = client
        .get(format!("{base}/repo/repodata/repomd.xml"))
        .send()
        .unwrap();
    assert_eq!(legacy_yum.status(), reqwest::StatusCode::OK);

    let packages: serde_json::Value = client
        .get(format!("{base}/api/v1/packages?name_prefix=servedlive"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let kinds: std::collections::BTreeSet<_> = packages
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        std::collections::BTreeSet::from(["apt", "yum"]),
        "API list must still read canonical --root, not the live static dirs: {packages}"
    );

    let private = client
        .get(format!("{base}/keys/private.asc"))
        .send()
        .unwrap();
    assert_eq!(private.status(), reqwest::StatusCode::NOT_FOUND);

    let _ = child.0.kill();
}

#[test]
fn serve_blocks_configured_private_signing_key_path() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let config_path = root.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config
            .replace(
                "private_key = \"keys/private.asc\"",
                "private_key = \"secrets/custom-signing-key.asc\"",
            )
            .replace(
                "public_key = \"keys/public.asc\"",
                "public_key = \"secrets/custom-signing-key.pub.asc\"",
            ),
    )
    .unwrap();

    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(
        root.join("secrets/custom-signing-key.asc"),
        b"configured private key must not be served",
    )
    .unwrap();
    std::fs::write(
        root.join("secrets/custom-signing-key.asc.bak"),
        b"configured backup private key must not be served",
    )
    .unwrap();
    std::fs::write(
        root.join("secrets/custom-signing-key.pub.asc"),
        b"configured public key may be served",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });

    let client = reqwest::blocking::Client::new();
    for path in [
        "secrets/custom-signing-key.asc",
        "secrets/custom-signing-key.asc.bak",
    ] {
        let response = client.get(format!("{base}/{path}")).send().unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "configured sensitive path {path} must not be served"
        );
    }

    let public = client
        .get(format!("{base}/secrets/custom-signing-key.pub.asc"))
        .send()
        .unwrap();
    assert_eq!(public.status(), reqwest::StatusCode::OK);

    let _ = child.0.kill();
}

#[test]
fn serve_upload_response_uses_configured_storage_paths() {
    let _serve_guard = SERVE_TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let deb = tmp.path().join("stored_1.0-1_amd64.deb");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("stored-rpm.toml");
    let out = tmp.path().join("dist");
    write_deb(&deb, "stored", "1.0-1", "amd64");
    std::fs::write(&payload, b"#!/bin/sh\necho stored\n").unwrap();
    write_pack_manifest(&manifest, &payload, "storedrpm", "1.0.0");

    arx_ok(&[
        "init",
        root.to_str().unwrap(),
        "--no-key",
        "--pool-dir",
        "pkgs",
    ]);
    let config_path = root.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace("base_dir = \"yum\"", "base_dir = \"rpmrepos\""),
    )
    .unwrap();
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--rpm",
    ]);
    let rpm = out.join("storedrpm-1.0.0-1.x86_64.rpm");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "serve",
                "--root",
                root.to_str().unwrap(),
                "--addr",
                &addr.to_string(),
            ])
            .env("ARX_SERVE_TOKEN", "test-token")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    wait_for("serve health", Duration::from_secs(10), || {
        reqwest::blocking::get(format!("{base}/api/v1/health"))
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    });
    let client = reqwest::blocking::Client::new();

    let deb_response: serde_json::Value = client
        .post(format!("{base}/api/v1/packages"))
        .bearer_auth("test-token")
        .header("X-Arx-Filename", "stored_1.0-1_amd64.deb")
        .header("X-Arx-Component", "main")
        .body(std::fs::read(&deb).unwrap())
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        deb_response["stored"],
        "apt/pkgs/main/stored_1.0-1_amd64.deb"
    );

    let rpm_response: serde_json::Value = client
        .post(format!("{base}/api/v1/packages"))
        .bearer_auth("test-token")
        .header("X-Arx-Filename", "storedrpm-1.0.0-1.x86_64.rpm")
        .header("X-Arx-Repo", "custom")
        .body(std::fs::read(&rpm).unwrap())
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        rpm_response["stored"],
        "rpmrepos/custom/x86_64/storedrpm-1.0.0-1.x86_64.rpm"
    );

    let _ = child.0.kill();
}

#[test]
fn watch_imports_new_package_and_publishes_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let watch_dir = tmp.path().join("watch");
    std::fs::create_dir_all(&watch_dir).unwrap();
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let mut child = ChildGuard(
        common::arx_command()
            .args([
                "watch",
                watch_dir.to_str().unwrap(),
                "--root",
                root.to_str().unwrap(),
                "--interval",
                "1",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    let pkg = watch_dir.join("watched_1.0-1_amd64.deb");
    write_deb(&pkg, "watched", "1.0-1", "amd64");
    wait_for("watch import", Duration::from_secs(10), || {
        root.join("apt/pool/main/watched_1.0-1_amd64.deb").exists()
            && root.join("apt/dists/stable/Release").exists()
    });

    let _ = child.0.kill();
}

#[test]
fn compose_generates_deployment_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let out = tmp.path().join("compose-out");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    arx_ok(&[
        "compose",
        "--root",
        root.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(out.join("docker-compose.yml").exists());
    assert!(out.join("Dockerfile").exists());
}

#[test]
fn release_packaging_includes_systemd_service_unit() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under crates/arx");
    let manifest = std::fs::read_to_string(repo.join("packaging/arx.toml")).unwrap();
    assert!(
        manifest.contains("packaging/arx.service"),
        "packaging/arx.toml must package the service unit"
    );
    assert!(
        manifest.contains("/usr/lib/systemd/system/arx.service"),
        "packaged service unit should land in systemd's unit directory"
    );

    let workflow = std::fs::read_to_string(repo.join(".github/workflows/release.yml")).unwrap();
    assert!(
        workflow.contains("cp packaging/arx.service /tmp/pack/$arch/arx.service"),
        "release workflow must stage the service unit for self-packaging"
    );
    assert!(
        workflow
            .matches("/usr/lib/systemd/system/arx.service")
            .count()
            >= 2,
        "release workflow must include the unit in both deb and rpm manifests"
    );
}

#[test]
fn pack_cli_flags_and_add_place_expected_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let out = tmp.path().join("dist");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("pkg.toml");
    std::fs::write(&payload, b"#!/bin/sh\necho packed\n").unwrap();
    write_pack_manifest(&manifest, &payload, "packed", "1.0.0");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--deb",
    ]);
    assert!(out.join("packed_1.0.0_amd64.deb").exists());
    assert!(
        !out.join("packed-1.0.0-1.x86_64.rpm").exists(),
        "--deb should not emit rpm"
    );

    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--rpm",
        "--apk",
        "--arch-pkg",
    ]);
    assert!(out.join("packed-1.0.0-1.x86_64.rpm").exists());
    assert!(out.join("packed-1.0.0-r0.x86_64.apk").exists());
    assert!(out.join("packed-1.0.0-1-x86_64.pkg.tar.zst").exists());

    let add_out = tmp.path().join("add-dist");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        add_out.to_str().unwrap(),
        "--add",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(root.join("apt/pool/main/packed_1.0.0_amd64.deb").exists());
    assert!(root
        .join("yum/myrepo/x86_64/packed-1.0.0-1.x86_64.rpm")
        .exists());
    assert!(add_out.join("packed-1.0.0-1-x86_64.pkg.tar.zst").exists());
}

#[test]
fn pack_arch_flag_overrides_standalone_manifest_arch() {
    // #131: --arch must override the arch declared in a standalone TOML manifest.
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("dist");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("pkg.toml");
    std::fs::write(&payload, b"#!/bin/sh\necho hello\n").unwrap();
    // write_pack_manifest writes arch = "x86_64" by default.
    write_pack_manifest(&manifest, &payload, "mypkg", "2.0.0");

    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--deb",
        "--arch",
        "arm64",
    ]);
    // arm64 overrides the x86_64 in the manifest; deb uses arm64 spelling.
    assert!(
        out.join("mypkg_2.0.0_arm64.deb").exists(),
        "expected arm64 deb; dist contains: {:?}",
        std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
    assert!(
        !out.join("mypkg_2.0.0_amd64.deb").exists(),
        "amd64 deb must not appear when --arch arm64 is set"
    );
}

#[test]
fn pack_arch_flag_overrides_cargo_toml_arch() {
    // #131: --arch must also override arch declared in [package.metadata.arx].arch
    // when packing from a Cargo.toml.
    let tmp = tempfile::tempdir().unwrap();
    let crate_root = tmp.path().join("crate");
    let target_dir = tmp.path().join("tgt");
    let bin = target_dir
        .join("aarch64-unknown-linux-musl")
        .join("release")
        .join("mypkg");
    let out = tmp.path().join("dist");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\necho mypkg\n").unwrap();
    std::fs::create_dir_all(&crate_root).unwrap();
    std::fs::write(
        crate_root.join("Cargo.toml"),
        r#"
        [package]
        name = "mypkg"
        version = "2.0.0"
        edition = "2021"
        description = "arch override test"
        license = "MIT"

        [package.metadata.arx]
        maintainer = "T <t@localhost>"
        arch = "amd64"
        "#,
    )
    .unwrap();

    arx_ok(&[
        "pack",
        crate_root.join("Cargo.toml").to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--deb",
        "--target-dir",
        target_dir.to_str().unwrap(),
        "--target",
        "aarch64-unknown-linux-musl",
        "--arch",
        "arm64",
    ]);
    assert!(
        out.join("mypkg_2.0.0_arm64.deb").exists(),
        "expected arm64 deb; dist contains: {:?}",
        std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
}

#[test]
fn pack_cargo_manifest_uses_explicit_target_profile_and_target_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let crate_root = tmp.path().join("crate");
    let target_dir = tmp.path().join("custom-target");
    let bin = target_dir
        .join("x86_64-unknown-linux-gnu")
        .join("debug")
        .join("packtool");
    let out = tmp.path().join("dist");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\necho packtool\n").unwrap();
    std::fs::create_dir_all(crate_root.join("src")).unwrap();
    std::fs::write(
        crate_root.join("Cargo.toml"),
        r#"
        [package]
        name = "packtool"
        version = "1.0.0"
        edition = "2021"
        description = "pack target test"
        license = "MIT"

        [package.metadata.arx]
        maintainer = "T <t@localhost>"
        "#,
    )
    .unwrap();

    arx_ok(&[
        "pack",
        crate_root.join("Cargo.toml").to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--deb",
        "--target-dir",
        target_dir.to_str().unwrap(),
        "--target",
        "x86_64-unknown-linux-gnu",
        "--profile",
        "dev",
    ]);

    assert!(out.join("packtool_1.0.0_amd64.deb").exists());
}

#[test]
fn default_pack_skips_an_apk_that_cannot_be_expressed() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("dist");
    let payload = tmp.path().join("payload");
    let manifest = tmp.path().join("pkg.toml");
    std::fs::write(&payload, "x").unwrap();
    write_pack_manifest(&manifest, &payload, "skips", "1.0.0");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let text = text.replace("[[files]]", "depends = [\"a | b\"]\n[[files]]");
    std::fs::write(&manifest, text).unwrap();

    let args = [
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ];
    let output = arx_output(&args);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Skipped .apk"), "{stderr}");
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 3);

    let output = arx_output(&[&args[..], &["--apk"]].concat());
    assert!(!output.status.success(), "an explicit --apk must fail");

    // Any other failure is an error in the default set too.
    write_pack_manifest(&manifest, &payload, "skips", "1.0.0");
    std::fs::create_dir(out.join("skips-1.0.0-r0.x86_64.apk")).unwrap();
    assert!(!arx_output(&args).status.success());
}

#[test]
fn pack_source_date_flag_overrides_env_for_apk_timestamps() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("dist");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("pkg.toml");
    std::fs::write(&payload, b"#!/bin/sh\necho timestamped\n").unwrap();
    write_pack_manifest(&manifest, &payload, "timestamped", "1.0.0");

    let output = common::arx_command()
        .args([
            "pack",
            manifest.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--apk",
            "--source-date",
            "1234",
        ])
        .env("SOURCE_DATE_EPOCH", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "arx pack failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let apk = out.join("timestamped-1.0.0-r0.x86_64.apk");
    let data = std::fs::read(&apk).unwrap();
    let gz = flate2::read::MultiGzDecoder::new(data.as_slice());
    let mut archive = tar::Archive::new(gz);
    let mut payload_mtime = None;
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        if entry.path().unwrap().to_string_lossy() == "usr/bin/timestamped" {
            payload_mtime = Some(entry.header().mtime().unwrap());
        }
    }

    assert_eq!(payload_mtime, Some(1234));
}

#[test]
fn add_accepts_directory_inputs_recursively_in_stable_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let input = tmp.path().join("incoming");
    let first_dir = input.join("a-first");
    let nested = input.join("z-nested");
    let rpm_out = tmp.path().join("rpm-out");
    let payload = tmp.path().join("payload.sh");
    let manifest = tmp.path().join("rpm.toml");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(input.join("README.txt"), "ignored").unwrap();
    std::fs::write(&payload, b"#!/bin/sh\necho diradd\n").unwrap();
    write_pack_manifest(&manifest, &payload, "dirrpm", "1.0.0");
    arx_ok(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        rpm_out.to_str().unwrap(),
        "--rpm",
    ]);

    let first = first_dir.join("dirdeb-a_1.0-1_amd64.deb");
    let second = nested.join("dirdeb-z_1.0-1_amd64.deb");
    write_deb(&first, "dirdeb-a", "1.0-1", "amd64");
    write_deb(&second, "dirdeb-z", "1.0-1", "amd64");
    std::fs::copy(
        rpm_out.join("dirrpm-1.0.0-1.x86_64.rpm"),
        nested.join("dirrpm-1.0.0-1.x86_64.rpm"),
    )
    .unwrap();

    let output = arx_output(&[
        "add",
        input.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "arx add directory failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_idx = stdout
        .find("dirdeb-a_1.0-1_amd64.deb")
        .expect("first deb add line");
    let second_idx = stdout
        .find("dirdeb-z_1.0-1_amd64.deb")
        .expect("second deb add line");
    let rpm_idx = stdout
        .find("dirrpm-1.0.0-1.x86_64.rpm")
        .expect("rpm add line");
    assert!(
        first_idx < second_idx && second_idx < rpm_idx,
        "directory add output should be stable sorted order:\n{stdout}"
    );
    assert!(root.join("apt/pool/main/dirdeb-a_1.0-1_amd64.deb").exists());
    assert!(root.join("apt/pool/main/dirdeb-z_1.0-1_amd64.deb").exists());
    assert!(root
        .join("yum/myrepo/x86_64/dirrpm-1.0.0-1.x86_64.rpm")
        .exists());

    arx_ok(&["publish", "--root", root.to_str().unwrap(), "--full"]);
    let packages =
        std::fs::read_to_string(root.join("apt/dists/stable/main/binary-amd64/Packages")).unwrap();
    assert!(packages.contains("Package: dirdeb-a"));
    assert!(packages.contains("Package: dirdeb-z"));
    let repomd =
        std::fs::read_to_string(root.join("yum/myrepo/x86_64/repodata/repomd.xml")).unwrap();
    assert!(repomd.contains("primary"));
}

#[test]
fn cache_v2_survives_process_restart_and_skips_identical_add_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let pkg = tmp.path().join("cached_1.0-1_amd64.deb");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    write_deb(&pkg, "cached", "1.0-1", "amd64");

    arx_ok(&[
        "add",
        pkg.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    let dest = root.join("apt/pool/main/cached_1.0-1_amd64.deb");
    let cache_path = root.join(".arx-cache/v2/package-files.json");
    assert!(cache_path.exists(), "add should persist package cache v2");
    let before = std::fs::metadata(&dest).unwrap().modified().unwrap();

    // Ensure a real copy would produce a different mtime on coarse filesystems.
    std::thread::sleep(Duration::from_millis(1100));
    arx_ok(&[
        "add",
        pkg.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    let after = std::fs::metadata(&dest).unwrap().modified().unwrap();
    assert_eq!(
        before, after,
        "re-adding an unchanged package should reuse persistent cache and leave the pool file untouched"
    );

    let status = arx_output(&["cache", "--root", root.to_str().unwrap(), "status"]);
    assert!(status.status.success());
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("cache version: 2"), "{stdout}");
    assert!(stdout.contains("package entries: 1"), "{stdout}");

    arx_ok(&["cache", "--root", root.to_str().unwrap(), "clear"]);
    assert!(
        !cache_path.exists(),
        "cache clear should remove package cache"
    );

    arx_ok(&["cache", "--root", root.to_str().unwrap(), "rebuild"]);
    assert!(
        cache_path.exists(),
        "cache rebuild should recreate package cache"
    );

    arx_ok(&["cache", "--root", root.to_str().unwrap(), "clear"]);
    let tmp_cache = tmp.path().join("tmp-cache");
    let output = common::arx_command()
        .env("ARX_CACHE_DIR", &tmp_cache)
        .args([
            "cache",
            "--root",
            root.to_str().unwrap(),
            "--jobs",
            "2",
            "rebuild",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cache rebuild with ARX_CACHE_DIR failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !cache_path.exists(),
        "ARX_CACHE_DIR rebuild should not write the repo-local cache"
    );
    assert!(
        tmp_cache.exists(),
        "ARX_CACHE_DIR rebuild should write into the configured temporary cache base"
    );
}

#[test]
fn add_directory_without_packages_fails_loudly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let input = tmp.path().join("incoming");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("README.txt"), "not a package").unwrap();

    let output = arx_output(&[
        "add",
        input.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        !output.status.success(),
        "empty directory add should fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("directory contains no supported package files"),
        "error should explain empty directory package discovery:\n{stderr}"
    );
}

#[test]
fn add_rejects_deb_with_control_character_in_control_field() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    // A packaging tool that leaks a stray CR into Version produces a control
    // file `dpkg` refuses. Ingest must refuse it too, instead of advertising a
    // stanza nobody can parse.
    let bad = tmp.path().join("cr-version_1.0-1_amd64.deb");
    write_deb(&bad, "cr-version", "1.0\r-1", "amd64");

    let output = arx_output(&[
        "add",
        bad.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        !output.status.success(),
        "add must reject a control field with a stray CR\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("U+000D") && stderr.contains("Version"),
        "error should name the field and the offending byte:\n{stderr}"
    );
    assert!(
        !root
            .join("apt/pool/main/cr-version_1.0-1_amd64.deb")
            .exists(),
        "a rejected package must not be copied into the pool"
    );

    // Control: a well-formed package still lands in the pool.
    let good = tmp.path().join("clean-version_1.0-1_amd64.deb");
    write_deb(&good, "clean-version", "1.0-1", "amd64");
    arx_ok(&[
        "add",
        good.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(root
        .join("apt/pool/main/clean-version_1.0-1_amd64.deb")
        .exists());
}

#[test]
fn stale_manifest_cache_with_control_character_is_not_republished() {
    // The incremental publish cache stores a pre-rendered stanza keyed by
    // (mtime, size). A manifest written before control characters were
    // validated can therefore hold a CR-versioned stanza for a file nobody
    // modified, and reusing it would republish exactly the byte the parser now
    // rejects.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let pool_dir = root.join("apt/pool/main");
    std::fs::create_dir_all(&pool_dir).unwrap();
    let deb = pool_dir.join("cr-cache_1.0-1_amd64.deb");
    write_deb(&deb, "cr-cache", "1.0\r-1", "amd64");

    let meta = std::fs::metadata(&deb).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let size = meta.len();
    let stanza = format!(
        "Package: cr-cache\\nVersion: 1.0\\r-1\\nArchitecture: amd64\\nFilename: pool/main/cr-cache_1.0-1_amd64.deb\\nSize: {size}\\n"
    );
    std::fs::write(
        pool_dir.join(".arx-manifest.toml"),
        format!(
            "[\"cr-cache_1.0-1_amd64.deb\"]\n\
             mtime = {mtime}\n\
             size = {size}\n\
             sha256 = \"{}\"\n\
             stanza = \"{stanza}\"\n\
             package = \"cr-cache\"\n\
             version = \"1.0\\r-1\"\n\
             architecture = \"amd64\"\n",
            "0".repeat(64)
        ),
    )
    .unwrap();

    // `search` reads the same cache, and this runs before any publish rewrites
    // the manifest: it must not report the CR identity either.
    let search = arx_output(&["search", "cr-cache", "--root", root.to_str().unwrap()]);
    assert!(
        search.status.success(),
        "search must not abort on an unreadable pool file\nstderr:\n{}",
        String::from_utf8_lossy(&search.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&search.stdout).contains("cr-cache"),
        "search must not report a package the parser rejects:\n{}",
        String::from_utf8_lossy(&search.stdout)
    );

    // A strict publish must fail rather than advertise the cached stanza.
    let strict = arx_output(&[
        "publish",
        "--root",
        root.to_str().unwrap(),
        "--no-live",
        "--strict",
    ]);
    assert!(
        !strict.status.success(),
        "strict publish must fail on the cached CR stanza\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&strict.stdout),
        String::from_utf8_lossy(&strict.stderr)
    );

    // The default publish skips it; the rendered index must stay free of CR.
    let relaxed = arx_output(&["publish", "--root", root.to_str().unwrap(), "--no-live"]);
    assert!(
        relaxed.status.success(),
        "publish should skip, not abort\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&relaxed.stdout),
        String::from_utf8_lossy(&relaxed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&relaxed.stdout).contains("skipped"),
        "publish should report the skipped package:\n{}",
        String::from_utf8_lossy(&relaxed.stdout)
    );
    let packages = root.join("apt/dists/stable/main/binary-amd64/Packages");
    if let Ok(text) = std::fs::read_to_string(&packages) {
        assert!(
            !text.contains('\r'),
            "rendered Packages must not carry a carriage return:\n{text}"
        );
        assert!(
            !text.contains("cr-cache"),
            "rejected package must not be indexed:\n{text}"
        );
    }
}

#[test]
fn poisoned_stanza_cache_is_rebuilt_for_a_parseable_deb() {
    // Different shape from the test above: the .deb itself is fine, only the
    // cached stanza is poisoned. Filtering the cached *identity* is not enough
    // here, because the slow path also reuses `cached.stanza` once the file
    // parses; the whole entry has to be discarded.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let pool_dir = root.join("apt/pool/main");
    std::fs::create_dir_all(&pool_dir).unwrap();
    let deb = pool_dir.join("ok-cache_1.0-1_amd64.deb");
    write_deb(&deb, "ok-cache", "1.0-1", "amd64");

    let meta = std::fs::metadata(&deb).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let size = meta.len();
    // Identity fields are clean; only the rendered stanza carries the CR.
    let stanza = format!(
        "Package: ok-cache\\nVersion: 1.0-1\\r-1\\nArchitecture: amd64\\nFilename: pool/main/ok-cache_1.0-1_amd64.deb\\nSize: {size}\\n"
    );
    std::fs::write(
        pool_dir.join(".arx-manifest.toml"),
        format!(
            "[\"ok-cache_1.0-1_amd64.deb\"]\n\
             mtime = {mtime}\n\
             size = {size}\n\
             sha256 = \"{}\"\n\
             stanza = \"{stanza}\"\n\
             package = \"ok-cache\"\n\
             version = \"1.0-1\"\n\
             architecture = \"amd64\"\n",
            "0".repeat(64)
        ),
    )
    .unwrap();

    let publish = arx_output(&["publish", "--root", root.to_str().unwrap(), "--no-live"]);
    assert!(
        publish.status.success(),
        "publish should rebuild the stanza, not fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&publish.stdout),
        String::from_utf8_lossy(&publish.stderr)
    );

    let text = std::fs::read_to_string(root.join("apt/dists/stable/main/binary-amd64/Packages"))
        .expect("Packages index should exist");
    assert!(
        !text.contains('\r'),
        "rendered Packages must not carry the cached carriage return:\n{text}"
    );
    assert!(
        text.contains("Package: ok-cache") && text.contains("Version: 1.0-1\n"),
        "the freshly parsed identity should be indexed:\n{text}"
    );
}

#[test]
fn search_cli_filters_pool_entries_and_emits_json() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let keep = tmp.path().join("demo-agent_2.0-1_amd64.deb");
    let other = tmp.path().join("otherpkg_1.0-1_amd64.deb");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    write_deb(&keep, "demo-agent", "2.0-1", "amd64");
    write_deb(&other, "otherpkg", "1.0-1", "amd64");
    arx_ok(&[
        "add",
        keep.to_str().unwrap(),
        other.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);

    let json = arx_output(&[
        "search",
        "demo",
        "--apt",
        "--scope",
        "main",
        "--json",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        json.status.success(),
        "search json failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    let packages: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let packages = packages.as_array().expect("json array");
    assert_eq!(packages.len(), 1, "filtered search json");
    assert_eq!(packages[0]["name"], "demo-agent");

    let text = arx_output(&[
        "search",
        "--name-prefix",
        "other",
        "--version",
        "1.0-1",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        text.status.success(),
        "search text failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&text.stdout),
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("NAME      VERSION  ARCH   SCOPE  KIND"));
    assert!(stdout.contains("otherpkg  1.0-1    amd64  main   apt"));
    assert!(!stdout.contains("demo-agent"));
}

#[test]
fn search_cli_prefilters_nonmatching_pool_files_and_logs_scan_stats() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let keep = tmp.path().join("demo-agent_2.0-1_amd64.deb");

    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    write_deb(&keep, "demo-agent", "2.0-1", "amd64");
    arx_ok(&[
        "add",
        keep.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
    ]);

    let bad_rpm_dir = root.join("yum/qgnet/x86_64");
    std::fs::create_dir_all(&bad_rpm_dir).unwrap();
    std::fs::write(
        bad_rpm_dir.join("zabbix-broken-1.0-1.x86_64.rpm"),
        b"not an rpm",
    )
    .unwrap();

    let output = common::arx_command()
        .env("RUST_LOG", "debug")
        .args(["search", "demo", "--root", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "search should skip nonmatching bad rpm before metadata parsing\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("demo-agent  2.0-1    amd64  main   apt"));
    assert!(
        !stdout.contains("pool search completed"),
        "debug logs must not pollute search output:\n{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pool search completed"),
        "debug logs should identify search scan timing/counts:\n{stderr}"
    );
    assert!(
        stderr.contains("yum_files_skipped_by_hint=1"),
        "debug logs should expose skipped yum candidates:\n{stderr}"
    );
    assert!(
        !stderr.contains("\u{1b}"),
        "redirected debug logs should not include ANSI escape codes:\n{stderr}"
    );
}

#[test]
fn apt_rm_and_gc_respect_configured_pool_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&[
        "init",
        root.to_str().unwrap(),
        "--no-key",
        "--pool-dir",
        "pkgs",
    ]);

    for version in ["1.0-1", "2.0-1", "3.0-1"] {
        let pkg = tmp.path().join(format!("customapt_{version}_amd64.deb"));
        write_deb(&pkg, "customapt", version, "amd64");
        arx_ok(&[
            "add",
            pkg.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
            "--component",
            "main",
        ]);
        std::thread::sleep(Duration::from_millis(1100));
    }

    assert!(root
        .join("apt/pkgs/main/customapt_1.0-1_amd64.deb")
        .exists());
    assert!(
        !root.join("apt/pool/main").exists(),
        "custom apt pool must not fall back to apt/pool"
    );

    arx_ok(&["publish", "--apt", "--root", root.to_str().unwrap()]);
    let packages =
        std::fs::read_to_string(root.join("apt/dists/stable/main/binary-amd64/Packages")).unwrap();
    assert!(
        packages.contains("Filename: pkgs/main/customapt_1.0-1_amd64.deb"),
        "publish must reference the configured pool dir:\n{packages}"
    );
    assert!(
        !packages.contains("Filename: pool/"),
        "custom pool metadata must not fall back to pool/:\n{packages}"
    );
    assert!(root.join("apt/pkgs/main/.arx-manifest.toml").exists());

    arx_ok(&[
        "rm",
        "customapt",
        "--version",
        "1.0-1",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!root
        .join("apt/pkgs/main/customapt_1.0-1_amd64.deb")
        .exists());

    let gc_root = tmp.path().join("gc-repo");
    arx_ok(&[
        "init",
        gc_root.to_str().unwrap(),
        "--no-key",
        "--pool-dir",
        "pkgs",
    ]);
    for version in ["1.0-1", "2.0-1", "3.0-1"] {
        let pkg = tmp.path().join(format!("customgc_{version}_amd64.deb"));
        write_deb(&pkg, "customgc", version, "amd64");
        arx_ok(&[
            "add",
            pkg.to_str().unwrap(),
            "--root",
            gc_root.to_str().unwrap(),
            "--component",
            "main",
        ]);
        std::thread::sleep(Duration::from_millis(1100));
    }
    arx_ok(&["gc", "--keep", "1", "--root", gc_root.to_str().unwrap()]);
    assert!(!gc_root
        .join("apt/pkgs/main/customgc_2.0-1_amd64.deb")
        .exists());
    assert!(gc_root
        .join("apt/pkgs/main/customgc_3.0-1_amd64.deb")
        .exists());
}

#[test]
fn yum_add_promote_rm_and_gc_positive_paths_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let payload = tmp.path().join("payload.sh");
    std::fs::write(&payload, b"#!/bin/sh\necho yum\n").unwrap();
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let mut rpm_paths = Vec::new();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        let manifest = tmp.path().join(format!("yum-{version}.toml"));
        let out = tmp.path().join(format!("dist-{version}"));
        write_pack_manifest(&manifest, &payload, "yumthing", version);
        arx_ok(&[
            "pack",
            manifest.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--rpm",
        ]);
        rpm_paths.push(out.join(format!("yumthing-{version}-1.x86_64.rpm")));
    }

    arx_ok(&[
        "add",
        rpm_paths[0].to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--repo",
        "staging",
    ]);
    assert!(root
        .join("yum/staging/x86_64/yumthing-1.0.0-1.x86_64.rpm")
        .exists());

    arx_ok(&[
        "promote",
        "yumthing",
        "--from",
        "staging",
        "--to",
        "prod",
        "--yum",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(root
        .join("yum/prod/x86_64/yumthing-1.0.0-1.x86_64.rpm")
        .exists());
    assert!(!root
        .join("yum/staging/x86_64/yumthing-1.0.0-1.x86_64.rpm")
        .exists());

    arx_ok(&[
        "rm",
        "yumthing",
        "--version",
        "1.0.0",
        "--yum",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!root
        .join("yum/prod/x86_64/yumthing-1.0.0-1.x86_64.rpm")
        .exists());

    for rpm in &rpm_paths[1..] {
        arx_ok(&[
            "add",
            rpm.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
            "--repo",
            "prod",
        ]);
        std::thread::sleep(Duration::from_millis(1100));
    }
    arx_ok(&[
        "gc",
        "--keep",
        "1",
        "--yum",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!root
        .join("yum/prod/x86_64/yumthing-2.0.0-1.x86_64.rpm")
        .exists());
    assert!(root
        .join("yum/prod/x86_64/yumthing-3.0.0-1.x86_64.rpm")
        .exists());
}

#[test]
fn yum_rm_and_gc_respect_configured_base_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let payload = tmp.path().join("payload.sh");
    std::fs::write(&payload, b"#!/bin/sh\necho custom yum\n").unwrap();
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);

    let config_path = root.join("arx.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace("base_dir = \"yum\"", "base_dir = \"rpmrepos\""),
    )
    .unwrap();

    let mut rpm_paths = Vec::new();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        let manifest = tmp.path().join(format!("custom-yum-{version}.toml"));
        let out = tmp.path().join(format!("custom-dist-{version}"));
        write_pack_manifest(&manifest, &payload, "customyum", version);
        arx_ok(&[
            "pack",
            manifest.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--rpm",
        ]);
        rpm_paths.push(out.join(format!("customyum-{version}-1.x86_64.rpm")));
    }

    for rpm in &rpm_paths {
        arx_ok(&[
            "add",
            rpm.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
            "--repo",
            "custom",
        ]);
        std::thread::sleep(Duration::from_millis(1100));
    }

    assert!(root
        .join("rpmrepos/custom/x86_64/customyum-1.0.0-1.x86_64.rpm")
        .exists());
    assert!(!root.join("yum/custom/x86_64").exists());

    arx_ok(&[
        "rm",
        "customyum",
        "--version",
        "1.0.0",
        "--yum",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!root
        .join("rpmrepos/custom/x86_64/customyum-1.0.0-1.x86_64.rpm")
        .exists());

    arx_ok(&[
        "gc",
        "--keep",
        "1",
        "--yum",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(!root
        .join("rpmrepos/custom/x86_64/customyum-2.0.0-1.x86_64.rpm")
        .exists());
    assert!(root
        .join("rpmrepos/custom/x86_64/customyum-3.0.0-1.x86_64.rpm")
        .exists());
}

#[test]
fn pack_default_on_s390x_still_builds_the_archive_formats() {
    let tmp = tempfile::tempdir().unwrap();
    let payload = tmp.path().join("payload");
    std::fs::write(&payload, b"#!/bin/sh\necho s390x\n").unwrap();
    let manifest = tmp.path().join("m.toml");
    write_pack_manifest_for_arch(&manifest, &payload, "big", "1.0.0", "s390x");
    let out = tmp.path().join("dist");

    let output = arx_output(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "default pack on s390x must keep working:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let files: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for suffix in [".deb", ".rpm", ".apk", ".pkg.tar.zst"] {
        assert!(
            files.iter().any(|name| name.ends_with(suffix)),
            "missing {suffix}: {files:?}"
        );
    }
    assert!(
        !files
            .iter()
            .any(|name| name.ends_with(".nix") || name.ends_with(".scm")),
        "definitions are opt-in: {files:?}"
    );

    let output = arx_output(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--guix",
    ]);
    assert!(
        !output.status.success(),
        "an explicit --guix must fail on s390x"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no s390x"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pack_add_on_s390x_still_adds_the_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    arx_ok(&["init", root.to_str().unwrap(), "--no-key"]);
    let payload = tmp.path().join("payload");
    std::fs::write(&payload, b"#!/bin/sh\necho s390x\n").unwrap();
    let manifest = tmp.path().join("m.toml");
    write_pack_manifest_for_arch(&manifest, &payload, "big", "1.0.0", "s390x");
    let out = tmp.path().join("dist");

    let output = arx_output(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--add",
        "--root",
        root.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "--add on s390x must keep working:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        root.join("apt/pool/main/big_1.0.0_s390x.deb").exists(),
        "apt pool should receive the .deb"
    );
    assert!(
        root.join("yum/myrepo/s390x/big-1.0.0-1.s390x.rpm").exists(),
        "yum pool should receive the .rpm"
    );
    assert!(
        !root
            .join("apt/pool/main")
            .read_dir()
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".scm")),
        "no Guix definition should be added to a repository"
    );
}

#[test]
fn pack_default_accepts_destinations_that_only_collide_after_out_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let payload = tmp.path().join("payload");
    std::fs::write(&payload, b"#!/bin/sh\necho collide\n").unwrap();
    let manifest = tmp.path().join("m.toml");
    std::fs::write(
        &manifest,
        format!(
            "name = \"collide\"\n\
             version = \"1.0.0\"\n\
             arch = \"amd64\"\n\
             maintainer = \"T <t@localhost>\"\n\
             description = \"collide\"\n\
             license = \"MIT\"\n\
             [[files]]\n\
             source = \"{}\"\n\
             dest = \"/usr/bin/tool\"\n\
             mode = \"0755\"\n\
             [[files]]\n\
             source = \"{}\"\n\
             dest = \"/bin/tool\"\n\
             mode = \"0755\"\n",
            payload.display(),
            payload.display()
        ),
    )
    .unwrap();
    let out = tmp.path().join("dist");

    let output = arx_output(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "the archives accept both paths:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let files: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for suffix in [".deb", ".rpm"] {
        assert!(files.iter().any(|name| name.ends_with(suffix)), "{files:?}");
    }

    let output = arx_output(&[
        "pack",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--nix",
    ]);
    assert!(
        !output.status.success(),
        "the $out mapping collapses both destinations"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("collapse onto the same path"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

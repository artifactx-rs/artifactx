//! End-to-end coverage for the `arx dep` source workflow.

use std::{io::Write, path::Path, process::Command};
mod common;

fn run(args: &[&str]) -> std::process::Output {
    let output = common::arx_command().args(args).output().unwrap();
    assert!(
        output.status.success(),
        "arx {args:?} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn analyzes_zip_archive_as_json() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("project.zip");
    let file = std::fs::File::create(&archive).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file(
        "project/Cargo.toml",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"[package]\nname='zip-demo'\nversion='0.1.0'\n")
        .unwrap();
    zip.finish().unwrap();

    let result = run(&["dep", "analyze", archive.to_str().unwrap(), "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["system"], "Cargo");
    assert_eq!(report["name"], "zip-demo");
}

#[test]
fn analyzes_git_repo_and_writes_recipe_then_plans_and_dry_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname='git-demo'\nversion='0.1.0'\n",
    )
    .unwrap();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["add", "Cargo.toml"]);
    git(&repo, &["commit", "-m", "fixture"]);

    let recipe = tmp.path().join("arx-dep.toml");
    run(&[
        "dep",
        "analyze",
        repo.to_str().unwrap(),
        "--write",
        recipe.to_str().unwrap(),
    ]);
    assert!(std::fs::read_to_string(&recipe).unwrap().contains("path ="));
    let plan = run(&["dep", "plan", recipe.to_str().unwrap(), "--json"]);
    let plan: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["analysis"]["system"], "Cargo");
    assert_eq!(plan["analysis"]["name"], "git-demo");
    run(&["dep", "build", recipe.to_str().unwrap(), "--dry-run"]);
}

#[test]
fn host_build_stages_a_real_output_file() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("Makefile"), "all:\n\tsh build.sh\n").unwrap();
    std::fs::write(
        project.join("build.sh"),
        "mkdir -p out\nprintf 'built\\n' > out/tool\n",
    )
    .unwrap();
    std::fs::write(
        project.join("arx-dep.toml"),
        "[build]\necosystem='make'\ncommands=['make']\noutputs=['out/tool']\n",
    )
    .unwrap();
    let out = tmp.path().join("out");
    run(&[
        "dep",
        "build",
        project.to_str().unwrap(),
        "--runner",
        "host",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(out.join("tool")).unwrap(), b"built\n");
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

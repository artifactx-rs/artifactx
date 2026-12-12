<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="res/logo-dark.svg">
    <img src="res/logo.svg" alt="ArtifactX logo" width="680">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/artifactx-rs/artifactx/actions/workflows/ci.yml"><img src="https://github.com/artifactx-rs/artifactx/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/artifactx-rs/artifactx/actions/workflows/release.yml"><img src="https://github.com/artifactx-rs/artifactx/actions/workflows/release.yml/badge.svg" alt="Release"></a>
  <a href="https://github.com/artifactx-rs/artifactx/releases/latest"><img src="https://img.shields.io/github/v/release/artifactx-rs/artifactx" alt="Latest release"></a>
  <a href="https://crates.io/crates/artifactx"><img src="https://img.shields.io/crates/v/artifactx.svg" alt="crates.io"></a>
</p>

<h3 align="center">Build Once. Package Once. Publish Everywhere.</h3>

<p align="center">
  Build source with <code>arx dep</code>, package it with <code>arx pack</code>, sign and publish repository metadata with <code>arx publish</code>, then serve apt/dnf, a REST API, and the optional <code>/ui</code> console with <code>arx serve</code> — one static Rust binary instead of Nexus + aptly + nfpm + signing scripts.
</p>

## Quickstart (30 seconds)

Install `arx` with `cargo install artifactx` or download a static binary from
[GitHub Releases](https://github.com/artifactx-rs/artifactx/releases/latest). Then create and serve a repository:

> **Version note:** `arx dep build` requires v0.4.0 or newer. On v0.3.8, skip that command and use `arx add` with existing `.deb` or `.rpm` packages.

```bash
# 1. Create a repository and signing key
arx init ./repo

# 2. Build source into packages, or add packages you already have
arx dep build ./myapp --out ./dist --pack --format deb,rpm
arx add ./dist --root ./repo
# Existing .deb/.rpm files can go straight to `arx add`

# 3. Sign and publish apt/yum metadata
arx publish --root ./repo

# 4. Serve locally; with `--features console`, open http://127.0.0.1:8080/ui
arx serve --root ./repo
```

The embedded `/ui` console is optional; build or install with `--features console` to include it.

For package files you already have, skip `arx dep build` and point `arx add` at their directory. For source builds, `arx dep` detects six ecosystem families—Rust/Cargo, Go, Node/TypeScript, Python, C/C++, and JVM (Maven/Gradle)—and builds in a container by default.

<details>
<summary>Client setup (apt / dnf)</summary>

`arx serve` binds to `127.0.0.1:8080` by default. For apt, trust the repository key and add its source:

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL http://127.0.0.1:8080/keys/public.asc \
  | sudo tee /etc/apt/keyrings/arx.asc >/dev/null

echo 'deb [signed-by=/etc/apt/keyrings/arx.asc] http://127.0.0.1:8080/apt stable main' \
  | sudo tee /etc/apt/sources.list.d/arx.list >/dev/null

sudo apt-get update
sudo apt-get install myapp
```

For dnf/yum, create `/etc/yum.repos.d/arx.repo`:

```ini
[arx]
name=ArtifactX
baseurl=http://127.0.0.1:8080/yum/myrepo/$basearch
enabled=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=http://127.0.0.1:8080/keys/public.asc
```

```bash
sudo dnf install myapp
```

To serve other machines, configure `--addr 0.0.0.0:8080` for a LAN trial or put a TLS terminator in front. See [Install clients](docs/how-to/install-clients.md) and [Secure `arx serve` behind a proxy](docs/how-to/secure-serve-behind-proxy.md).

</details>

## Pick your entry point

| What you have / need | Command | What it does |
| --- | --- | --- |
| Source in one of 6 ecosystem families | `arx dep build` | Static analysis and container source build for Rust/Cargo, Go, Node/TypeScript, Python, C/C++, and JVM (Maven/Gradle). |
| A built payload or package manifest | `arx pack` | Build `.deb`, `.rpm`, `.apk`, `.pkg.tar.zst`; optionally generate Nix or Guix definitions. |
| An existing apt/yum repository | `arx import` | Migrate selected packages and republish metadata under your key. |
| Existing `.deb` / `.rpm` files or a CI drop | `arx add` / `arx publish-dir` | Add package files, or ingest a directory with no-op detection and optional cutover. |
| Packages ready for clients | `arx publish` | Generate and sign apt/yum metadata; optionally export and switch live symlinks. |
| A repository to expose | `arx serve` | Serve apt/dnf, REST API, optional `/ui` console (`--features console`), and `/metrics` from one process. |

## How it works

<p align="center">
  <img src="res/readme-architecture.svg" alt="Source builds and existing packages flow through arx into signed repository metadata and static files">
</p>

`arx dep` builds source into staged outputs. `arx pack` turns payloads into native package formats. `arx add` and `arx import` place packages in the repository pool. `arx publish` writes and signs apt/yum metadata, and `arx serve` exposes it over HTTP. The same repository can also be hosted as static files on GitHub Pages, S3, nginx, or another web server.

### Core features

- **Source to package:** container-based `arx dep` detection and builds across six ecosystem families; `arx pack` produces native packages and Nix/Guix definitions.
- **Signed repository metadata:** apt `InRelease` / `Release.gpg` and yum `repomd.xml.asc` use your repository key.
- **Static or live hosting:** serve apt/dnf, REST API, optional `/ui` (`--features console`), and Prometheus `/metrics`, or publish the generated files to static hosting.
- **Safe operations:** staged publish, atomic live cutover, history, rollback, version-aware retention, and bounded imports.
- **One inspectable repository:** ordinary files and directories, no database or always-on daemon required.

<details>
<summary>Full command reference</summary>

| Command | Purpose |
| --- | --- |
| `arx init` | Create repository layout, config, and signing key. |
| `arx dep analyze` / `plan` / `build` | Analyze source, inspect a build plan, or build into staged outputs. |
| `arx pack` | Build `.deb`, `.rpm`, `.apk`, `.pkg.tar.zst`, or Nix/Guix definitions from a manifest or Cargo project. |
| `arx import` | Migrate selected packages from an apt/yum repository. |
| `arx add` | Add package files or directories to the repository pool. |
| `arx publish` | Generate and sign apt/yum metadata, optionally export and cut over live paths. |
| `arx publish-dir` | Ingest package drops, publish, and optionally switch live symlinks. |
| `arx serve` | Serve packages, REST API, optional `/ui` (`--features console`), and `/metrics`. |
| `arx push` | Upload packages to a remote `arx serve`. |
| `arx promote` | Move packages between staging/production components or repositories. |
| `arx rm` / `arx gc` | Yank packages or prune old versions with version-aware retention. |
| `arx rollback` / `arx history` | Restore or inspect retained published states. |
| `arx watch` | Watch a directory and add/publish new packages. |
| `arx key` | Generate, import, rotate, revoke, or export signing keys. |

</details>

<details>
<summary>Signing, expiry, and repository layout</summary>

ArtifactX signs repository metadata, not individual package payloads:

| Ecosystem | What clients verify |
| --- | --- |
| apt | `InRelease` / `Release.gpg` |
| yum / dnf | `repomd.xml.asc` |

Use a generated local key for development, encrypt a production key with a passphrase file, or import an armored key you already control. CI can provide `ARX_KEY_PASSPHRASE` instead. See [Use custom signing keys](docs/how-to/use-custom-signing-keys.md).

New apt repositories default to a seven-day signed `Valid-Until`; publishing refreshes the window. Set `valid_days = 0` to omit it.

```text
repo/
  arx.toml
  keys/private.asc, public.asc
  apt/pool/<component>/
  apt/dists/<dist>/
  yum/<repo>/<arch>/repodata/
```

Back up the repository directory with `tar`. If generated metadata is lost, run `arx publish` again.

</details>

<details>
<summary>Install, deploy, and operate</summary>

| Method / task | Guide |
| --- | --- |
| Install from Cargo, static binary, Nix, or Docker | [Install `arx`](crates/arx/README.md) |
| Run as a systemd service | [Systemd guide](docs/how-to/run-as-systemd-service.md) |
| Docker Compose deployment | [Docker Compose guide](docs/how-to/run-with-docker-compose.md) |
| Publish a static repo with GitHub Pages | [GitHub Pages guide](docs/how-to/publish-with-github-pages.md) |
| Push packages from CI | [CI push guide](docs/how-to/push-from-ci.md) |
| Secure `arx serve` with TLS / reverse proxy | [Proxy guide](docs/how-to/secure-serve-behind-proxy.md) |
| Backup, restore, rollback | [Operations guide](docs/OPERATIONS.md) |
| Configure apt/dnf clients | [Client setup](docs/how-to/install-clients.md) |
| Use the browser console | [Console guide](docs/how-to/use-the-console.md) |

</details>

## Project links

- [Documentation](docs/README.md) · [CLI reference](docs/reference/cli.md) · [HTTP API](docs/reference/http-api.md) · [Configuration](docs/reference/config.md)
- [Roadmap](ROADMAP.md) · [Competitive analysis](COMPETITORS.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [AI contributor rules](AI_RULES.md) · [Governance](GOVERNANCE.md) · [ADR index](docs/adr/README.md)
- **License:** GPL-2.0-or-later for the CLI; libraries are MIT OR Apache-2.0.

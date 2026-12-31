# CLI reference

This reference summarizes the `arx` command surface. Use `arx <command> --help`
for the authoritative option list in your installed version.

## Global options

```text
--log-format <text|json>  Log output format. Default: text
-h, --help                Print help
-V, --version             Print version
```

## Commands

| Command | Purpose |
| --- | --- |
| `arx init [PATH]` | Scaffold a repository with `arx.toml`, directories, and signing key. |
| `arx key` | Generate, import, rotate, revoke, or export signing keys. |
| `arx add <PACKAGES|DIRS>...` | Add `.deb` and `.rpm` package files, or discover them recursively from directories, into the repository pool. |
| `arx publish` | Generate and sign apt/yum repository metadata; optionally export and cut over live public symlinks. |
| `arx publish-dir <DIR>` | Ingest a package drop directory, no-op unchanged inputs, publish, and optionally switch live symlinks. |
| `arx rollback [TARGET]` | Roll a target back to a retained published state. |
| `arx history [TARGET]` | List retained published states. |
| `arx pack [MANIFEST]` | Build `.deb`, `.rpm`, `.apk`, or Arch `.pkg.tar.zst` packages, or Nix/Guix package definitions, from a manifest. |
| `arx push --url <URL> <PACKAGES>...` | Upload packages to a running `arx serve` and publish remotely. |
| `arx rm <NAME>` | Remove packages from the pool, then publish. |
| `arx search [QUERY]` | Search local apt/yum pool entries before GC, remove, promote, or cutover. |
| `arx import <URL>` | Import packages from an existing apt/yum repo. |
| `arx gc [NAME]` | Prune old package versions from the pool, optionally scoped to one package name, then publish. |
| `arx promote --from <FROM> --to <TO> <NAME>` | Promote packages between apt components or yum repos. |
| `arx serve` | Serve the repository tree and API over HTTP. |
| `arx daemonize` | Install/update a systemd `arx serve` unit and generate a write token. |
| `arx mirror <URL>` | Mirror an upstream apt/yum repository. |
| `arx storage push` | Upload apt pool files and yum RPMs to the configured S3 bucket. |
| `arx watch [DIR]` | Watch a directory for new packages and auto-publish. |
| `arx compose` | Generate `docker-compose.yml` and `Dockerfile`. |
| `arx export` | Export published repos into legacy-compatible public layouts. |

## Object storage

With `[storage] backend = "s3"`, `arx storage push` uploads apt pool files and
yum RPMs (never `repodata/`) under their repository-relative keys:

```sh
export ARX_S3_ACCESS_KEY_ID=...
export ARX_S3_SECRET_ACCESS_KEY=...
arx storage push --root ./repo --dry-run   # list object keys
arx storage push --root ./repo             # upload
```

Uploads are idempotent; rerun after `arx publish` to refresh the bucket. The
filesystem pool remains the publish input. `arx serve` answers those blob paths
with a presigned `302` when the same `[storage]` block is configured. See
[Serve package blobs from object storage](../how-to/serve-from-object-storage.md).

## Common command chains

Create, add, publish, serve:

```sh
arx init ./repo
arx add dist --root ./repo
arx publish --root ./repo
arx serve --root ./repo
```

`arx add` also accepts directories. Directory inputs are traversed recursively
without following symlinked directories; discovered `.deb` and `.rpm` files are
sorted before processing so output and partial failures are deterministic.
Unrelated files are ignored, and a directory with no supported package files
fails loudly:

```sh
arx add ./dist --root ./repo
arx add ./dist ./more-packages --root ./repo
```

Import, publish, serve:

```sh
arx init ./repo
arx import https://packages.example.com --apt --dist stable --component main --limit 20 --publish --root ./repo
arx serve --root ./repo
```

Build packages and add them:

```sh
arx pack ./Cargo.toml --out dist
arx add dist --root ./repo
arx publish --root ./repo
```

`arx pack` manifests support explicit `[[files]]` entries and recursive `[[dirs]]`
entries for payload trees. Directory entries are expanded deterministically and
reject symlinks, special files, and duplicate destinations.

Configuration files can be marked with `config = true` on a `[[files]]` entry,
or by listing absolute installed paths in top-level `config_files` when a file
comes from `[[dirs]]`. Listed paths must match installed regular files. The
marker writes Debian `conffiles` and RPM `%config(noreplace)` metadata; APK
builds accept the marker but keep the file as ordinary payload until
Alpine-specific backup semantics are added; Arch builds write `backup` entries
in `.PKGINFO`.

By default `arx pack` emits the four archive formats. Use `--deb`, `--rpm`,
`--apk`, or `--arch-pkg` to restrict that set; `--nix` and `--guix` are opt-in
additions that render package definitions.

For the complete package-build behavior and limits, see [Pack reference](pack.md).

For Rust crates, omitting `MANIFEST` reads `./Cargo.toml`; passing a path named
`Cargo.toml` derives package identity from `[package]` and packaging details from
`[package.metadata.arx]`. It also bridges useful metadata from
`[package.metadata.deb]`, `[package.metadata.generate-rpm]`, and legacy
`[package.metadata.rpm]`; the ArtifactX table wins when both are present. `pack`
never runs `cargo build`: build first, then point `pack` at the same Cargo output
layout if you used non-default settings:

```sh
cargo build --release --target x86_64-unknown-linux-gnu --target-dir build/target
arx pack Cargo.toml --target x86_64-unknown-linux-gnu --target-dir build/target --out dist
```

Cargo binary lookup defaults to the selected crate or workspace `target/`
directory, profile `release`, and the package name unless a single
`[[bin]].name` is present. Multiple binaries require explicit
`[package.metadata.arx]` `files`. Use `--profile <NAME>` for custom profiles;
`--profile dev` maps to Cargo's `target/debug` output directory. Use `--arch`
to override the package architecture for that invocation; this supersedes any
`arch` field in the manifest and covers both Cargo.toml and standalone inputs.

Compat metadata is read directly by ArtifactX. No external `cargo-deb`,
`cargo-generate-rpm`, `cargo-rpm`, `rpmbuild`, or `dpkg-deb` invocation is
required. Compat `target/release/...` asset sources are resolved through the
selected Cargo output layout; cargo-deb `$auto` dependencies are skipped rather
than guessed from the host system. cargo-deb `conf-files` and RPM-style
`config = true` asset markers are normalized into the same manifest-level config
marker before package rendering.

`pack` uses deterministic timestamps. `--source-date <EPOCH>` wins for that
invocation; otherwise `SOURCE_DATE_EPOCH` is honored; otherwise epoch `0` is
used.

Keep the two directory features separate: `arx add <DIR>` and `arx publish-dir`
ingest directories that already contain built `.deb` or `.rpm` packages
(ADR-0019), while `arx pack` `[[dirs]]` installs a directory tree inside a newly
built package payload (ADR-0018).

Operate a production package drop directory:

```sh
arx publish-dir /opt/packages \
  --root /data/arx/prod \
  --apt-live /srv/deb \
  --yum-flat-live /srv/repo \
  --staging-dir /data/arx/public-builds \
  --repo qgnet
```

`publish-dir` records source package fingerprints under `.arx-cache/` and turns
unchanged runs into fast no-ops. External mirror fan-out is opt-in:

```sh
arx publish-dir /opt/packages --root /data/arx/prod --sync-cmd 'systemctl start --no-block sync-srv'
```

Inspect before mutating:

```sh
arx search demo --root ./repo
arx search --name-prefix demo --apt --json --root ./repo
arx search --scope myrepo --arch x86_64 --yum --root ./repo
```

Serve and push:

```sh
ARX_SERVE_TOKEN='change-me' arx serve --root ./repo
arx push --url http://127.0.0.1:8080 --token 'change-me' dist/myapp.deb
```

## Key options by command

### `arx init`

- `--no-key`: create config and directories without generating a key.
- `--key-dir <DIR>`: place generated keys under a custom repo-relative directory.
- `--pool-dir <DIR>`: choose the apt pool subdirectory name.
- `--apt-base-dir <DIR>`: repo-relative apt base directory (default `apt`, e.g. `public/apt`).
- `--yum-base-dir <DIR>`: repo-relative yum base directory (default `yum`, e.g. `public/yum`).
- `--passphrase-file <FILE>`: encrypt generated key with the file contents.

### `arx key`

Subcommands:

- `generate`
- `rotate`
- `revoke`
- `import <PRIVATE_KEY>`
- `export`

`--passphrase-file` encrypts generated keys or unlocks imported encrypted keys.
If omitted, ArtifactX falls back to `ARX_KEY_PASSPHRASE`.

### `arx publish`

- `--apt`: publish only apt metadata.
- `--yum`: publish only yum metadata.
- `--dist <DIST>`: publish apt metadata for `dists/<DIST>` instead of `[apt].dist`, without editing `arx.toml`. The published `Release` advertises `Suite: <DIST>` and `Codename: <DIST>` so clients pointed at `<DIST>` do not see a conflicting distribution; `Origin`, `Label`, and `Description` keep their configured values. Rejected together with `--yum` alone, because it only affects apt.
- `--full`: rebuild all metadata from scratch.
- `--strict`: fail if packages are skipped.
- `--apt-live <PATH>`: after publishing apt metadata, export the apt public layout and switch this live symlink. Defaults to [`[publish].apt_live`](config.md#publish).
- `--yum-flat-live <PATH>`: after publishing yum metadata, export a flat yum layout and switch this live symlink. Defaults to [`[publish].yum_flat_live`](config.md#publish).
- `--no-live`: ignore configured live targets for this run and only rebuild metadata under `--root`. Rejected together with `--apt-live` / `--yum-flat-live`.
- `--staging-dir <DIR>`: parent directory for versioned cutover exports when live paths are set. Defaults to `[publish].staging_dir` only when the live targets themselves come from config; a live path named on the command line stages beside itself unless this flag is set.
- `--keep-cutovers <N>`: after a successful live switch, keep `N` old unreferenced cutover export directories. Current live and `<live>.previous` targets are always retained. Defaults to `[publish].keep_cutovers`, else `2`.
- `--repo <REPO>`: publish only `<yum-base>/<REPO>` instead of every yum repo directory, and select the repo exported by `--yum-flat-live`. Fails when the directory does not exist.
- `--arch <ARCH>`: limit the `--yum-flat-live` export to these architectures.
- `--dry-run`: publish, export, and validate staged live layouts without switching symlinks.
- `--require-signed-rpms`: fail live yum cutover if any staged RPM payload is unsigned.
- `--passphrase-file <FILE>`: unlock encrypted signing key.

Publishing several suites from one pool is a repeat of the same command:

```sh
arx publish --apt --dist trixie --root ./repo
arx publish --apt --dist noble --root ./repo
```

Configured `pre_publish` hooks run before metadata changes, and `post_publish`
hooks run after a successful publish. See
[`[hooks]`](config.md#hooks) for command shape and environment variables.

APT publishes also generate `Contents-<arch>` and `Contents-<arch>.gz` indices
so `apt-file`-style clients can search installed file paths. These files are
listed in `Release` and get by-hash copies like `Packages`.

For production public roots that are symlinks, put the paths in `arx.toml` once:

```toml
[publish]
apt_live = "/srv/deb"
yum_flat_live = "/srv/repo"
```

```sh
arx publish --root /data/arx/prod
```

This uses the same preflight and atomic symlink switching as `arx cutover`, and
prints the resolved live targets before touching anything. Naming a live path on
the command line takes over the whole live set instead of merging with config, so
`--apt-live` alone never also switches a configured `yum_flat_live`, and the
export stages beside the command-line live path rather than in the configured
`staging_dir`. Passing the paths explicitly still works and overrides config:

```sh
arx publish --root ./repo \
  --apt-live ./public/deb \
  --yum-flat-live ./public/repo \
  --staging-dir ./public/.arx-cutovers
```

### `arx publish-dir`

`publish-dir` is the operational wrapper for package drop directories. It scans
a directory for `.deb` and `.rpm` files, adds them to the pool, publishes
metadata, optionally exports live public layouts, and stores source-directory
state so unchanged runs can exit quickly.

- `<DIR>`: package drop directory. Direct children are scanned by default.
- `--recursive`: discover packages recursively below `<DIR>`.
- `--root <DIR>`: ArtifactX repository root.
- `--dist <DIST>`: apt distribution for `.deb` packages and the published
  `Release` `Suite`/`Codename`. Defaults to `[apt].dist`; apt-only. It applies
  the same Release identity as `arx publish --dist`, so clients pointed at
  `dists/<DIST>` do not see a conflicting distribution. No-op state is tracked
  per distribution, so one drop directory can feed several suites.
- `--component <COMPONENT>` / `--repo <REPO>`: destination apt component or yum repo.
- `--state-file <FILE>`: override the no-op state file. Defaults to
  `.arx-cache/v2/publish-dir/<DIST>/state.json` in the repository root.
- `--force`: publish even when the source directory state is unchanged.
- `--full`: rebuild metadata from scratch.
- `--apt` / `--yum`: limit the publish to one format.
- `--apt-live <PATH>` / `--yum-flat-live <PATH>` / `--staging-dir <DIR>`: use the same preflighted live symlink cutover as `arx publish`. Default to the matching [`[publish]`](config.md#publish) keys.
- `--no-live`: ignore configured live targets for this run and only ingest plus publish under `--root`.
- `--keep-cutovers <N>`: after a successful live switch, keep `N` old unreferenced cutover export directories. Current live and `<live>.previous` targets are always retained. Defaults to `[publish].keep_cutovers`, else `2`.
- `--dry-run`: validate staged output without switching live symlinks or updating `publish-dir` state.
- `--require-signed-rpms`: fail live yum cutover if any staged RPM payload is unsigned.
- `--sign-rpms`: sign unsigned source RPM payloads with the system `rpm --addsign` backend before ingest. ArtifactX skips already-signed RPMs and verifies each payload is signed.
- `--rpm-sign-cmd <COMMAND>`: optional custom signer for environments that do not use the default RPM signing backend.
- `--sync-cmd <COMMAND>`: optional shell command to run after a successful non-no-op publish. ArtifactX does not enable sync by default.
- `--passphrase-file <FILE>`: unlock encrypted signing key.

Use `--sign-rpms` when your drop directory receives unsigned RPM payloads and
clients require `gpgcheck=1`:

```sh
arx publish-dir /opt/packages --root /data/arx/prod \
  --sign-rpms \
  --require-signed-rpms
```

`--sign-rpms` uses the system RPM signing backend (`rpm --addsign`) and relies on
the operator's normal RPM/GPG key configuration. Use `--rpm-sign-cmd` only for a
custom signer; it receives `ARX_ROOT`, `ARX_SOURCE_DIR`, `ARX_RPM_PATH`, and
`ARX_PACKAGE_PATH`. Both signers are skipped for RPMs that are already signed.

Use `--sync-cmd` only for site-specific fan-out such as rsync, CDN upload, or
`systemctl start --no-block sync-srv`. The command receives `ARX_ROOT`,
`ARX_SOURCE_DIR`, and `ARX_PACKAGE_COUNT`. It is skipped for no-op runs.

### `arx import`

- `--apt` or `--yum`: choose upstream repo format.
- `--dist <DIST>`: apt distribution.
- `--component <COMPONENT>`: apt component or yum repo name.
- `--arch <ARCH>`: apt architecture filter. Default: `amd64`.
- `--limit <N>`: import only the first N packages.
- `--match-name <PREFIX>`: import packages whose names match the prefix.
- `--strict`: fail a yum import if any upstream metadata entry is missing, corrupt, cannot be downloaded, or fails RPM signing. Use this for production cutover gates; omit it for best-effort migrations.
- `--resign-rpms`: with `--yum`, run `rpmsign --resign` on each imported RPM after upstream size/checksum checks.

This option uses the system-configured RPM signing identity, not `keys/private.asc`,
which signs repository metadata. `rpmsign --resign` replaces signatures inside
the downloaded RPM. Existing destination paths are refused to protect active
and rollback metadata; use a new yum component or repository. Without `--strict`,
signer or destination conflicts are warned and skipped.

Yum import decompresses primary metadata in gzip (`.gz`), xz (`.xz`), bzip2
(`.bz2`), and zstd (`.zst`) formats.

For apt imports, ArtifactX reads upstream `dists/<dist>/Release` when available and preserves `Origin`, `Label`, `Suite`, and `Codename` in `arx.toml`; subsequent `publish` keeps those identity fields unless you deliberately edit `[apt.release]`.

### `arx search`

- `[QUERY]`: optional substring match against package names.
- `--name-prefix <PREFIX>`: match package names starting with a prefix.
- `--version <VERSION>`: match an exact package version.
- `--arch <ARCH>`: match an exact architecture.
- `--scope <SCOPE>`: match an apt component or yum repo name.
- `--apt` / `--yum`: restrict to one pool; omitting both scans both.
- `--json`: emit a JSON array of `PackageInfo` objects for scripts.

### `arx gc`

- `[NAME]`: optionally prune only this package name.
- `--name-prefix <PREFIX>`: prune only packages whose names start with this prefix.
- `--keep <N>`: keep this many newest versions per package/scope/arch.
- `--keep-within <DAYS>`: also keep packages newer than this many days.
- `--grace <DAYS>`: defer pruning packages younger than this grace period.
- `--dry-run`: report what would be pruned without deleting.
- `--ignore-rollback-states`: allow pruning files referenced by retained rollback
  states. By default, ArtifactX keeps rollback-referenced files so old states do
  not 404. Use this only after deciding those rollback states may become invalid.
- `--apt` / `--yum`: restrict to one pool; omitting both scans both.

For an operator recipe, see [Prune old packages with GC](../how-to/prune-and-gc.md).

### `arx serve`

- `--root <ROOT>`: canonical ArtifactX repository root and write API state.
  Default: `.`. Static fallback serves this root, so canonical paths such as
  `/apt/...` and `/yum/<repo>/<arch>/...` remain available.
- `--apt-live <DIR>`: also serve an exported apt public layout at `/deb/*`.
  This is for legacy client URLs like `deb https://host/deb stable main` while
  writes still publish into `--root`.
- `--yum-flat-live <DIR>`: also serve an exported flat yum layout at `/repo/*`.
  This is for legacy client URLs like `baseurl=https://host/repo` while writes
  still publish into `--root`.
- `--addr <ADDR>`: listen address. Default comes from `[server].addr`, normally
  `127.0.0.1:8080`.

`[publish]` does not configure these mounts. It only drives the write-side live
cutover in `publish`, `cutover`, and `publish-dir`, because a serve mount is a
read-only view rather than a switch target. Pass `--apt-live` /
`--yum-flat-live` here explicitly and keep them in step with `[publish]`, or the
repository will publish to paths the server never mounts.

`arx serve` exposes static apt/yum repository files, optional legacy `/deb` and
`/repo` live mounts, `/metrics`, `/api/v1/...` JSON APIs, `/api/openapi.yaml`,
and `/api/docs` Swagger UI.

Example production-shaped service behind a reverse proxy:

```sh
arx serve --root /data/arx/prod --apt-live /srv/deb --yum-flat-live /srv/repo
```

### `arx daemonize`

- `--root <ROOT>`: repository root served by systemd. Default:
  `/var/lib/arx/repo`.
- `--addr <ADDR>`: listen address written into the unit. Default:
  `127.0.0.1:8080`.
- `--apt-live <DIR>`: add `--apt-live` to the generated `ExecStart` and grant
  the unit read-only access to that directory.
- `--yum-flat-live <DIR>`: add `--yum-flat-live` to the generated `ExecStart`
  and grant the unit read-only access to that directory.
- `--unit <NAME>`: systemd unit name. Default: `arx`.
- `--env-file <PATH>`: environment file for generated `ARX_SERVE_TOKEN`.
  Default: `/etc/arx/arx.env`.
- `--reuse-token`: keep an existing `ARX_SERVE_TOKEN` when present.
- `--enable`: run `systemctl enable`.
- `--start`: run `systemctl restart`; implies enable behavior.
- `--dry-run`: print files/actions without writing or calling systemd.

`[publish]` is not read here either. The generated `ExecStart` contains exactly
the `--apt-live` / `--yum-flat-live` values passed to `daemonize`, so pass the
same paths configured in `[publish]` to avoid a unit that serves stale mounts.

`arx daemonize` writes a hardened `arx serve` unit, creates a random 32-byte
bearer token for write API access, stores it in a mode `0600` env file, verifies
the unit with `systemd-analyze verify`, and reloads systemd.

### `arx cutover`

Publishes selected metadata, exports fresh legacy-compatible layouts, validates
them, then switches live symlink pointers. Live paths must be absent or symlinks;
ordinary directories are refused so one-time migrations stay explicit.

- `--apt-live <PATH>`: live apt path to switch to the staged `deb` export. Defaults to [`[publish].apt_live`](config.md#publish).
- `--yum-flat-live <PATH>`: live flat yum path to switch to the staged `repo` export. Defaults to [`[publish].yum_flat_live`](config.md#publish).
- `--staging-dir <DIR>`: parent directory for versioned cutover exports. Cleanup knows only the live paths of this run and links next to them, so live paths in different directories need separate staging directories. Defaults to `[publish].staging_dir`, else near the first live path.
- `--keep-cutovers <N>`: after a successful live switch, keep `N` old unreferenced cutover export directories. Current live and `<live>.previous` targets are always retained. Defaults to `[publish].keep_cutovers`, else `2`.
- `--repo <REPO>`: yum repo name to export. Defaults to `[yum].repo`.
- `--arch <ARCH>`: limit yum export to one or more architectures.
- `--dry-run`: publish/export/preflight but do not switch live pointers.
- `--no-publish`: cut over currently published metadata.
- `--require-signed-rpms`: fail if any staged RPM payload is unsigned. This is separate from signed yum repository metadata (`repomd.xml.asc`).
- `--passphrase-file <FILE>`: unlock encrypted signing key.

When the packages or indexes changed, a cutover leaves `<live>.previous` pointing to
the previous live target for rollback. When only dates or signatures are newer, the
live path is switched but `<live>.previous` stays on the last different version. That
version can be past its apt `Valid-Until`, so publish again after a rollback. When
nothing changed, both stay and the staged export is removed after the `post_export`
hook, so a hook must not use the staged path in the background. Retention cleanup never removes the current
live target or that rollback target; set `--keep-cutovers 0` to keep only those
protected exports.

### `arx export`

- `--apt-out <DIR>`: write a fresh apt public tree containing `dists/` and the configured pool directory.
- `--yum-flat-out <DIR>`: write a fresh flat yum public tree containing `*.rpm` and `repodata/`.
- `--repo <REPO>`: yum repo to flatten. Defaults to `[yum].repo`.
- `--arch <ARCH>`: repeatable yum arch filter. Defaults to all arch directories.
- `--passphrase-file <FILE>`: unlock an encrypted signing key when rebuilding exported yum metadata.

The flat yum export intentionally writes gzip metadata (`*.xml.gz`) for CentOS 7 compatibility; it must not be changed to xz-only for production cutovers. Export paths must be fresh versioned directories so operators can atomically switch symlinks and roll back.

### `arx compose`

- `--root <ROOT>`: repository root mounted into the container.
- `--out <DIR>`: output directory for generated files.
- `--addr <ADDR>`: host-side published port source. Default: `0.0.0.0:8080`.

### `arx dep`

Build a source project and optionally package its staged outputs. The source may
be a local directory, Git URL, supported source archive, or an existing TOML
recipe. Analysis and planning do not publish to a repository.

```sh
arx dep analyze ./project --json
arx dep plan ./project --system cargo
arx dep build ./project --dry-run
arx dep build ./project --runner host --out dist/build --pack --format deb,rpm
```

- `analyze <SOURCE>` reports the detected build system and metadata. Common
  options: `--rev`, `--subdir`, `--system`, `--json`, and `--write <PATH>` to
  save a starter recipe.
- `plan <SOURCE>` resolves the recipe and build plan. It accepts `--rev`,
  `--subdir`, `--system`, `--image`, `--json`, and `--write <PATH>`.
- `build <SOURCE>` executes the plan. `--runner container|host` defaults to
  `container`; `--runtime auto|docker|podman` defaults to `auto` and applies to
  container builds. `--image` overrides the detected build image, `--out <DIR>`
  defaults to `dist/build`, and `--dry-run` prints the execution command/script
  without running it. Use `--pack` to package staged outputs; repeat `--format`
  or pass a comma-separated list of `deb`, `rpm`, `apk`, `arch-pkg`, `nix`, and
  `guix` (default `deb`).
- Container mode runs configured build commands in Docker or Podman. Host mode
  runs them through `sh` on the current machine, so its installed toolchain and
  packages determine the build environment.

An `arx-dep.toml` in the source root is loaded automatically. A minimal recipe:

```toml
[source]
path = "."

[build]
ecosystem = "cargo"
commands = ["cargo build --release --locked"]
outputs = ["target/release/myapp"]

[deps]
build = ["pkg-config"]
runtime = ["libssl3"]
```

`[source].path` may point to a directory, Git URL, or supported archive; recipe
relative paths are resolved from the recipe directory. `--system` overrides
ecosystem detection, and explicit recipe commands/outputs replace inferred
build steps. `--pack` packages staged files; publishing remains a separate
explicit command.

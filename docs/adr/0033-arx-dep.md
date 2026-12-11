# ADR-0033: Source builds and dependency analysis with `arx dep`

- Status: Accepted
- Date: 2026-12-06

## Context

ArtifactX's mission is **Build Once. Package Once. Publish Everywhere.** Today
`arx pack` packages an existing payload; it does not build the source. Users
must write and maintain the build and dependency setup that precedes packaging.
This proposal fills the Build part of Build · Package · Repository · Publish,
while leaving the existing five-minute repository and packaging paths intact.
It proposes a local, one-shot build, not a CI/CD platform: scheduling, pipelines,
workers, remote execution, orchestration, deployment and a package catalog are
out of scope. Existing CI can invoke the command as any other local tool.

The value over using language tools plus `nfpm` is a single inspectable path
from common source layouts to the existing packaging workflow, with a disposable
build environment. Aptly and Nexus manage repositories, not this source build.
That benefit must be demonstrated in dogfooding before acceptance; supporting
six ecosystems and container isolation carries substantial maintenance cost.
The roadmap currently parks automatic dependency detection because host-dependent
lookups undermine deterministic packaging. This proposal confines detection to
an explicit Build step, records its evidence and never silently changes `pack`.

## Decision

Propose `arx dep` as an additive source-build entry point. With no configuration,
it inspects the current directory, selects an unambiguous supported project,
prints its plan, and builds it in a container. Explicit settings resolve cases
that cannot be inferred safely. Its staged outputs may then feed the existing
`arx pack`, `arx add` and `arx publish` workflow; no publish or repository
mutation is implicit. The default flow must remain understandable in one block:

```sh
arx dep build . --dry-run  # inspect the proposed plan and script
arx dep build .            # build the detected project in a container
arx pack ./arx-pack.toml  # package staged outputs using an existing manifest
```

The packaging manifest in this example is user-supplied; `arx dep` does not
invent install paths or package metadata. A configured packaging handoff may
use the existing `arx pack` interface as described below. These commands and
configuration are proposed interfaces, not shipped behavior.

### Configuration and precedence

An optional independent `arx-dep.toml` in the source directory augments
auto-detection. Absence is normal. Paths in the file are relative to its
directory unless explicitly absolute; source-relative paths must remain within
the source tree. CLI options override file settings, which override detected
defaults. Invalid values, conflicting ecosystem markers, multiple plausible
outputs or an unknown build command fail with an actionable diagnostic rather
than selecting arbitrarily. An explicitly selected ecosystem resolves marker
ambiguity. The following illustrates the proposed schema, not mandatory fields:

```toml
[source]
path = "."                 # directory or local source archive
# sha256 = "..."          # required for an archive

[build]
ecosystem = "rust"         # otherwise detect from source markers
commands = ["cargo build --release --locked"]
outputs = ["target/release/myapp"]

[deps]
build = ["pkg-config", "libssl-dev"] # packages for the selected build image
runtime = ["libssl3"]               # explicit package dependencies, not inference

[package]
manifest = "arx-pack.toml" # existing arx pack manifest; optional handoff
```

- **`[source]`**: `path` selects a local directory or archive (default `.`).
  Archives require a user-supplied SHA-256 checked before extraction; an
  unavailable or mismatched digest fails. No source download, Git checkout or
  remote fetch is implied by this interface. Extraction is subject to the
  containment rules below.
- **`[build]`**: `ecosystem` selects an analyzer when detection is ambiguous;
  `commands` is an ordered list of shell commands replacing the detected build
  recipe, and `outputs` identifies files to stage. Without overrides, use the
  ecosystem's conventional build recipe and select outputs only when
  unambiguous. Commands are trusted project code, executed inside the selected
  runner; neither source metadata nor an output path is interpolated as shell
  syntax. Missing outputs and commands that fail are errors. The plan names the
  working directory, commands, image, dependency installation and output paths.
- **`[deps]`**: `build` adds explicit operating-system build packages to the
  analyzed build requirements for the chosen image; `runtime` records explicit
  target package dependencies for the packaging handoff. Names are specific to
  the selected distribution, not portable identifiers. Language dependencies
  continue to be resolved by their native tools and lockfiles. Inference is
  evidence, not a promise that all native packages can be determined: unresolved
  or ambiguous requirements are reported and require explicit input, never
  silently guessed. No build package is automatically promoted to a runtime
  dependency.
- **`[package]`**: `manifest` points to an existing `arx pack` manifest, whose
  paths refer to the staged output location shown in the plan. When present,
  run the existing packaging interface after a successful build; when absent,
  leave staged outputs for the user. Existing manifest validation and format
  defaults apply. Runtime dependencies are supplied through that existing
  manifest; `deps.runtime` is a check against it, and a mismatch fails rather
  than silently rewriting it. Publishing remains a separate explicit operation.

`arx dep --json` writes one versioned JSON object to stdout, including detected
source and ecosystem, evidence, resolved and unresolved dependencies, runner,
image, commands, outputs, warnings and final status. Human diagnostics and
build logs go to stderr; errors produce a nonzero exit code and a JSON error
object when JSON was requested. Paths and commands are data, not executable JSON.
`--json --dry-run` returns the same plan and script without execution. The JSON
schema version permits additive evolution without treating log text as an API.

### Analyzers and dependency evidence

Analyzers read project metadata without executing it during detection. Native
package names require an explicit, distribution-specific mapping or user input;
a language package name or shared-library filename alone is not a reliable OS
package name. Preserve version constraints, optional/target-specific status and
source of each observation, and report unsupported or dynamic metadata as
unresolved rather than claiming completeness.

| Ecosystem | Detection and analysis | Default build direction |
| --- | --- | --- |
| Rust | `Cargo.toml` and `Cargo.lock`; inspect package, build and target dependencies, workspace and native build hints. | Cargo release build; use the lockfile when present. |
| Go | `go.mod` and `go.sum`; module and Go version, plus cgo/native hints. | `go build` for an unambiguous main package. |
| Node/TypeScript | `package.json` plus npm, pnpm or yarn lockfile; distinguish dependencies and devDependencies and inspect declared build scripts. | Use the lockfile's package manager and declared build script. Conflicting lockfiles require selection. |
| Python | `pyproject.toml` build-system and project dependencies, or `requirements.txt`; identify declared build backend and constraints. | Use the declared standard build backend; requirements alone do not imply a build command. |
| C/C++ | `CMakeLists.txt`, `meson.build`, Autotools inputs or `configure`, and `Makefile`; collect declared tools and discoverable native requirements. | Use the selected system's conventional configure/build steps; a bare Makefile uses `make`. |
| JVM | Maven `pom.xml` or Gradle `build.gradle` / `build.gradle.kts`; identify declared dependencies, plugins and required Java version when statically available. | Maven or Gradle build with the project wrapper when present. |

Native metadata can be conditional or computed (especially CMake, Gradle and
Python); static analysis cannot fully evaluate it. Multi-module projects,
missing toolchains or ambiguous targets require explicit configuration. Do not
execute project scripts to improve detection during a dry run. The actual build
may access network repositories for image, OS and language dependencies; the
plan exposes this and lockfiles and pinned image digests are needed for a
repeatable build. Isolation alone does not guarantee reproducibility.

After a successful build, scan staged ELF and Mach-O files with `goblin` for
direct dynamic-library references (`DT_NEEDED` and Mach-O load commands). Do
not run the binaries or use `ldd`. Report library names and file evidence,
including unresolved mappings; map them to target packages only through a
verified target-distribution mapping or an explicit user declaration. This is
not a complete runtime dependency set: `dlopen`, plugins, scripts, transitive
libraries and platform-specific paths can be missed. Mach-O observations do not
imply Linux package names. Scanning cannot run on nonexistent dry-run outputs;
the dry-run plan states that it will occur after the build.

### Execution and source safety

`--runner container` is the default. Detect a usable Docker or Podman engine
in a documented stable order, report the chosen engine, and fail with an
installation hint if neither is usable; never silently fall back to the host.
The plan identifies the target distribution, image and architecture. The
container runs as the target build image's default user so it can install
resolved dependencies with `apt-get` and write toolchain caches. It mounts
`~/.cache/arx/dep/*` directories for persistent dependency and compilation
caches, executes the build in an ephemeral writable container, and exports
only declared staged outputs. The container is removed on completion or failure.
Do not use privileged mode, host networking, the host PID namespace, a Docker
socket, credentials or unrelated host mounts. Mount source read-only and build
in a container-local copy; validate staged outputs and prevent paths or symlinks
escaping the output directory. Network access needed for package installation
and builds is explicit in the plan. Containers reduce host exposure but are not
an isolation boundary for malicious code; the engine and build scripts are trusted.

`--runner host` is an explicit downgrade for environments without a container
engine: show that commands and dependency installation affect the host and run
only on that explicit selection. It uses the same plan, validation and staged
output rules, but provides no container isolation. A failed build must not
replace existing staged output with partial results; stage separately and commit
only after successful validation.

`--dry-run` performs only local metadata inspection and outputs the plan and
script: no container creation, image pulls, installs, build commands, source
extraction, packaging or network access. If archive contents cannot be inspected
without extraction, report that detection is deferred and require explicit
settings when necessary. Neither dry-run nor analysis executes a project-provided
wrapper, configuration script or build hook.

For ZIP, tar and other supported source archives, verify the digest before
extracting into a fresh private directory. Reject absolute paths, `..` traversal,
platform path-prefix tricks, entries that escape through symlinks or hard links,
and device nodes and other special files. Validate both entry and link targets;
never follow existing symlinks while creating files (use directory-relative,
no-follow operations), and fail closed on ambiguous or unsupported entries.
Apply size and entry-count limits to prevent archive expansion exhaustion. No
archive entry may write outside the extraction root, including through a link
created by an earlier entry. Clean up partial extractions on failure.

### Compatibility and acceptance gate

This is an additive CLI/build component. Do not change **any public field** of
`arx_pack::Manifest`, its construction semantics, or the public API of
`arx-pack` or `arx-debrepo`; in particular, adding a serde-defaulted field is
still source-breaking. Keep build configuration and analysis results in a
separate internal type and pass only existing supported inputs to `arx pack`.
Existing `arx pack` behavior, archive defaults, CLI flags, configuration,
repository layout and state remain unchanged. ADR-0030's Nix/Guix renderers
remain self-contained payload packaging, not source builders or dependency
resolvers. Build-time networking and host inspection do not become implicit
`arx pack` behavior.

Before acceptance and implementation, review the ecosystem breadth against the
charter and prove a narrow dogfood path. Implementation must include fixture
coverage for each analyzer and ambiguity/unresolved cases; dry-run and JSON
contract tests; archive traversal, symlink and hard-link escape tests; container
and explicit-host behavior; ELF/Mach-O scan fixtures; and a real container
build-to-pack test with a pinned image where the engine is available. Run the
compatibility gate in `docs/COMPATIBILITY.md`, including a downstream compile
probe and public API diff. A reproducibility claim requires repeated builds with
pinned inputs; the proposal does not claim one by default.

## Consequences

- A common source project can reach the existing package workflow without a
  separately maintained environment script, while unusual projects can declare
  their commands and dependencies explicitly.
- Container engines, images, OS package repositories and ecosystem toolchains
  are external prerequisites; zero configuration is conditional on a supported,
  unambiguous project and a usable engine. Detection and native-library mapping
  are incomplete by nature and must remain visible to the user.
- Supporting multiple build systems and image families adds a large maintenance
  and security-review burden. The existing package and repository workflows do
  not depend on this new path or on a container engine.

## Alternatives considered

- **Keep builds entirely external.** Smallest maintenance surface, but every user
  must assemble the same build-to-package glue. This remains a valid existing
  workflow and the fallback if dogfooding does not justify the proposal.
- **Build inside `arx pack`.** Rejected: it changes the existing command's
  meaning and makes deterministic packaging depend on build tools and network.
- **Install dependencies on the host by default.** Rejected: it mutates the
  user's environment and makes builds harder to reproduce. Explicit host mode
  remains available.
- **Infer all distribution packages automatically.** Rejected: ecosystem names
  and ELF/Mach-O library names cannot reliably identify target packages; missing
  or wrong dependencies must be visible instead of guessed.

## Future improvements

Consider remote sources, additional targets or richer dependency mappings only
after a reviewed use case and verified provenance justify them. Remote build
services, pipeline orchestration and automatic publishing remain outside this
proposal.

## Next steps / TODO

- **Static analysis**
  - Parse `Cargo.lock`, `go.sum`, `package-lock.json`, `pnpm-lock.yaml`,
    `yarn.lock`, `uv.lock`, `poetry.lock` and `gradle.lockfile` offline into a
    uniform direct and transitive dependency graph, following Trivy's `fanal`
    and `dependency/parser` as design references.
  - Extract C/C++ dependencies from `find_package`, `pkg_check_modules`,
    `PKG_CHECK_MODULES` and `dependency()`, then map them to verified
    distribution `-dev` packages.
  - Add optional CycloneDX and SPDX JSON output to `arx dep analyze`.
- **Detection and build coverage**
  - Discover Go binaries under `./cmd/*`, run `autoreconf -fi` when Autotools
    projects lack `configure`, and initialize declared `.gitmodules`.
  - Select toolchain-versioned images from `go.mod`, `rust-toolchain.toml`,
    `.nvmrc` and `.python-version`, using Railway Nixpacks/Railpack as references.
  - Capture CMake, Meson, Autotools and Make installs through `DESTDIR`; discover
    ELF executables and derive the `--pack` target architecture with `goblin`.
- **Build performance and acceptance**
  - Add persistent container cache mounts under `~/.cache/arx/dep/*`.
  - Consider optional `apt-file` or Nix fallback lookup for long-tail C/C++
    system dependencies.
  - Expand the end-to-end matrix to `jq`, `zlib`, `caddy` or `yq`, Node and
    Python before promoting this ADR to **Accepted**.
- **Reference projects to study**
  - `chainguard-dev/melange`: containerized source builds, `DESTDIR` capture,
    automatic ELF/soname runtime dependency scanning and packaging.
  - `prefix-dev/rattler-build`: Rust source-to-package builds and shared-library
    tracking.
  - `nix-community/nix-init`: Rust Git-URL builds, build-system and dependency
    detection, and recipe generation.
  - `anchore/syft` and `google/osv-scalibr`: modular offline lockfile catalogers
    and binary embedded-dependency extractors.
  - `dpkg-shlibdeps` and Alpine `abuild`: mapping `DT_NEEDED` sonames to
    distribution runtime packages.
  - `jdx/mise`: Rust toolchain version-file parsing for `.nvmrc`,
    `rust-toolchain.toml`, `go.mod` and `.python-version`.

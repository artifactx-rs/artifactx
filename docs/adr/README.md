# Architecture Decision Records

An ADR captures **one decision**: the context, what we chose, the consequences, and
how we'd improve it later. They exist so a new contributor can understand *why*
ArtifactX is the way it is — and disagree with evidence, not guesswork.

## Process: documentation-first

> **Design first → review → then build.** Non-trivial features start as a
> `Proposed` ADR, not as code.

1. **Propose** — open an ADR with status `Proposed`. Describe the problem and the
   chosen approach *before* writing the feature.
2. **Review** — discuss it (PR review, or an adversarial pass against the
   [charter](../../CLAUDE.md) and [`COMPETITORS.md`](../../COMPETITORS.md)). Does it
   serve Build/Package/Publish? Keep the 5-minute rule? Could two things be deleted?
3. **Accept** — mark it `Accepted` and implement. The ADR is the contract.
4. **Supersede** — never rewrite history. If a decision changes, add a new ADR and
   set the old one's status to `Superseded by ADR-XXXX`.

Trivial changes (typos, refactors, dep bumps) skip the ADR.

## Lifecycle

`Proposed` → `Accepted` → (`Superseded` | `Deprecated`)

## Template

```markdown
# ADR-NNNN: Short title

- Status: Proposed | Accepted | Superseded by ADR-XXXX
- Date: YYYY-MM-DD

## Context
What problem are we solving? What forces are at play (the charter, a competitor, a
constraint)?

## Decision
What we chose, stated plainly.

## Consequences
- Good: …
- Bad / cost: …

## Alternatives considered
What else we looked at and why we passed.

## Future improvements
How we'd make this better later, and what would trigger that.
```

## Index

| ADR | Title | Status |
| --- | --- | --- |
| [0001](0001-workspace-and-licensing.md) | Cargo workspace + split licensing | Accepted |
| [0002](0002-in-house-apt-generator.md) | In-house apt generator (`debrepo`) | Accepted |
| [0003](0003-v4-rsa-signing.md) | v4 RSA PGP signing | Accepted |
| [0004](0004-atomic-publish-by-hash.md) | Atomic publish via staging + by-hash | Accepted |
| [0005](0005-pack-manifest-native.md) | `pack`: manifest → native, never conversion | Accepted |
| [0006](0006-http-api-and-push.md) | HTTP write API + `arx push` | Accepted |
| [0007](0007-retention-and-gc.md) | Pool retention & GC | Accepted |
| [0008](0008-atomic-rollback.md) | Atomic rollback (pointer-flip) | Accepted (apt + yum) |
| [0009](0009-dogfood-self-publish.md) | Dogfood — arx publishes arx (GitHub Pages) | Accepted |
| [0010](0010-cargo-toml-driven-packaging.md) | Cargo.toml-driven packaging (`arx pack`) | Accepted |
| [0011](0011-repo-product-readiness.md) | Repository product-readiness trust/hardening | Accepted |
| [0012](0012-pack-product-readiness.md) | `pack` product-readiness — reproducibility, fail-loud, workspaces | Accepted |
| [0013](0013-incremental-publish.md) | Incremental publish — O(changes), not O(repo) | Accepted + implemented |
| [0014](0014-oidc-keyless-push.md) | OIDC keyless push — ditch the long-lived token | Accepted |
| [0015](0015-object-storage-backend-deferred.md) | Object-storage backend | Superseded by ADR-0031 |
| [0016](0016-component-channel-filtering.md) | Component/channel filtering | Accepted |
| [0017](0017-mirror-one-way-sync.md) | `arx mirror` — one-way upstream sync (not mirroring-as-platform) | Accepted |
| [0018](0018-directory-entries-for-package-manifests.md) | Directory entries for package manifests | Accepted |
| [0019](0019-directory-inputs-for-add-and-import.md) | Directory inputs for repository ingestion | Accepted + implemented |
| [0020](0020-packaged-systemd-service-unit.md) | Packaged systemd service unit | Accepted + implemented |
| [0021](0021-search-and-api-readiness.md) | Package search and API readiness | Accepted for search; API checklist open |
| [0022](0022-apt-release-identity-preservation.md) | Preserve apt Release identity during imports | Accepted |
| [0023](0023-cutover-preflight-and-downstream-boundaries.md) | Cutover preflight and downstream integration boundaries | Accepted + implemented |
| [0024](0024-public-roadmap-and-information-hygiene.md) | Public roadmap and information hygiene | Accepted |
| [0025](0025-lifecycle-hooks.md) | Explicit lifecycle hooks | Accepted |
| [0026](0026-preflighted-cutover.md) | Preflighted live cutover | Accepted |
| [0027](0027-ci-and-verification-boundaries.md) | CI and verification boundaries | Accepted |
| [0028](0028-release-tag-publication-boundary.md) | Release tags publish only the newest version | Accepted |
| [0029](0029-reject-control-chars-in-control-fields.md) | Reject control characters in Debian control fields | Accepted |
| [0030](0030-nix-guix-packaging-outputs.md) | Nix and Guix packaging outputs from `arx pack` | Accepted |
| [0031](0031-object-storage-blob-backend.md) | Object-storage blob backend — upload + presigned redirect | Accepted |
| [0032](0032-a2ui-console.md) | A2UI console for repository operations | Accepted |
| [0033](0033-arx-dep.md) | Source builds and dependency analysis with `arx dep` | Accepted |

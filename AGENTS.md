# Lux agent instructions

## Source of truth

- Live code, automated quality gates (`scripts/check-all.sh`), and ADRs (`docs/decisions/`) are the
  authoritative engineering contract.
- `docs/LUX-DEVELOPMENT.md` holds the current product specification, architecture overview, and
  completion standard. Historical `LUX-000`–`LUX-919` task logs are archived in
  `docs/archive/LUX-DEVELOPMENT-TASKS-HISTORY.md` and do not need to be read or updated for routine
  work.
- When a specific task or plan is assigned, stay within its scope. Routine bug fixes, refactors,
  and performance improvements do not require inventing a `LUX-*` ID or editing the spec beforehand.
- Stop and align with the project owner before changing verified Emby compatibility contracts,
  core database relationships, NFO write-back format, framework choices, or adding major core
  dependencies.

## Workflow

1. Inspect the relevant implementation and tests first; for multi-file or non-trivial work, state a
   short plan with the affected areas before editing.
2. Match verification style to the change instead of forcing one rigid ritual on every edit:
   - **Behavior changes, protocol/API work, bug fixes**: add or update automated tests (prefer
     red→green TDD when practical).
   - **Internal refactors**: keep behavior unchanged and rely on existing regression tests plus
     boundary checks.
   - **Performance work**: verify with benchmarks, query-budget assertions, or reproducible
     measurements.
   - **UI/style polish**: verify `pnpm --dir web build` and relevant component tests without adding
     brittle style snapshots.
3. Keep increments compilable and logically scoped (split by cohesive slice, not an arbitrary file
   count). Run the narrowest relevant test target during iteration; reserve `--all-targets` or
   `./scripts/check-all.sh` for task completion, cross-cutting changes, or release gates.
4. Report changed files, verification results, and remaining risks when finished.

## Architecture and engineering boundaries

- **Workspace**: Cargo workspace containing `luxd` (root crate), `crates/lux-plugin-protocol`, and
  `crates/lux-plugin-cli`. The Web client is React + TypeScript + Vite (`web/`, ADR-006).
- **Runtime & storage**: Modular Rust monolith with bounded background workers, external supervised
  plugin subprocesses (ADR-055 Plugin Platform v2), and dual database backends — embedded SQLite
  (WAL, default) and external PostgreSQL (ADR-013).
- **Layering** (enforced by `scripts/check-arch-boundaries.py`):
  - HTTP handlers (`src/api/`) parse and validate protocol input, call `src/application/` services,
    and map DTOs. Do not import `sqlx` in `src/api/`, do not trigger full-library scans, and never
    increase the `.database()` ratchet ceiling.
  - SQL stays in `src/storage/`; `src/domain/` stays a pure leaf; paths use `Path`/`PathBuf`;
    domain IDs use distinct newtypes.
  - Emby routes and DTOs stay separate from Lux `/api/v1` routes, DTOs, and domain types.
  - Web code respects `web/src/lib/`, `web/src/components/ui/`, and feature boundaries with zero
    import cycles.
- **Dual-backend migrations** (enforced by `scripts/check-migration-parity.py` and
  `scripts/check-backend-branches.py`): schema changes must update both `migrations/` and
  `migrations-postgres/`, register in `docs/migration-map.json`, run cleanly from an empty
  database, and keep backend branching inside `src/storage/` (within `docs/backend-branches.json`).
- **API type sync** (enforced by `scripts/check-api-types.sh`): changes to `#[ts(export)]` Rust
  DTOs must regenerate `web/src/lib/api/generated/` via `scripts/generate-api-types.sh`.
- **Pagination**: all list endpoints are paginated with a server-side upper bound, except Emby
  `/Persons` which intentionally accepts arbitrary positive `Limit` per compatibility contract.

## Build output location

This checkout lives on the external drive (`/Volumes/Toshiba/mywork/Lux`) with ample free space.
The internal SSD is small, and heavy writes to built-in-disk paths repeatedly froze this machine.

- Write every build artifact, cache, test fixture, benchmark work directory, log, and screenshot
  inside this project directory: Rust to `target/`, Web to `web/node_modules/` and `web/dist/`,
  temporary data to `.tmp/`.
- Never use `/tmp`, `/private/tmp`, `/var/tmp`, `/var/folders`, `~/Library/Caches`, or `~/.cache`
  as a project build, test, benchmark, or scratch location, and never copy the repo or `target/`
  onto the internal disk to compile or compare.
- Before any build or test command, run `source scripts/lux-env.sh`; it points
  `CARGO_TARGET_DIR`, `TMPDIR`, `SQLITE_TMPDIR`, `XDG_CACHE_HOME`, `PNPM_HOME`, and
  `PLAYWRIGHT_BROWSERS_PATH` at project directories.
- New scripts create scratch space with
  `mktemp -d "${LUX_ROOT}/.tmp/<purpose>.XXXXXX"`, not bare `mktemp -d`.
- Docker build cache lives in the Docker Desktop VM image on the internal disk; relocate that image
  or prune the builder before and after large builds, and keep build contexts out of `/private/tmp`.
- Delete scratch directories when the task ends and verify with section 6 of
  `docs/BUILD-OUTPUT-LOCATIONS.md` that the internal disk did not grow.

## Security and reliability rules

- Never commit passwords, user tokens, cookies, API keys, real `.strm` URLs, or user data.
  Third-party provider credentials belong exclusively in protected plugin configuration
  (`LUX_PLUGIN_CONFIG_PATH`), never in core code, API responses, or logs.
- Never log credentials, access tokens, cookies, full query strings, or complete external URLs.
- Validate every external input, canonicalize media paths, and enforce the configured library root
  (local-path `.strm` targets may sit outside a library root only when canonicalized as an existing
  readable regular file, never a directory or chained `.strm`).
- Lux uses `X-Forwarded-For` for IP/CIDR ACL and remote-access decisions only through the access-IP
  resolver: it starts from the connection peer attached by server middleware, consults explicitly
  configured trusted-proxy CIDRs plus the single container default gateway detected from
  `/proc/net/route` when running inside a container, and walks the complete chain from right to
  left (failing closed on malformed chains). Implicit gateway trust is limited to one host address,
  never the bridge subnet, and is disabled outside containers. Raw forwarded headers and untrusted
  peers must never be used for ACL decisions. `X-Forwarded-Proto` remains transport/display metadata
  only (e.g., Cookie `Secure`) and must not be used for auth or ACLs.
- Production code (`src/**`, enforced by `scripts/check-arch-boundaries.py`) must not use `unwrap`,
  `expect`, `panic!`, `todo!`, or `unimplemented!`.
- Do not execute blocking filesystem or process work on Tokio core workers.
- Do not run full-library scans, external scraper calls, or NFO parsing in a user request. Do not
  run `ffprobe` in a user request except the documented single-source first-play probe for
  `LOCAL_FILE` sources with `probe_status = PENDING` in `PlaybackInfo` (bounded by probe admission
  and single-flight coalescing; never for `.strm`, streaming, or HLS endpoints).
- Scope red lines (require explicit ADR and owner approval to change):
  - `.strm` stays Direct-only (tier 0): never proxy `.strm` media bytes, never run server-side
    Remux/transcoding/HLS on `.strm`, and never probe remote `.strm` in user requests.
  - Local media transcoding stays bounded by ADR-004/ADR-026 (Web 0–4 tier fMP4/CMAF HLS and Emby
    negotiated MPEG-TS/fMP4 HLS, session-scoped ephemeral segments only, bounded FFmpeg quotas).
  - Public registration remains opt-in (disabled by default, requiring email verification and admin
    approval); no built-in backup/restore; do not add unrelated Emby endpoints beyond verified
    client needs.

## Required checks

Always run `source scripts/lux-env.sh` in the same shell before Cargo, pnpm, or script checks.

### Narrowest test selection during iteration

- **Integration tests**: pick one explicit `--test <group>` and narrow by module prefix:
  `cargo test --locked --test <group> <module>::` (see `docs/TEST-TARGETS.md` for group mapping
  and standalone binaries; `tests/<group>/main.rs` is authoritative for module names).
- **Root library unit tests**: `cargo test --locked --lib <module-or-filter>`.
- **Workspace plugin crates**:
  `cargo test --locked -p lux-plugin-protocol -p lux-plugin-cli --all-targets`.
- **Web tests**: `pnpm --dir web exec vitest run <path>` or `pnpm --dir web test`.

### Completion and cross-cutting gates

Run checks relevant to the changed surface, or `./scripts/check-all.sh` for the complete gate.
`scripts/check-all.sh` covers:

- Rust workspace: `cargo build --workspace --locked`, `cargo test --workspace --locked --all-targets`,
  `cargo fmt --all -- --check`,
  `cargo clippy --workspace --locked --all-targets --all-features -- -D warnings`.
- Shell & contracts: `bash -n scripts/*.sh scripts/lib/*.sh`, `scripts/check-api-types.sh`,
  `scripts/check-proxy-config.sh`.
- Architecture & dual-backend invariants: `scripts/check-migration-parity.py`,
  `scripts/check-backend-branches.py`, `scripts/check-arch-boundaries.py`, and the Python tool unit
  test suites under `tools/`.
- Web: `pnpm --dir web install --frozen-lockfile`, `pnpm --dir web test`, `pnpm --dir web build`.

On this development machine, record native ARM validation using `uname -m` (`arm64` /
`aarch64-apple-darwin`). Never claim NAS/x86_64 performance from a local ARM run.

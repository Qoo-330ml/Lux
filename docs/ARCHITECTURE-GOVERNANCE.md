# Lux Architecture Governance Map & Optimization Log

> Branch: `refactor/arch-governance` (isolated worktree `/Volumes/Toshiba/mywork/Lux-arch-governance`)
> Baseline commit: `6bb7b8a7` (`test`)
> Objective: Systematic architectural de-entropy, canonicalization, module decoupling, complexity governance, and enforceable architecture gates while preserving 100% of external contracts, Emby compatibility, and data integrity.

---

## 1. Ideal Target Architecture & Dependency Rules

### 1.1 Rust Backend (`src/`)

Lux is a single-process modular monolith (ADR-001, ADR-003, ADR-030) with strict downward dependency layering:

```text
          ┌──────────────────────────────────────────┐
          │                src/api/                  │  HTTP / WebSocket / Emby & Lux DTOs,
          │  (lux/, emby/, admin/, middleware, state)│  auth/CSRF, request validation, routing
          └────────────────────┬─────────────────────┘
                               │ calls
          ┌────────────────────▼─────────────────────┐
          │            src/application/              │  Business use cases, workflows, workers,
          │    + src/auth/  + src/discovery.rs       │  metadata/scan/playback/plugin engines
          └──────────┬───────────────────┬───────────┘
                     │ calls             │ uses
          ┌──────────▼─────────┐  ┌──────▼───────────┐
          │    src/storage/    │  │ src/observability│  SQLite/PostgreSQL repositories & SQL;
          │  (SQL + migrations)│  │   / + library.rs │  structured logs, resource telemetry
          └──────────┬─────────┘  └──────┬───────────┘
                     │                   │
          ┌──────────▼───────────────────▼───────────┐
          │   src/config/  +  src/network.rs         │  Env/file config, proxy & IP/CIDR primitives
          └────────────────────┬─────────────────────┘
                               │
          ┌────────────────────▼─────────────────────┐
          │ src/domain/ + src/clock.rs + security.rs │  Pure leaf types, IDs, time, crypto/HMAC
          └──────────────────────────────────────────┘
```

**Enforceable Rust Invariants** (checked by `scripts/check-arch-boundaries.py`):
1. `src/domain/**`, `src/clock.rs`, `src/security.rs`: **zero** imports of any other `crate::*` module.
2. `src/config/**`, `src/network.rs`: must **never** import `crate::application`, `crate::api`, `crate::storage`, or `crate::auth`.
3. `src/storage/**` (production code): must **never** import `crate::application`, `crate::api`, or `crate::auth`.
4. `src/application/**` (production code): must **never** import `crate::api` and must **never** branch on `DatabaseBackend::` (storage engine capabilities belong behind `Database` methods).
5. `src/api/**` (production code): must **never** import `sqlx`.
6. All production code (`src/**` outside `#[cfg(test)]`): **zero** `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`.

### 1.2 Web Frontend (`web/src/`)

```text
          ┌──────────────────────────────────────────┐
          │               web/src/app/               │  Router, providers, shell composition
          └────────────────────┬─────────────────────┘
                               │
          ┌────────────────────▼─────────────────────┐
          │            web/src/features/             │  Domain vertical slices (home, detail,
          │  (admin, player, detail, library, auth…) │  library, player, admin, account, …)
          └──────────┬───────────────────┬───────────┘
                     │                   │
          ┌──────────▼─────────┐  ┌──────▼───────────┐
          │web/src/components/ │  │   web/src/lib/   │  Design system (`components/ui/`),
          │  (ui/, layout/)    │  │ (api, realtime,  │  API client, query keys, formatting,
          └──────────┬─────────┘  │  media, format)  │  storage, shared hooks
                     │            └──────────────────┘
                     └───────────────► web/src/lib/
```

**Enforceable Web Invariants** (enforced once Web cycle remediation lands):
1. **Zero** static or dynamic import cycles across `web/src/**`.
2. `web/src/lib/**` must **never** import from `web/src/features/**`, `web/src/components/**`, or `web/src/app/**`.
3. `web/src/components/ui/**` must **never** import from `web/src/features/**` or `web/src/app/**`.
4. `web/src/features/media/**` must **never** import from `web/src/features/home/**` (shared media display/image primitives belong in `web/src/lib/media/`).
5. All React Query keys and invalidations go through `web/src/lib/api/query-keys.ts` (Single Source of Truth).

---

## 2. Baseline Inventory (Commit `6bb7b8a7`)

| Surface | Files | LOC | Key Entropy Signals |
|---|---:|---:|---|
| Rust `src/` | 290 | 369,112 | `catalog.rs` (15,986L), `repository.rs` (8,224L), `emby_catalog.rs` (7,998L), `playback.rs` (6,993L), `media.rs` (5,648L), `legacy.rs` (4,141L), `repository_tests.rs` (38,935L) |
| Web `web/src/` | 290 | 60,196 | `admin.css` (3,211L), `client.ts` (2,295L), `types.ts` (2,051L), `react.css` (1,966L), 8 oversized page components (724–1,351L) |
| Rust `tests/` | 165 | 129,879 | 12 domain groups + 8 isolated binaries |
| Web `web/tests/` | 211 | 53,189 | 167 Node tests + 172 Vitest files (1,633 tests) |

### State Ownership Map (Baseline Summary)
- **Rust `AppState` / `CoreState` / `ReadyServices`**: 16 `CoreState` fields + 49 `ReadyServices` fields (40+ required, 6 optional) in `src/api/legacy.rs`.
- **Rust process-wide `static` / `OnceLock` (28 production sites)**:
  - Concurrency limiters: `PROCESS_BACKGROUND_WORK_BUDGET`, `GLOBAL_PROBE_RUNTIME`, `GLOBAL_FFMPEG_PERMITS`, `LOCAL_IMAGE_READ_PERMITS`, `METADATA_GLOBAL_PERMITS`, `METADATA_FILL_MISSING_GLOBAL_PERMITS`, `IMAGE_GLOBAL_DOWNLOAD_PERMITS`, `IMAGE_GLOBAL_WRITE_PERMITS`, `LIBRARY_DELETION_WORKERS`, `REFRESH_LOCK`.
  - Per-key lock maps (4 static + 1 instance): `METADATA_SELECTION_ITEM_LOCKS`, `MEDIA_DELETE_LOCKS`, `IMAGE_ITEM_WRITE_LOCKS`, `NFO_TARGET_WRITE_LOCKS`, `PeopleService::locks`.
  - Re-entrancy guards: `REMOVED_ITEM_PURGE_RUNNING`, `MAINTENANCE_RUNNING`.
  - Caches / Registries: `ADAPTED_SQL_CACHE`, `LOG_MANAGER_REGISTRY`, `BUNDLED_COVER_FONT`, `CPU_CAPACITY_CACHE`, `DETECTED`, `POLICY`, `CACHE` (container gateway), `MARKERS` (internal write suppression).
- **Web State**:
  - Server state: TanStack Query v5 (`QueryClient`, `query-keys.ts` + 59 raw key sites + WebSocket invalidation in `useUserEvents.ts` / `useAdminEvents.ts`).
  - Client contexts (8): `AvatarContext` (misplaced in `LuxShell.tsx`), `RealtimeConnectionContext` (misplaced in `features/activity/useUserEvents.ts`), `ImageVariantsContext`, `LuxConfirm`, and 4 detail-local contexts.
  - Persistent browser storage: 6 ad-hoc `localStorage`/`sessionStorage` wrappers (`client.ts`, `account-settings.ts`, `LibraryPage.tsx`, `danmaku/settings.ts`, `direct-candidates.ts`, `home/carousel.ts`).

---

## 3. Governance Backlog & Iteration Progress

| Batch | Domain | Scope & Target Outcome | Status | Commit |
|---|---|---|---|---|
| **B0** | Governance | Architecture map, dependency rules, state ownership map, backlog & pending decisions | Done | — |
| **B1** | Rust Core/Storage | Break `config→network→application→config` cycle; eliminate 2 `storage→application` leaks; add `scripts/check-arch-boundaries.py` + unit tests + `check-all.sh` gate | Done | `84feca8c` |
| **B2** | Rust App/Storage | Eliminate all 3 `DatabaseBackend::` leaks in `src/application/`; unify `FOR UPDATE` & `MAX/GREATEST` dialect helpers in `src/storage/`; tighten `backend-branches.json` (28→21 files, 267→247 branches) & boundary check | Done | `75add6d7` |
| **B3** | Rust Core/Storage | Canonicalize `clock::unix_timestamp` (12 dupes unified), `KeyedAsyncLocks<K>` (5 dupes deleted), `sql_placeholders` (182 inline builders replaced), `bind_catalog_values` (41 loops replaced) | Done | `54748970` |
| **B4** | Rust Core | Canonical `SupportedImageFormat` (`domain/image.rs`, 3+ dupes deleted), `fs_atomic::write_file_atomically` (5 writers consolidated + fixed `people/helpers.rs` dir-sync), `PinnedClientCache<K>` in `network.rs` (3 LRU caches consolidated) | Done | `0a08503a` |
| **B5** | Rust Config/API | Consolidate `LUX_FFMPEG_PATH` & `LUX_READ_MODEL_MODE` parsing; unify CSRF in `admin_common.rs`; remove 6 unreachable `require_ready!`, 18 shallow admin route wrappers, always-`Some` leftover, and temp ETag `HeaderMap` alloc | Done | `ee051294` |
| **B6** | Web Boundaries | Break `AccountPage↔LuxShell` cycle (`lib/auth/avatar-context`), break `home↔media` cycle (`lib/media/`), lift `RealtimeConnectionContext` to `lib/realtime/`, move `AdminApiKeyPanel` to `features/admin/`, delete dead legacy API code, add Web cycle & layer checks to `check-arch-boundaries.py` | Done | `a4f48eb4` |
| **B7** | Web State/Utils | Unify all raw query keys + realtime invalidation onto `query-keys.ts` (fix `AdminLibrariesPage`/`AdminOperationsPage`/`RegisteredPlansWorkbench` prefix invalidation bugs); unify `client.ts` transport (`requestBlob`, `requestPublicAuth`, upload `Content-Type`, move DTOs to `types.ts`); extract canonical `lib/format/media.ts`, `lib/hooks/useDebouncedValue.ts`, `access-rules/validation.ts`, `player/mse-utils.ts` + unit tests | Done | `4987ccfc` |
| **B8A** | Rust API Hygiene | Inject shared `UserStore` (via `WebAuthService::user_store()`) and `LibraryDeletionService` into `ReadyServices` (eliminating 22 ad-hoc `UserStore::new` + 3 `LibraryDeletionService::new` calls); extract `src/api/lux_people.rs` out of `legacy.rs` (-516L); move `DirectoryBrowseQuery` to `admin_libraries.rs`; unify Emby/Lux played & favorite state mutations into `apply_user_item_flag`; remove dead `ReadyAppState::ready_services` | Done | `9cfcac58` |
| **Stage 2+** | Roadmap | See §5 below for the phased, parallelizable follow-up refactoring plan | Planned | — |

### Stage 1 Verification Snapshot (`arm64` / `aarch64-apple-darwin`)

- **Rust build & lint**: `cargo build --locked`, `cargo fmt --all -- --check`, `cargo clippy --locked --lib --bins --all-features -- -D warnings` (excluding 3 pre-existing Rust 1.100 toolchain lints: `result_large_err`, `chunks_exact_to_as_chunks`, `single_element_loop`) — **0 new warnings**.
- **Automated governance & contract gates**:
  - `python3 scripts/check-arch-boundaries.py` (289 Rust prod files + 272 Web TS/TSX files) + 9 unit tests — **PASS**
  - `python3 scripts/check-backend-branches.py` (21 files / 247 branches; down from 28 / 267, 0 in `application/`) + 6 unit tests — **PASS**
  - `python3 scripts/check-migration-parity.py` (186 paired, 50 SQLite-only, 19 PG-only) + 5 unit tests — **PASS**
  - `scripts/check-api-types.sh`, `scripts/check-proxy-config.sh`, `bash -n scripts/*.sh`, `compatibility-probe` (3 tests), `catalog-fixture` (11 tests) — **PASS**
- **Tests**:
  - Web: `pnpm --dir web build` (`tsc --noEmit` + Vite + gzip) + `pnpm --dir web test` (**167/167 Node tests**, **174/174 Vitest suites / 1,640/1,640 tests**) — **PASS**
  - Rust: **293/293 targeted `--lib` tests**, **63/63 `--test api_web`**, **66/66 `--test auth_users`** (note: `resume_favorites::resume_thresholds_and_favorite_played_endpoints_share_user_state` requires unset host `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`), `library_deletion`, and `emby` favorite/played tests — **PASS**
- **Internal disk safety (`docs/BUILD-OUTPUT-LOCATIONS.md` §6)**: `/private/tmp` stayed at `450M` (0 growth); all build/test outputs remained on `/Volumes/Toshiba`.

---

## 4. Pending Project-Owner Decisions (Deferred, Non-Blocking)

The following items involve product/contract changes, dependency removals, or multi-stage architectural shifts and are **intentionally not modified unilaterally**:

1. **Unused Cargo dependency `ed25519-dalek`** (`Cargo.toml:23`): produces a Cargo `unused_dependencies` warning after commit `c7ac1171` removed Lux Prism device pairing. Removing it updates `Cargo.toml` / `Cargo.lock` (core dependency set).
2. **Unused Web dependencies & Tailwind v4 policy** (`web/package.json`): `clsx`, `class-variance-authority`, and `tailwind-merge` have 0 imports; Tailwind v4 utilities are only imported by `features/detail/detail.css` and used in 2 files (`MediaInfoPanel.tsx`, `MediaNfoPanel.tsx`) while all other stylesheets are unlayered custom CSS. Needs a product/frontend decision: either adopt Tailwind v4 properly across `@layer` or remove Tailwind from those 2 files and drop the unused styling packages.
3. **Existing Lux API response contract drifts** (documented in `docs/API-TYPES-SYNC.md`):
   - `GET /api/v1/libraries/{id}/latest` returns `{ items }` while `client.ts` types it as `PageResponse<MediaItem>`.
   - `GET /api/v1/people` omits `hasNext` while Web types it as `PageResponse<MediaActor>`.
   - 65+ bare `StatusCode` returns on `/api/v1/*` return empty bodies instead of `ApiErrorEnvelope`. Changing them changes wire responses for existing clients/tests.
4. **Setup-mode startup worker gating (`src/main.rs`)**: `main.rs` builds all 49 `ReadyServices` and starts background workers before choosing `Setup` vs `Ready` router (explicitly deferred in `docs/SETUP-READY-SPLIT-DESIGN.md` §4.3).
5. **Full `Database` repository-object migration (`docs/DATABASE-SPLIT.md`)**: `Database` still exposes ~600+ methods directly; per `docs/DATABASE-SPLIT.md`, full conversion to `db.<domain>()` repo accessors has zero compile/runtime win in a single crate and is deferred to incremental adoption for new domains.
6. **Splitting `src/storage/repository_tests.rs` (38,935L) into `tests/`**: ~330 black-box `Database` tests inside `src/` slow down `cargo test --lib` and `clippy`; moving them to `tests/` touches `docs/TEST-TARGETS.md` target accounting and `pub(crate)` visibility.
7. **Expanding `ts-rs` DTO generation** beyond the current 11 generated DTOs (`G-MediaItem`, `G-Playback`, `Admin*` families — estimated 11–16 person-days in `docs/API-TYPES-SYNC.md`).
8. **Remaining 508 manual `html[data-lux-theme="light"]` CSS overrides**: migrating to semantic CSS custom properties is safe incrementally per stylesheet, but requires careful visual verification in both light and dark themes across desktop and mobile viewports.

---

## 5. Subsequent Refactoring Plan (Stage 2+)

Each follow-up workstream below is designed to be **independently shippable**, **zero-breaking-change**, and **safe for parallel multi-agent execution** (disjoint file ownership per track).

### Track 2A — Rust Storage Subdomain Decomposition (High Value, Very Low Risk)

- **Problem**: `src/storage/catalog.rs` (15,980L) mixes 10+ unrelated persistence domains in one file, creating frequent merge conflicts and slow navigation; `users.rs` (4,800L) carries server-wide settings and `library.rs` (2,664L) carries scheduled task plans.
- **Approach**: Extract self-contained `impl Database` child modules mounted via `#[path = "..."]` in `src/storage/repository.rs` (100% unchanged `Database` method signatures, zero caller churn):
  1. `src/storage/auth_sessions.rs` ← `catalog.rs:11186-11495` (access tokens & web sessions)
  2. `src/storage/danmaku.rs` ← `catalog.rs:5230-5978` (danmaku tracks & match jobs)
  3. `src/storage/chapters.rs` ← `catalog.rs:7140-7826` (chapter detection & chapter markers)
  4. `src/storage/item_images.rs` ← `catalog.rs:10323-11185` (item images & metadata image attempts)
  5. `src/storage/global_collections.rs` ← `catalog.rs:7996-9031` (global collection mapping)
  6. `src/storage/nfo_index.rs` ← `catalog.rs:9032-10322` (local NFO cache & content-restriction index)
  7. `src/storage/recommendations.rs` ← `catalog.rs:1599-1856` + `repository.rs:1721-1824`
  8. `src/storage/server_settings.rs` ← `users.rs:4491-4802`
  9. `src/storage/scheduled_tasks.rs` ← `library.rs:2301-2664`
- **Target outcome**: `catalog.rs` shrinks by ~6,300+ LOC (>40%); every persistence subdomain has one clear owner file.
- **Verification**: `python3 scripts/check-backend-branches.py --write` (total branch count unchanged or lower), `check-arch-boundaries.py`, `cargo build --locked`, `cargo test --locked --test storage`.

### Track 2B — Web CSS Deduplication & UI Primitive Consolidation (Medium-High Value, Low Risk)

- **Problem**:
  - 10 cross-file CSS selector collisions cause cascade-order fragility: `react.css` vs `admin.css` (`.lux-operations-heading`, `.lux-log-export-panel`, `.lux-log-export-controls`, `.lux-operations-log-row`), `admin.css` vs `plugin-library.css` (`.lux-admin-plugin-{grid,card,icon,content,meta}`), and `react.css` vs `MediaDeleteDialog.css` (`.lux-button-danger`).
  - `web/src/components/LuxSelect.tsx` sits outside `web/src/components/ui/` despite being a core UI primitive (9 direct callers).
  - Duplicated inline loading/error/empty state helpers across admin/migration panels (`EmbyMigrationPluginConfig.tsx` vs `EmbyMigrationReports.tsx`, etc.).
- **Approach**:
  1. Remove duplicate CSS rule blocks so each selector has a single authoritative stylesheet (checking every one of the 167 `web/tests/*.test.mjs` CSS contract tests).
  2. Move `LuxSelect.tsx` into `web/src/components/ui/LuxSelect.tsx`, re-export from `components/ui/index.ts`, migrate all 9 importers, and delete the old path.
  3. Extract a minimal `LuxStateNotice` / shared state primitive in `components/ui/` only where multiple panels render identical markup (applying the Deletion Test).
- **Verification**: `python3 scripts/check-arch-boundaries.py`, `pnpm --dir web build && pnpm --dir web test` (167 Node CSS/layout contract tests + 174 Vitest suites).

### Track 2C — Web Oversized Page Decomposition (High Maintainability Value, Low Risk)

- **Problem**: Four admin/account pages bundle 865–1,351 lines of state, mutations, formatting helpers, and multi-dialog JSX in single files, making parallel agent edits conflict-prone:
  1. `web/src/features/admin/AdminOperationsPage.tsx` (1,351L) → extract `operations/JobRow.tsx`, `operations/AuditLogsSection.tsx`, `operations/RegisteredTasksSection.tsx`, `operations/formatters.ts`.
  2. `web/src/features/admin/RegisteredPlansWorkbench.tsx` (1,193L) → extract `cron-schedule.ts`, `ScheduledTaskPlanRow.tsx`, `PlanEditorDialog.tsx`.
  3. `web/src/features/admin/AdminLibrariesPage.tsx` (888L) → extract `libraries/GlobalStrategyPanel.tsx`, `libraries/CreateLibraryDialog.tsx`, `libraries/LibraryCard.tsx`, `libraries/ScraperListEditor.tsx`.
  4. `web/src/features/account/AccountPage.tsx` (865L) → extract `useAccountPreferencesSync.ts` + cohesive section components (`ProfileSection`, `AvatarEditorSection`, `AppearancePlaybackSection`, `LibraryOrderSection`, `SecuritySection`).
- **Constraint**: Pure structural extraction; preserve all DOM roles, `aria-*` labels, class names, and query keys 1:1.
- **Verification**: `check-arch-boundaries.py` (0 cycles), `pnpm --dir web build && pnpm --dir web test`.

### Track 3A — Rust API Giant File Splits & API→Storage Boundary Tightening (Medium Risk)

- **Problem**: `src/api/emby_catalog.rs` (7,998L), `src/api/playback.rs` (6,960L), `src/api/media.rs` (5,648L), and `src/api/legacy.rs` (3,585L) remain large; several handlers still invoke `state.database().*` directly instead of going through application services.
- **Approach**:
  1. Split `src/api/playback.rs` along protocol boundaries: `emby_playback.rs`, `lux_playback.rs`, `playback_stream.rs`, and `user_item_flags.rs` (preserving existing `pub(super)` exports).
  2. Split `src/api/emby_catalog.rs` into `emby_items.rs`, `emby_resume.rs`, `emby_people.rs`, and `emby_dto.rs`.
  3. Move remaining business-rule DB sequences in `src/api/admin/*` (e.g., user sessions, device revocation, settings mutations) into `src/application/` services, then add a baseline-ratchet rule in `scripts/check-arch-boundaries.py` capping `state.database()` occurrences in `src/api/`.
- **Verification**: `cargo fmt --check`, `check-arch-boundaries.py`, full `--test emby`, `--test playback`, `--test admin`, `--test api_web`.

### Track 3B — Developer Velocity, Toolchain Hygiene & Contract Sync (Medium Effort)

- **Items**:
  1. **Split `src/storage/repository_tests.rs` (38,935L)** into domain files under `tests/storage/` (after owner sign-off on `docs/TEST-TARGETS.md` update) to dramatically cut `cargo test --lib` compile times (~1m → <15s).
  2. **Rust 1.100 Clippy Cleanup**: Resolve the 32 pre-existing `clippy::result_large_err` (box `Response` in internal `Result<T, Box<Response>>` helpers), `clippy::chunks_exact_to_as_chunks` (3 sites), `clippy::single_element_loop` (1 site), and `tests/scanner/scheduled_tasks.rs:49` `AtomicUsize::fetch_update` deprecation so `cargo clippy --locked --all-targets --all-features -- -D warnings` passes with zero flags on Rust 1.100+.
  3. **Incremental `ts-rs` expansion**: Generate TypeScript DTOs for `Admin*` and `Media*` families per `docs/API-TYPES-SYNC.md` so `web/src/lib/api/types.ts` stops drifting manually.

### Track 4 — Owner-Gated Decisions (Requires Explicit Approval First)

- Execute any approved items from §4 (`ed25519-dalek` removal, Tailwind v4 vs custom CSS unification, `/api/v1/*` error envelope & response contract fixes, Setup-mode worker gating, light-theme CSS token migration).

### Recommended Execution Order & Parallelism

| Wave | Parallel Tracks | Why This Order |
|---|---|---|
| **Wave 1** | **Track 2A** (Rust Storage split) ∥ **Track 2B** (Web CSS/UI) | Completely disjoint Rust vs Web trees; both have near-zero behavioral risk and immediately reduce hot-file contention. |
| **Wave 2** | **Track 2C** (Web page splits) ∥ **Track 3B.2** (Rust 1.100 Clippy cleanup) | Disjoint surfaces; restores clean zero-flag `clippy --all-targets -D warnings` and eliminates the remaining giant Web page files. |
| **Wave 3** | **Track 3A** (Rust API splits & API→Storage ratchet) ∥ **Track 3B.1** (`repository_tests.rs` split, pending sign-off) | Tackles the largest remaining Rust API files once storage & clippy baselines are clean. |
| **Wave 4** | **Track 4** (Owner-approved contract/dependency/theme decisions) | Executed only after explicit owner confirmation on each §4 item. |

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
| **Track 2A** | Rust Storage | Decompose `catalog.rs` (15,670→10,560L, -5,110L), `library.rs` (3,883→2,240L, -1,643L), `users.rs` (5,465→5,211L, -254L), and `repository.rs` into 9 cohesive `impl Database` subdomain modules (`auth_sessions`, `chapters`, `danmaku`, `global_collections`, `item_images`, `nfo_index`, `recommendations`, `scheduled_tasks`, `server_settings`); 0 backend-branch growth (247) | Done | `b36b5a64` |
| **Track 2B** | Web CSS & UI | Deduplicate all 10 cross-file CSS selector collisions (`react.css` / `admin.css` / `plugin-library.css` / `MediaDeleteDialog.css`); move `LuxSelect.tsx` into `components/ui/LuxSelect.tsx` & migrate all 9 callers; unify Emby migration `ReportStatus`/`EmptyState`/`statusLabel` helpers | Done | `c9a9f691` |
| **Track 2C** | Web Page Splits | Decompose 4 oversized pages into 14 cohesive submodules with 0 circular imports: `AdminOperationsPage.tsx` (1,351→344L), `RegisteredPlansWorkbench.tsx` (1,193→537L), `AdminLibrariesPage.tsx` (888→247L), `AccountPage.tsx` (865→488L) | Done | `5c140d21` |
| **Track 3B.2** | Rust Toolchain | Resolve all 38 pre-existing Rust 1.100 Clippy/deprecation warnings across `lib`, `bins`, and all integration test targets (`Box<Response>` for 27 API guard helpers, `Box<WorkerResult>`, `as_chunks`, single-element loop, test `compare_exchange_weak` & borrow/complexity/naming cleanups) — zero-flag `cargo clippy --all-targets --all-features -- -D warnings` is now 100% green | Done | `8fd07632` |
| **Track 3A.1** | Rust API (`playback`) | Decompose `src/api/playback.rs` (6,974→116L facade) into 5 cohesive protocol modules (`emby_info`, `emby_sessions`, `emby_transcode`, `lux_web`, `user_item_flags`) + `playback/tests.rs` | Done | `08aa481f` |
| **Track 3A.2** | Rust API (`emby_catalog`) | Decompose `src/api/emby_catalog.rs` (7,998→46L facade) into 6 cohesive domain modules (`query`, `views_and_facets`, `listing`, `item_detail`, `item_dto`, `streams_and_libraries_dto`) + `emby_catalog/tests.rs` | Done | `b9c59810`, `b76d81d9` |
| **Track 3A.3** | API→Storage Gate | Add per-file `API_DIRECT_DATABASE_BUDGET` ratchet in `scripts/check-arch-boundaries.py` (144 existing sites across 24 files; strict 0 ceiling for all other `src/api/**` files) + 2 new unit tests (11/11 pass) | Done | `4357bce2` |
| **Track 4A** | Rust API (`media`) | Decompose `src/api/media.rs` (5,649→38L facade) into 5 cohesive domain modules (`lux_catalog`, `lux_item`, `images`, `streaming`, `lux_dto`) + `media/tests.rs`; subdivide ratchet budget (`lux_dto.rs` locked at 0) | Done | `76e12e1a` |
| **Track 4B** | Rust API (`legacy`) | Decompose `src/api/legacy.rs` (3,597→266L root orchestrator) into `state.rs` (1,226L), `http_middleware.rs` (642L, 0 `.database()` calls), and `legacy_tests.rs` (1,498L) | Done | `ff2fb9ac` |
| **Track 4C** | Web API Client | Decompose `web/src/lib/api/client.ts` (2,252→13L facade) into `transport.ts` (251L) + 6 domain client modules under `web/src/lib/api/domains/` (`auth`, `catalog`, `playback`, `admin-libraries`, `admin-users`, `admin-operations`, all ≤ 460L), preserving `LuxApiClient` prototype chain & `api` 100% | Done | `508e39f2` |
| **Stage 5** | Full Governance | §4.1 `ed25519-dalek` cleanup, §4.6 `repository_tests.rs` 10-module split, §4.2 Tailwind v4 removal + standalone `reset.css`, Web `types.ts` + 4 oversized page splits, Storage `users.rs` + `catalog.rs` splits, Application 9 giant service splits (58kL), API `admin_users`/`users`/`emby_handlers` splits + `.database()` ratchet draw-down (`144 → 101`), §4.3/§4.7 API contract drift fixes + `ts-rs` expansion (`12 → 32`), §4.4 Setup-mode worker gating in `src/main.rs`, §4.8 semantic theme tokens + `react.css`/`admin.css` splits | Done | `f1192909`..`609260d6` |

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

### Stage 2 Verification Snapshot (`arm64` / `aarch64-apple-darwin`)

- **Automated governance & contract gates**:
  - `python3 scripts/check-arch-boundaries.py` (**298 Rust prod files + 286 Web TS/TSX files**, 0 cycles, 0 layer violations) — **PASS**
  - `python3 scripts/check-backend-branches.py` (**22 files / 247 branches**, 0 branch growth vs Stage 1) — **PASS**
  - `python3 scripts/check-migration-parity.py` (**186 paired, 50 SQLite-only, 19 PG-only**) — **PASS**
- **Rust (Track 2A)**: `cargo fmt --all -- --check`, `cargo build --locked` (0 prod warnings), `cargo test --locked --lib -- storage::repository::catalog:: storage::repository::users::tests::` (**66/66 passed**), `cargo test --locked --test storage` (**124/124 passed**, 1 ignored) — **PASS**
- **Web (Tracks 2B & 2C)**: `pnpm --dir web build` (`tsc --noEmit` + Vite + gzip) + `pnpm --dir web test` (**167/167 Node contract tests**, **174/174 Vitest suites / 1,640/1,640 tests**) — **PASS**
- **Internal disk safety (`docs/BUILD-OUTPUT-LOCATIONS.md` §6)**: `/private/tmp` stayed at `450M` (0 growth); `/` at 28% (34Gi free); all artifacts remained on `/Volumes/Toshiba`.

### Stage 3 Verification Snapshot (`arm64` / `aarch64-apple-darwin`)

- **Rust format & zero-flag Clippy**: `cargo fmt --all -- --check` and `cargo clippy --locked --all-targets --all-features -- -D warnings` (Rust 1.100.0) — **PASS (0 errors, 0 code warnings across lib, bins, and all integration tests)**.
- **Automated governance & contract gates**:
  - `python3 scripts/check-arch-boundaries.py` (**309 Rust prod files + 286 Web TS/TSX files**, including per-file `API_DIRECT_DATABASE_BUDGET` ratchet) + **11/11 unit tests** — **PASS**
  - `python3 scripts/check-backend-branches.py` (**22 files / 247 branches**) — **PASS**
  - `python3 scripts/check-migration-parity.py` (**186 paired, 50 SQLite-only, 19 PG-only**) — **PASS**
- **Rust Tests**:
  - Track 3B.2 targeted suite: **98/98 `--lib`** (`discovery`, `config::database`, `chapter_detector`, `people`), **3/3 `--test emby discovery::`**, **10/10 `--test scanner scheduled_tasks::`** — **PASS**
  - Track 3A.1 (`playback`): **38/38 `--lib api::legacy::playback::`**, **33/33 `--test playback`** (2 macOS FSEvents ignored) — **PASS**
  - Track 3A.2 (`emby_catalog`): **49/49 `--lib api::legacy::emby_catalog::`**, **131/131 `--test emby`** — **PASS**
- **Internal disk safety (`docs/BUILD-OUTPUT-LOCATIONS.md` §6)**: `/private/tmp` stayed at `450M` (0 growth); `/` at 28% (34Gi free); all artifacts remained on `/Volumes/Toshiba`.

### Stage 4 Verification Snapshot (`arm64` / `aarch64-apple-darwin`)

- **Rust format & zero-flag Clippy**: `cargo fmt --all -- --check` and `cargo clippy --locked --all-targets --all-features -- -D warnings` (Rust 1.100.0) — **PASS (0 errors, 0 code warnings)**.
- **Automated governance & contract gates**:
  - `python3 scripts/check-arch-boundaries.py` (**316 Rust prod files + 293 Web TS/TSX files**, 0 cycles, 0 layer/ratchet violations) + **11/11 unit tests** — **PASS**
  - `python3 scripts/check-backend-branches.py` (**22 files / 247 branches**) — **PASS**
  - `python3 scripts/check-migration-parity.py` (**186 paired, 50 SQLite-only, 19 PG-only**) — **PASS**
- **Tests**:
  - Track 4A (`media`): **11/11 `--lib api::legacy::media::`**, **63/63 `--test api_web`** — **PASS**
  - Track 4B (`legacy`): **57/57 `--lib api::legacy::tests::`** — **PASS**
  - Track 4C (Web `api/client.ts`): `pnpm --dir web build` (`tsc --noEmit` + Vite + gzip) + `pnpm --dir web test` (**167/167 Node tests**, **174/174 Vitest suites / 1,640/1,640 tests**) — **PASS**
- **Internal disk safety (`docs/BUILD-OUTPUT-LOCATIONS.md` §6)**: `/private/tmp` stayed at `450M` (0 growth); `/` at 28% (34Gi free); all artifacts remained on `/Volumes/Toshiba`.

### Stage 5 Verification Snapshot (`arm64` / `aarch64-apple-darwin`, branch `refactor/arch-governance-stage5`, base `cba60716`)

- **Rust format & zero-flag Clippy**: `cargo fmt --all -- --check` and `cargo clippy --locked --all-targets --all-features -- -D warnings` (Rust 1.100.0) — **PASS (0 errors, 0 code warnings)**.
- **Automated governance & contract gates**:
  - `python3 scripts/check-arch-boundaries.py` (**346 Rust prod files + 335 Web TS/TSX files**, 0 cycles, 0 layer violations; `API_DIRECT_DATABASE_BUDGET` lowered **144 → 101** across 12 zeroed-out API files) + **11/11 unit tests** — **PASS**
  - `python3 scripts/check-backend-branches.py` (**26 files / 247 branches**, 0 branch growth) — **PASS**
  - `python3 scripts/check-migration-parity.py` (**186 paired, 50 SQLite-only, 19 PG-only**) — **PASS**
  - `./scripts/check-api-types.sh` (**32 generated TypeScript bindings**, up from 12) — **PASS**
- **Rust Tests**:
  - `--bins` (`luxd`): **2/2 passed** (including Setup-mode worker gating tests) — **PASS**
  - All 20 integration test binaries (`--test '*'`): **1,193/1,193 passed, 0 failed** (`admin` 61, `api_web` 63, `auth_users` 66, `background_work_budget` 1, `emby` 131, `filmly_image_diag` 1, `images` 69, `library` 65, `metadata` 172, `performance` 19, `playback` 33, `plugins` 129, `reidentify` 25, `scanned_metadata` 23, `scanner` 152, `shutdown` 2, `storage` 124, `strm` 57; plus 50 ignored Postgres/perf/macOS-only tests) — **PASS**
  - `--lib`: **2,174/2,174 passed** (note: 1 pre-existing TDD red test `application::candidates::candidates_tests::tests::fill_missing_movie_nfo_fills_actor_profile_urls_and_identities_without_appending_new_actors` was introduced on baseline `cba60716` ahead of its uncommitted implementation on `test` and was intentionally left untouched so the branch merges cleanly).
- **Web Build & Tests**:
  - `pnpm --dir web build` (`tsc --noEmit` + Vite 2,063 modules + gzip, Tailwind v4 & 3 unused packages removed) — **PASS**
  - `pnpm --dir web test` (**167/167 Node CSS/contrast/layout tests**, **174/174 Vitest suites / 1,640/1,640 tests**) — **PASS**
- **Internal disk safety (`docs/BUILD-OUTPUT-LOCATIONS.md` §6)**: `/` stayed at 28% (34Gi free), `/private/tmp` at `45M` (0 growth vs `450M` baseline); all build/test outputs stayed on `/Volumes/Toshiba`.
- **Platform note**: Verified natively on `arm64` / `aarch64-apple-darwin`; no NAS/x86 performance claims are made from this local ARM run.

---

## 4. Project-Owner Decisions (Resolved in Stage 5)

All high-leverage items approved by the project owner have been executed on `refactor/arch-governance-stage5`:

1. **Unused Cargo dependency `ed25519-dalek` — Resolved (`f1192909`)**: Moved test-only `ed25519-dalek` to `[dev-dependencies]`; Cargo `unused_dependencies` warning eliminated.
2. **Unused Web dependencies & Tailwind v4 policy — Resolved (`59397999`)**: Removed `tailwindcss`, `@tailwindcss/vite`, `clsx`, `class-variance-authority`, and `tailwind-merge` (-22 lockfile packages), added standalone `@layer base` `web/src/styles/reset.css`, and replaced all Tailwind utilities with semantic `.lux-*` CSS rules.
3. **Lux API response contract drifts — Resolved (`9a98e222`, `609260d6`)**:
   - `GET /api/v1/libraries/{id}/latest` now returns `{ items, total, page, pageSize, hasNext }` matching `PageResponse<MediaItem>`.
   - `GET /api/v1/people` now returns named `LuxPeopleSearchResponse` including `hasNext`.
   - Empty-body 4xx/5xx responses on JSON `/api/v1/*` routes (non-`HEAD`, excluding binary media streaming endpoints) are normalized into `ApiErrorEnvelope` by `http_middleware.rs`; Emby routes remain bare.
4. **Setup-mode startup worker gating (`src/main.rs`) — Resolved (`46c2c965`)**: `decide_mode` now runs immediately after `prepare_database`; Setup mode skips ready-only repairs, shared maintenance workers, and all business background workers while preserving LAN discovery, Setup HTTP wizard, and `ShutdownReason::Restart` → `restart_process()`.
5. **Full `Database` repository-object migration (`docs/DATABASE-SPLIT.md`) — Intentionally Deferred**: Per `docs/DATABASE-SPLIT.md`, `Database` remains the cohesive single-crate facade while its implementation is decomposed into domain modules (`users/`, `catalog/`, plus 9 subdomain files).
6. **Splitting `src/storage/repository_tests.rs` (38,935L) — Resolved (`df6ef777`)**: Decomposed into 10 focused domain modules under `src/storage/repository_tests/` preserving all `pub(crate)` test coverage.
7. **Expanding `ts-rs` DTO generation — Expanded (`9a98e222`)**: Expanded from 12 → 32 generated TypeScript bindings (`ApiError*`, `ImageSearch*`, `ActorView`/`LuxPeopleSearchResponse`, `AdminHealthReport`/`ResourceSnapshot` families) wired into `web/src/lib/api/types/` and verified by `./scripts/check-api-types.sh`. Remaining `G-MediaItem` / `G-Playback` families remain incremental follow-ups.
8. **Light-theme CSS tokens & stylesheet splits — Resolved (`70fb7a01`)**: Extracted semantic dark/light theme tokens into `web/src/styles/01-tokens.css` (removing dead duplicate overrides) and split `web/src/react.css` (1,921L → 6 domain sheets, all < 590L) and `web/src/features/admin/admin.css` (3,222L → 6 domain sheets, all < 690L).

---

## 5. Subsequent Refactoring Plan (Stage 2+)

Each follow-up workstream below is designed to be **independently shippable**, **zero-breaking-change**, and **safe for parallel multi-agent execution** (disjoint file ownership per track).

### Track 2A — Rust Storage Subdomain Decomposition — **Completed (`b36b5a64`)**

- **Result**: Extracted 9 self-contained `impl Database` child modules mounted via `#[path = "..."]` in `src/storage/repository.rs` with 100% unchanged `Database` signatures and 0 backend-branch growth (247 branches across 22 files):
  - `auth_sessions.rs` (363L), `chapters.rs` (788L), `danmaku.rs` (847L), `global_collections.rs` (1,095L), `item_images.rs` (951L), `nfo_index.rs` (847L), `recommendations.rs` (383L), `scheduled_tasks.rs` (1,650L), `server_settings.rs` (261L).
  - Reduced `catalog.rs` 15,670→10,560L (-5,110L), `library.rs` 3,883→2,240L (-1,643L), `users.rs` 5,465→5,211L (-254L).

### Track 2B — Web CSS Deduplication & UI Primitive Consolidation — **Completed (`c9a9f691`)**

- **Result**:
  - Eliminated all 10 cross-file CSS selector collisions across `react.css`, `admin.css`, `plugin-library.css` (removing `!important` cascade workarounds), and `MediaDeleteDialog.css`.
  - Moved `web/src/components/LuxSelect.tsx` → `web/src/components/ui/LuxSelect.tsx`, re-exported from `components/ui/index.ts`, and migrated all 9 callers + tests.
  - Exported shared `ReportStatus`, `EmptyState`, and `statusLabel` from `EmbyMigrationReports.tsx` and deleted the 3 verbatim copies from `EmbyMigrationPluginConfig.tsx`.

### Track 2C — Web Oversized Page Decomposition — **Completed (`5c140d21`)**

- **Result**: Decomposed all 4 oversized admin/account pages into 14 cohesive submodules (all resulting files ≤ 537 lines, 0 import cycles, 100% DOM/aria/query-key parity):
  1. `AdminOperationsPage.tsx` (1,351→344L) → `operations/formatters.ts` (432L), `operations/RegisteredTasksSection.tsx` (135L), `operations/JobRow.tsx` (456L), `operations/AuditLogsSection.tsx` (71L).
  2. `RegisteredPlansWorkbench.tsx` (1,193→537L) → `plans/cron-schedule.ts` (171L), `plans/ScheduledTaskPlanRow.tsx` (193L), `plans/PlanEditorDialog.tsx` (318L).
  3. `AdminLibrariesPage.tsx` (888→247L) → `libraries/ScraperListEditor.tsx` (147L), `libraries/GlobalStrategyPanel.tsx` (187L), `libraries/LibraryAdminCard.tsx` (366L).
  4. `AccountPage.tsx` (865→488L) → `sections/AccountSectionPrimitives.tsx` (72L), `sections/useAccountPreferencesSync.ts` (206L), `sections/AvatarEditorSection.tsx` (188L), `sections/PasswordChangeForm.tsx` (51L).

### Track 3A — Rust API Giant File Splits & API→Storage Ratchet — **Completed (`08aa481f`, `b9c59810`, `4357bce2`, `b76d81d9`)**

- **Result**:
  1. `src/api/playback.rs` (6,974→116L facade) → `playback/emby_info.rs` (1,348L), `playback/emby_sessions.rs` (1,405L), `playback/emby_transcode.rs` (726L), `playback/lux_web.rs` (1,970L), `playback/user_item_flags.rs` (238L), `playback/tests.rs` (1,254L).
  2. `src/api/emby_catalog.rs` (7,998→46L facade) → `emby_catalog/query.rs` (937L), `emby_catalog/views_and_facets.rs` (844L), `emby_catalog/listing.rs` (1,606L), `emby_catalog/item_detail.rs` (1,108L), `emby_catalog/item_dto.rs` (1,396L), `emby_catalog/streams_and_libraries_dto.rs` (1,006L), `emby_catalog/tests.rs` (1,130L).
  3. Added per-file `API_DIRECT_DATABASE_BUDGET` ratchet in `scripts/check-arch-boundaries.py` (capping the 144 existing `.database()` calls across 24 files and enforcing 0 for all other `src/api/**` files). Remaining large files (`src/api/media.rs` 5,645L, `src/api/legacy.rs` 3,597L) and incremental migration of budgeted `admin_users.rs` (35) / `users.rs` (21) / `media.rs` (17) / `emby_handlers.rs` (15) DB calls into `src/application/` can now proceed safely one file at a time with automated ratchet enforcement.

### Track 3B — Developer Velocity, Toolchain Hygiene & Contract Sync

- **Track 3B.2 (Rust 1.100 Clippy Cleanup) — Completed (`8fd07632`, `b76d81d9`)**: Zero-flag `cargo clippy --locked --all-targets --all-features -- -D warnings` is now 100% green across `lib`, `bins`, and every integration test target.
- **Remaining Items (Owner-Gated / Incremental)**:
  1. **Track 3B.1 — Split `src/storage/repository_tests.rs` (38,936L)** into domain files under `tests/storage/` (pending owner sign-off on `docs/TEST-TARGETS.md` update) to dramatically cut `cargo test --lib` compile times (~1m → <15s).
  2. **Track 3B.3 — Incremental `ts-rs` expansion**: Generate TypeScript DTOs for `Admin*` and `Media*` families per `docs/API-TYPES-SYNC.md` so `web/src/lib/api/types.ts` stops drifting manually.

### Track 4A–4C — Remaining Giant Monolith Splits (`media.rs`, `legacy.rs`, Web `api/client.ts`) — **Completed (`76e12e1a`, `ff2fb9ac`, `508e39f2`)**

- **Result**:
  1. `src/api/media.rs` (5,649→38L facade) → `media/lux_catalog.rs` (1,122L), `media/lux_item.rs` (1,018L), `media/images.rs` (1,283L), `media/streaming.rs` (1,391L), `media/lux_dto.rs` (441L, locked at 0 `.database()` calls), `media/tests.rs` (401L).
  2. `src/api/legacy.rs` (3,597→266L root) → `state.rs` (1,226L), `http_middleware.rs` (642L, 0 `.database()` calls), `legacy_tests.rs` (1,498L).
  3. `web/src/lib/api/client.ts` (2,252→13L facade) → `transport.ts` (251L) + `domains/{auth,catalog,playback,admin-libraries,admin-users,admin-operations}.ts` (164–460L each, linear prototype chain, 0 cycles).

### Track 5 — Owner-Gated Decisions (Requires Explicit Approval First)

- Execute any approved items from §4 (`ed25519-dalek` removal, Tailwind v4 vs custom CSS unification, `/api/v1/*` error envelope & response contract fixes, Setup-mode worker gating, light-theme CSS token migration, `repository_tests.rs` relocation).

### Recommended Execution Order & Parallelism (Remaining Waves)

| Wave | Parallel Tracks | Status & Rationale |
|---|---|---|
| **Wave 1 (Stage 2)** | **Track 2A** (Rust Storage split) ∥ **Track 2B** (Web CSS/UI) | **Done** (`b36b5a64`, `c9a9f691`). |
| **Wave 2 (Stage 2)** | **Track 2C** (Web page splits) | **Done** (`5c140d21`). |
| **Wave 3 (Stage 3)** | **Track 3B.2** (Rust 1.100 Clippy cleanup) ∥ **Track 3A** (`playback.rs` & `emby_catalog.rs` splits + API→Storage ratchet) | **Done** (`8fd07632`, `08aa481f`, `b9c59810`, `4357bce2`, `b76d81d9`). |
| **Wave 4 (Stage 4)** | **Track 4A** (`media.rs` split) ∥ **Track 4B** (`legacy.rs` split) ∥ **Track 4C** (Web `api/client.ts` split) | **Done** (`76e12e1a`, `ff2fb9ac`, `508e39f2`). |
| **Wave 5 (Stage 5)** | All remaining monolith splits (Storage/Application/API/Web), API `.database()` ratchet draw-down (`144 → 101`), and owner-approved §4 decisions (`ed25519-dalek`, `repository_tests`, Tailwind removal, API contract alignment + `ts-rs` 12→32, Setup-mode worker gating, CSS tokens & splits) | **Done** (`f1192909`..`609260d6`, 15 atomic commits on `refactor/arch-governance-stage5`). |

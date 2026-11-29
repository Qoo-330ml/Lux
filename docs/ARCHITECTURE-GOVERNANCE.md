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
| **B7** | Web State/Utils | Unify all raw query keys + realtime invalidation onto `query-keys.ts` (fix `AdminLibrariesPage`/`AdminOperationsPage`/`RegisteredPlansWorkbench` prefix invalidation bugs); unify `client.ts` transport (`requestBlob`, `requestPublicAuth`, upload `Content-Type`, move DTOs to `types.ts`); extract canonical `lib/format/media.ts`, `lib/hooks/useDebouncedValue.ts`, `access-rules/validation.ts`, `player/mse-utils.ts` + unit tests | Done | pending |
| **B8** | Rust Decomposition | Decompose `storage/catalog.rs` (15.9kL) into cohesive domain modules (`auth_sessions`, `danmaku`, `chapters`, `item_images`, `global_collections`, `nfo_index`, `recommendations`) + `server_settings` / `scheduled_tasks`; inject `UserStore` & `LibraryDeletionService` into `ReadyServices`; unify played/favorite mutation service; extract `lux_people.rs` out of `legacy.rs` | Pending | — |
| **B9** | Web CSS/UI/Pages | Deduplicate 10 cross-file CSS selector collisions; move `LuxSelect` into `components/ui/`; extract shared pagination/state primitives; decompose oversized pages (`RegisteredPlansWorkbench`, `AdminOperationsPage`, `AccountPage`, `AdminLibrariesPage`) | Pending | — |
| **B10** | Verification | Independent diff review, full Rust + Web + boundary + contract verification, internal-disk safety check, final summary | Pending | — |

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

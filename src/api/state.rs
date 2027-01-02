use super::*;

/// State that exists in every process mode, including the pre-setup mode.
///
/// It holds the middleware pieces (rate limiters, resource and request metrics), the
/// event hubs, the connection handle, and the three non-service options (`database`,
/// `config_dir`, `restart_handle`) that setup itself needs. Business services live in
/// [`ReadyServices`].
#[derive(Clone, Default)]
pub struct CoreState {
    pub(super) admin_health_probe_cache: AdminHealthProbeCache,
    pub(super) database: Option<Database>,
    /// The parsed trusted-proxy CIDR list this process last read, keyed by database and epoch.
    ///
    /// The access-IP resolver needs the setting for every protected request that arrives with a
    /// forwarded chain, while administrators change it rarely; the cached copy is dropped whenever
    /// a write bumps `AccessChangeEpochs::trusted_proxy_cidrs_epoch`.
    pub(super) trusted_proxy_cidrs: TrustedProxyCidrCache,
    pub(super) config_dir: Option<PathBuf>,
    pub(super) metadata_dir: Option<PathBuf>,
    pub(super) database_selection_required: bool,
    pub(super) restart_handle: Option<RestartHandle>,
    /// Overrides [`DEFAULT_SETUP_RESTART_DELAY`]; tests inject a shorter or longer delay.
    pub(super) setup_restart_delay: Option<std::time::Duration>,
    pub(super) server_id: String,
    pub(super) filmly_image_compat_mode: FilmlyImageCompatMode,
    pub(super) admin_events: AdminEventHub,
    pub(super) user_events: UserEventHub,
    pub(super) resources: ResourceMetrics,
    pub(super) request_metrics: RequestMetrics,
    pub(super) remote_access: RemoteAccessPolicy,
    pub(super) login_rate_limiter: LoginRateLimiter,
    pub(super) keyed_rate_limiter: KeyedRateLimiter,
    pub(super) request_rate_limiter: crate::security::RequestRateLimiter,
    /// Per-administrator-session budget for the manual danmaku search endpoint (ADR-052 P5).
    pub(super) danmaku_search_rate_limiter: crate::security::DanmakuSearchRateLimiter,
    /// Bounds the number of concurrent Emby WebSocket connections (global and per user).
    pub(super) emby_websocket_connections: WebsocketConnections,
    /// Bounds the concurrent Lux WebSocket connections: one budget per channel (ADR-054 D8).
    pub(super) lux_websocket_connections: LuxWebsocketConnections,
    /// Trips every open realtime WebSocket connection (`/embywebsocket` and `/api/v1/ws`) when the
    /// process starts shutting down. Both endpoints watch the same signal (ADR-054 D10).
    pub(super) websocket_shutdown: WebsocketShutdown,
}

impl CoreState {
    /// Borrows the database handle when the application is connected.
    pub(crate) fn database(&self) -> Option<&Database> {
        self.database.as_ref()
    }

    /// Delay the setup handler waits (off the request path) before asking for the restart.
    pub(crate) fn setup_restart_delay(&self) -> std::time::Duration {
        self.setup_restart_delay
            .unwrap_or(DEFAULT_SETUP_RESTART_DELAY)
    }
}

/// Delay between the `setup/complete` response and the restart request.
///
/// The delay is not the correctness guarantee for the 201 reaching the client: `axum::serve` drains
/// in-flight requests once the restart is requested. It only keeps the restart request away from the
/// moment hyper writes the first byte of the response.
pub(crate) const DEFAULT_SETUP_RESTART_DELAY: std::time::Duration =
    std::time::Duration::from_millis(250);

/// The business services that only exist once the application reached the ready mode.
///
/// Every slot that the ready constructor always builds is a plain field, so a ready handler can
/// use it directly. The feature-optional slots (`image_writes`, `metadata_selection`, `downloads`,
/// `strm_playback`, `webhooks`, `content_restriction_index_worker`) stay `Option` because their
/// absence is a degraded capability of a ready application, not an unready application.
#[derive(Clone)]
pub struct ReadyServices {
    database_setup: DatabaseSetupService,
    setup: SetupService,
    auth: WebAuthService,
    emby_auth: EmbyAuthService,
    admin_api_key: AdminApiKeyService,
    database_diagnostics: DatabaseDiagnosticsService,
    libraries: LibraryService,
    pub(super) catalog: CatalogService,
    discover: DiscoverChartsService,
    virtual_catalog: crate::application::virtual_catalog::VirtualCatalogService,
    home: HomeService,
    images: ImageService,
    image_variants: Arc<ImageVariantService>,
    image_writes: Option<ImageWriteService>,
    image_candidates: ImageCandidateService,
    library_covers: LibraryCoverService,
    access: MediaAccessService,
    metadata_candidates: MetadataCandidateService,
    metadata_selection: Option<MetadataSelectionService>,
    metadata_writes: MetadataWriteService,
    downloads: Option<DownloadService>,
    strm_playback: Option<StrmPlaybackResolver>,
    metadata_reidentify: MetadataReidentifyService,
    deletion: MediaDeleteService,
    item_merge: ItemMergeService,
    probe: MediaProbeService,
    embedded_subtitle: EmbeddedSubtitleService,
    thumbnails: ThumbnailService,
    pub(super) scan_jobs: ScanJobService,
    strm_probe: StrmProbeService,
    chapter_detection: ChapterDetectionService,
    scheduled_tasks: ScheduledTaskService,
    library_deletion: crate::application::library_deletion::LibraryDeletionService,
    webhooks: Option<WebhookService>,
    danmaku: DanmakuService,
    plugins: PluginService,
    pub(super) emby_migration: Arc<EmbyMigrationService>,
    scraper_resolver: ScraperResolver,
    scraper: ScraperProvider,
    collections: CollectionService,
    playlists: crate::application::playlists::PlaylistService,
    global_collection_sync_worker: GlobalCollectionSyncWorker,
    catalog_outbox_workers: crate::application::catalog_read_model::CatalogOutboxWorkers,
    content_restriction_index_worker: Option<ContentRestrictionIndexWorker>,
    identity_merge_worker: IdentityMergeWorker,
    people: PeopleService,
    local_nfo: LocalNfoMetadataStore,
    user_avatars: UserAvatarService,
    ip_location: IpLocationService,
    web_playback: WebPlaybackSessionService,
    playback_progress: PlaybackProgressService,
    user_cleanup_worker: UserCleanupWorker,
    library_watch: LibraryWatchService,
    hexgate: Option<crate::application::hexgate::EmbeddedHexgateHandle>,
}

/// Process-level state façade used for startup, worker lifecycle, and test construction.
///
/// [`app_with_state`](crate::api::app_with_state) and
/// [`setup_app_with_state`](crate::api::setup_app_with_state) dispatch this façade into
/// [`ReadyAppState`], [`SetupState`], or [`CoreState`] via [`Self::into_mode`]; HTTP handlers
/// never extract `State<AppState>` directly. `core` is reachable through [`Deref`] so helpers
/// and tests can inspect core fields such as `database` and `resources`.
#[derive(Clone, Default)]
pub struct AppState {
    pub(super) core: CoreState,
    ready: Option<Arc<ReadyServices>>,
}

impl std::ops::Deref for AppState {
    type Target = CoreState;

    fn deref(&self) -> &CoreState {
        &self.core
    }
}

/// The ready-tree counterparts of the `AppState` accessor macros below.
///
/// A required service is returned by value-of-reference (`&Service`) because `ReadyServices` builds
/// it unconditionally, which is what lets a migrated handler drop its `503` guard. The
/// feature-optional slots keep `Option<&Service>`, so their degraded responses stay byte-identical.
macro_rules! ready_service_accessor {
    ($($field:ident -> $ty:ty),* $(,)?) => {
        $(
            #[doc = concat!("Reads the required `ReadyServices::", stringify!($field), "`.")]
            pub(crate) fn $field(&self) -> &$ty {
                &self.services.$field
            }
        )*
    };
}

macro_rules! ready_optional_service_accessor {
    ($($field:ident -> $ty:ty),* $(,)?) => {
        $(
            #[doc = concat!("Reads the feature-optional `ReadyServices::", stringify!($field), "`.")]
            pub(crate) fn $field(&self) -> Option<&$ty> {
                self.services.$field.as_ref()
            }
        )*
    };
}

/// The state of the ready router tree: the database and every business service are present.
///
/// It is only ever built from [`AppState::into_mode`], never by hand, so it always shares the one
/// `Arc<ReadyServices>` instance with the workers, the plugins and the [`AppState`] façade the
/// frozen tests construct (`Arc::ptr_eq`, see the design's appendix A).
#[derive(Clone)]
pub struct ReadyAppState {
    core: CoreState,
    database: Database,
    services: Arc<ReadyServices>,
}

impl std::ops::Deref for ReadyAppState {
    type Target = CoreState;

    fn deref(&self) -> &CoreState {
        &self.core
    }
}

impl ReadyAppState {
    /// The core state the middleware reads; `Deref` covers the handler-side field reads.
    pub(crate) fn core(&self) -> &CoreState {
        &self.core
    }
}

/// Per-service accessors of the ready tree.
///
/// Required services are returned as `&Service` because `ReadyServices` builds them
/// unconditionally; the feature-optional slots keep `Option<&Service>` so their degraded
/// responses stay byte-identical.
impl ReadyAppState {
    pub(crate) fn database(&self) -> &Database {
        &self.database
    }

    /// The shared service table, for the `Arc::ptr_eq` invariant checks.
    #[cfg(test)]
    pub(crate) fn services(&self) -> &Arc<ReadyServices> {
        &self.services
    }

    /// Borrows the shared [`UserStore`] already constructed inside `WebAuthService`.
    pub(crate) fn user_store(&self) -> &UserStore {
        self.services.auth.user_store()
    }

    ready_service_accessor! {
        auth -> WebAuthService,
        emby_auth -> EmbyAuthService,
        admin_api_key -> AdminApiKeyService,
        database_diagnostics -> DatabaseDiagnosticsService,
        libraries -> LibraryService,
        catalog -> CatalogService,
        discover -> DiscoverChartsService,
        virtual_catalog -> crate::application::virtual_catalog::VirtualCatalogService,
        home -> HomeService,
        images -> ImageService,
        image_variants -> Arc<ImageVariantService>,
        image_candidates -> ImageCandidateService,
        library_covers -> LibraryCoverService,
        access -> MediaAccessService,
        metadata_candidates -> MetadataCandidateService,
        metadata_writes -> MetadataWriteService,
        metadata_reidentify -> MetadataReidentifyService,
        deletion -> MediaDeleteService,
        item_merge -> ItemMergeService,
        probe -> MediaProbeService,
        embedded_subtitle -> EmbeddedSubtitleService,
        thumbnails -> ThumbnailService,
        scan_jobs -> ScanJobService,
        strm_probe -> StrmProbeService,
        chapter_detection -> ChapterDetectionService,
        scheduled_tasks -> ScheduledTaskService,
        library_deletion -> crate::application::library_deletion::LibraryDeletionService,
        danmaku -> DanmakuService,
        plugins -> PluginService,
        emby_migration -> Arc<EmbyMigrationService>,
        collections -> CollectionService,
        playlists -> crate::application::playlists::PlaylistService,
        people -> PeopleService,
        local_nfo -> LocalNfoMetadataStore,
        user_avatars -> UserAvatarService,
        ip_location -> IpLocationService,
        web_playback -> WebPlaybackSessionService,
        playback_progress -> PlaybackProgressService,
    }

    ready_optional_service_accessor! {
        image_writes -> ImageWriteService,
        metadata_selection -> MetadataSelectionService,
        downloads -> DownloadService,
        strm_playback -> StrmPlaybackResolver,
        webhooks -> WebhookService,
        hexgate -> crate::application::hexgate::EmbeddedHexgateHandle,
    }

    pub(crate) fn segments_bridge(&self) -> crate::application::hexgate_bridges::LuxSegmentsBridge {
        crate::application::hexgate_bridges::LuxSegmentsBridge::new(
            self.database.clone(),
            self.services.hexgate.clone(),
        )
    }
}

/// The state of the setup router tree.
///
/// It wraps the same [`ReadyAppState`] (same database, same `Arc<ReadyServices>`) but only exposes
/// the services the setup wizard needs, so a business handler (`State<ReadyAppState>`) cannot be
/// mounted on the setup tree by accident.
#[derive(Clone)]
pub struct SetupState(ReadyAppState);

impl std::ops::Deref for SetupState {
    type Target = CoreState;

    fn deref(&self) -> &CoreState {
        &self.0.core
    }
}

impl From<ReadyAppState> for SetupState {
    fn from(state: ReadyAppState) -> Self {
        Self(state)
    }
}

impl SetupState {
    pub(crate) fn core(&self) -> &CoreState {
        self.0.core()
    }

    pub(crate) fn setup(&self) -> &SetupService {
        &self.0.services.setup
    }

    pub(crate) fn database_setup(&self) -> &DatabaseSetupService {
        &self.0.services.database_setup
    }

    pub(crate) fn libraries(&self) -> &LibraryService {
        &self.0.services.libraries
    }

    pub(crate) fn plugins(&self) -> &PluginService {
        &self.0.services.plugins
    }

    pub(crate) fn scan_jobs(&self) -> &ScanJobService {
        &self.0.services.scan_jobs
    }

    /// `probe`/`metadata_reidentify`/`thumbnails` only feed `ScanWorkerServices` for the first
    /// scan that `setup/complete` starts.
    pub(crate) fn probe(&self) -> &MediaProbeService {
        &self.0.services.probe
    }

    pub(crate) fn metadata_reidentify(&self) -> &MetadataReidentifyService {
        &self.0.services.metadata_reidentify
    }

    pub(crate) fn thumbnails(&self) -> &ThumbnailService {
        &self.0.services.thumbnails
    }

    /// The shared service table, for the `Arc::ptr_eq` invariant checks.
    #[cfg(test)]
    pub(crate) fn inner_services(&self) -> &Arc<ReadyServices> {
        self.0.services()
    }
}

/// How [`app_with_state`](crate::api::app_with_state) and
/// [`setup_app_with_state`](crate::api::setup_app_with_state) pick the router tree.
///
/// `Ready` carries the initialized [`ReadyAppState`] (from which [`SetupState`] is derived for
/// the setup tree); `NotReady` carries only [`CoreState`] for the compatibility trees when no
/// database or services were attached (`AppState::default()`).
pub(crate) enum AppMode {
    Ready(Box<ReadyAppState>),
    NotReady(Box<CoreState>),
}

/// Conversions between the router state types.
///
/// Every state can project to [`CoreState`] for shared probe/discovery handlers, and
/// [`ReadyAppState`] can project to [`SetupState`] so the ready tree can also mount
/// `/api/v1/setup/*`. There is deliberately no `FromRef<AppState> for ReadyAppState`,
/// `FromRef<ReadyAppState> for AppState`, or `Deref<Target = AppState> for ReadyAppState`.
impl FromRef<AppState> for CoreState {
    fn from_ref(state: &AppState) -> CoreState {
        state.core.clone()
    }
}

impl FromRef<ReadyAppState> for CoreState {
    fn from_ref(state: &ReadyAppState) -> CoreState {
        state.core.clone()
    }
}

impl FromRef<SetupState> for CoreState {
    fn from_ref(state: &SetupState) -> CoreState {
        state.0.core.clone()
    }
}

impl FromRef<ReadyAppState> for SetupState {
    fn from_ref(state: &ReadyAppState) -> SetupState {
        SetupState(state.clone())
    }
}

/// Private service accessors for [`AppState`]'s startup and shutdown worker lifecycle methods.
macro_rules! required_service_accessor {
    ($($field:ident -> $ty:ty),* $(,)?) => {
        $(
            #[doc = concat!("Reads `ReadyServices::", stringify!($field), "` when the state is ready.")]
            fn $field(&self) -> Option<&$ty> {
                self.ready.as_ref().map(|services| &services.$field)
            }
        )*
    };
}

macro_rules! optional_service_accessor {
    ($($field:ident -> $ty:ty),* $(,)?) => {
        $(
            #[doc = concat!("Reads the feature-optional `ReadyServices::", stringify!($field), "`.")]
            fn $field(&self) -> Option<&$ty> {
                self.ready
                    .as_ref()
                    .and_then(|services| services.$field.as_ref())
            }
        )*
    };
}

impl AppState {
    /// Picks the router tree: ready when both the database and the services are present.
    ///
    /// The conversion is consuming and only clones the `Arc<ReadyServices>`, so the ready tree, the
    /// setup view derived from it and this façade keep observing one service table. A state without
    /// the services (only `AppState::default()` in practice) keeps its [`CoreState`] for the
    /// not-ready compatibility tree.
    pub(crate) fn into_mode(self) -> AppMode {
        let database = self.core.database.clone();
        let services = self.ready.clone();
        let (Some(database), Some(services)) = (database, services) else {
            return AppMode::NotReady(Box::new(self.core));
        };
        AppMode::Ready(Box::new(ReadyAppState {
            core: self.core,
            database,
            services,
        }))
    }

    /// A ready view of this state for unit tests that build an [`AppState`] and exercise a
    /// [`ReadyAppState`] helper directly.
    #[cfg(test)]
    pub(crate) fn as_ready(&self) -> Option<ReadyAppState> {
        let database = self.core.database.clone()?;
        let services = self.ready.clone()?;
        Some(ReadyAppState {
            core: self.core.clone(),
            database,
            services,
        })
    }

    /// Borrows the ready services for the `Arc::ptr_eq` invariant tests.
    #[cfg(test)]
    pub(crate) fn ready_services(&self) -> Option<&Arc<ReadyServices>> {
        self.ready.as_ref()
    }

    /// Mutable access for the startup-only builders.
    ///
    /// `Arc::make_mut` only copies the *handles* when the `Arc` is already shared (every service is
    /// cheap to clone and shares its internals through `Arc`/database pools, exactly like the
    /// per-request `AppState` clones do), so a builder rewrites its own copy without splitting any
    /// service state or dropping the other holders' view of it.
    fn ready_services_mut(&mut self) -> Option<&mut ReadyServices> {
        self.ready.as_mut().map(Arc::make_mut)
    }

    required_service_accessor! {
        database_diagnostics -> DatabaseDiagnosticsService,
        metadata_reidentify -> MetadataReidentifyService,
        probe -> MediaProbeService,
        thumbnails -> ThumbnailService,
        scan_jobs -> ScanJobService,
        scheduled_tasks -> ScheduledTaskService,
        plugins -> PluginService,
        global_collection_sync_worker -> GlobalCollectionSyncWorker,
        catalog_outbox_workers -> crate::application::catalog_read_model::CatalogOutboxWorkers,
        identity_merge_worker -> IdentityMergeWorker,
        people -> PeopleService,
        playback_progress -> PlaybackProgressService,
        user_cleanup_worker -> UserCleanupWorker,
        web_playback -> WebPlaybackSessionService,
        library_watch -> LibraryWatchService,
    }

    optional_service_accessor! {
        webhooks -> WebhookService,
        content_restriction_index_worker -> ContentRestrictionIndexWorker,
        hexgate -> crate::application::hexgate::EmbeddedHexgateHandle,
    }

    /// Attaches the database to a state that was built through `Default`.
    ///
    /// This keeps the `AppState::default()` construction path (tests and helpers) working now that
    /// the business services moved into `ReadyServices`: the database is core state, not a service.
    #[doc(hidden)]
    pub fn with_database(mut self, database: Database) -> Self {
        self.core.database = Some(database);
        self
    }

    pub async fn shutdown_background_workers(&self) {
        if let Err(error) = self.shutdown_background_workers_checked().await {
            tracing::error!(%error, "background workers could not drain before shutdown");
        }
    }

    pub async fn shutdown_background_workers_checked(&self) -> Result<(), String> {
        use crate::application::background_loop::ShutdownSequence;

        ShutdownSequence::new()
            // Embedded Hexgate stops FIRST so its scheduler, STRM notifier, and plugins stop
            // producing new work into Lux before Lux's scan jobs, plugins, and workers drain.
            .push_some(
                "hexgate",
                self.hexgate(),
                crate::application::hexgate::EmbeddedHexgateHandle::shutdown,
            )
            .push_some(
                "content_restriction_index_worker",
                self.content_restriction_index_worker(),
                ContentRestrictionIndexWorker::shutdown,
            )
            .push_some(
                "identity_merge_worker",
                self.identity_merge_worker(),
                IdentityMergeWorker::shutdown,
            )
            .push_some(
                "local_metadata_outbox_worker",
                self.scan_jobs(),
                ScanJobService::shutdown_local_metadata_outbox_worker,
            )
            // A failed probe drain must not leave the workers below running: it is reported after
            // they were stopped, so the database is never closed under an active worker.
            .push_fallible(
                "probe_runtime",
                crate::application::probe::shutdown_probe_runtime(),
            )
            .push_some(
                "metadata_reidentify",
                self.metadata_reidentify(),
                MetadataReidentifyService::shutdown,
            )
            .push_some(
                "global_collection_sync_worker",
                self.global_collection_sync_worker(),
                GlobalCollectionSyncWorker::shutdown,
            )
            .push_some(
                "catalog_outbox_workers",
                self.catalog_outbox_workers(),
                crate::application::catalog_read_model::CatalogOutboxWorkers::shutdown,
            )
            .push_some("webhooks", self.webhooks(), WebhookService::shutdown)
            .push_some(
                "scheduled_tasks",
                self.scheduled_tasks(),
                ScheduledTaskService::shutdown,
            )
            // Playback progress lives in memory between ticks, so the drain has to write it before
            // the database goes away.
            .push_some(
                "playback_progress",
                self.playback_progress(),
                PlaybackProgressService::shutdown,
            )
            // Retention purges delete rows, so they must not be mid-batch when the database closes.
            .push_some(
                "user_cleanup_worker",
                self.user_cleanup_worker(),
                UserCleanupWorker::shutdown,
            )
            // The session reaper stops HLS sessions, so it must finish before the HLS directories
            // and the database go away.
            .push_some(
                "web_playback",
                self.web_playback(),
                WebPlaybackSessionService::shutdown,
            )
            // The login-background refresh reads plugin results, so it must stop before the
            // plugins do.
            .push_some("plugins", self.plugins(), PluginService::shutdown)
            // The library watcher owns `notify` watcher threads; stopping it drops them with the
            // loop.
            .push_some(
                "library_watch",
                self.library_watch(),
                LibraryWatchService::shutdown,
            )
            .run()
            .await
    }

    /// Overrides the per-peer request budget (tests use a small value).
    pub fn with_request_rate_limit(mut self, limit: u32) -> Self {
        self.core.request_rate_limiter = crate::security::RequestRateLimiter::new(limit);
        self
    }

    /// Overrides the manual danmaku search budget (tests pin the window so `429` is deterministic).
    pub fn with_danmaku_search_rate_limit(
        mut self,
        limit: u32,
        window: std::time::Duration,
    ) -> Self {
        self.core.danmaku_search_rate_limiter =
            crate::security::DanmakuSearchRateLimiter::new(limit, window);
        self
    }

    /// Overrides the `/embywebsocket` resource limits (tests shrink them so a limit is observable
    /// without waiting for the production values).
    pub fn with_emby_websocket_limits(mut self, limits: EmbyWebsocketLimits) -> Self {
        self.core.emby_websocket_connections = WebsocketConnections::new(limits);
        self
    }

    /// Overrides the `/api/v1/ws` resource limits (tests shrink them so a budget or a timer is
    /// observable without waiting for the production values).
    pub fn with_lux_websocket_limits(mut self, limits: LuxWebsocketLimits) -> Self {
        self.core.lux_websocket_connections = LuxWebsocketConnections::new(limits);
        self
    }

    /// Asks every open realtime connection (`/embywebsocket`, `/api/v1/ws`, and Hexgate SSE
    /// `/api/hex/events`) to send its close frame and exit. Both endpoints watch the same signal
    /// (ADR-054 D10). Note: we only signal SSE shutdown here so Hexgate's main scheduler/runtime
    /// stays orderly until `shutdown_background_workers_checked()` drains it.
    pub fn signal_websocket_shutdown(&self) {
        self.core.websocket_shutdown.signal();
        if let Some(hexgate) = self.hexgate() {
            hexgate.signal_sse_shutdown();
        }
    }

    /// The Emby endpoint's historical name for [`Self::signal_websocket_shutdown`]; it trips the
    /// shared signal, so the Lux connections are told to close as well.
    pub fn signal_emby_websocket_shutdown(&self) {
        self.signal_websocket_shutdown();
    }

    /// Signals every open realtime connection to close and waits up to the production drain
    /// timeout for all of them to exit. Answers `false` when a connection outlived it.
    pub async fn shutdown_websocket_connections(&self) -> bool {
        self.signal_websocket_shutdown();
        let timeout = EMBY_WEBSOCKET_SHUTDOWN_DRAIN_TIMEOUT;
        // Both budgets are drained in parallel under the same bound.
        // `drain_lux_websocket_connections` is the Lux half of this path (and answers `false` when
        // one connection outlives `timeout`), so the shutdown chain and the test that pins the
        // timeout run the same code.
        let (emby, lux) = tokio::join!(
            self.core
                .emby_websocket_connections
                .wait_until_idle(timeout),
            self.drain_lux_websocket_connections(timeout),
        );
        emby && lux
    }

    /// Signals every open Emby WebSocket connection to close and waits up to the production
    /// drain timeout for them to exit. Answers `false` when a connection outlived it.
    pub async fn shutdown_emby_websocket_connections(&self) -> bool {
        self.signal_websocket_shutdown();
        self.drain_emby_websocket_connections(EMBY_WEBSOCKET_SHUTDOWN_DRAIN_TIMEOUT)
            .await
    }

    /// Waits up to `timeout` for every open Emby WebSocket connection to release its slot.
    /// Answers `false` when a connection outlived the timeout.
    pub async fn drain_emby_websocket_connections(&self, timeout: std::time::Duration) -> bool {
        self.core
            .emby_websocket_connections
            .wait_until_idle(timeout)
            .await
    }

    /// Waits up to `timeout` for every open Lux WebSocket connection to release its slot.
    /// Answers `false` when a connection outlived the timeout.
    pub async fn drain_lux_websocket_connections(&self, timeout: std::time::Duration) -> bool {
        self.core
            .lux_websocket_connections
            .wait_until_idle(timeout)
            .await
    }

    pub fn ready(
        config: Config,
        database: Database,
        setup: SetupService,
        auth: WebAuthService,
        emby_auth: EmbyAuthService,
    ) -> Self {
        Self::ready_with_proxy(config, database, setup, auth, emby_auth, None)
    }

    pub fn ready_with_proxy(
        config: Config,
        database: Database,
        setup: SetupService,
        auth: WebAuthService,
        emby_auth: EmbyAuthService,
        network_proxy_url: Option<String>,
    ) -> Self {
        Self::ready_with_proxy_and_image_config(
            config,
            database,
            setup,
            auth,
            emby_auth,
            network_proxy_url,
            crate::application::images::ImageDownloadConfig::default(),
        )
    }

    pub fn ready_with_proxy_and_image_config(
        config: Config,
        database: Database,
        setup: SetupService,
        auth: WebAuthService,
        emby_auth: EmbyAuthService,
        network_proxy_url: Option<String>,
        image_download_config: crate::application::images::ImageDownloadConfig,
    ) -> Self {
        let server_id = database.server_id().to_owned();
        let filmly_image_compat_mode = filmly_image_compat_mode_from_env_value(
            std::env::var("LUX_FILMLY_IMAGE_MODE").ok().as_deref(),
        );
        if filmly_image_compat_mode == FilmlyImageCompatMode::Compat {
            tracing::warn!(
                "LUX_FILMLY_IMAGE_MODE=compat serves untagged images without authentication; \
                 enable it only on a trusted network"
            );
        }
        let config_dir = config.config_dir.clone();
        let metadata_dir = crate::config::resolve_metadata_dir(
            &config_dir,
            crate::config::metadata_dir_override_from_env().as_deref(),
        );
        let log_store = LogStore::new(&config_dir);
        let user_avatars = UserAvatarService::new(config_dir.clone());
        let resources = ResourceMetrics::new();
        let image_variants = Arc::new(ImageVariantService::new(
            &config.config_dir,
            crate::application::settings::ImageVariantCacheSettings::default(),
        ));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let service = Arc::clone(&image_variants);
            let settings_database = database.clone();
            handle.spawn(async move {
                if let Ok(settings) =
                    crate::application::settings::read_media_strategy_settings(&settings_database)
                        .await
                {
                    service.apply_initial_settings(settings.images.variant_cache);
                }
                service.startup_scan();
            });
        }
        let database_setup = DatabaseSetupService::new(config.clone(), database.backend());
        let user_events = UserEventHub::new();
        let admin_events = AdminEventHub::new().with_user_events(user_events.clone());
        let web_playback = WebPlaybackSessionService::new(database.clone(), config_dir.clone());
        // Load the administrator transcoding policy before the first playback session so hardware
        // capability reporting matches what FFmpeg will actually be asked to use.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let service = web_playback.clone();
            handle.spawn(async move {
                // Load the policy and validate the hardware encoder before the first playback.
                service.refresh_hardware_status().await;
            });
        }
        let playback_progress = PlaybackProgressService::new(database.clone());
        // The periodic flush needs a runtime. Without one the request path still writes a merged
        // tick as soon as its window elapses and shutdown drains the rest, so nothing is lost.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let service = playback_progress.clone();
            handle.spawn(async move { service.spawn().await });
        }
        let access = MediaAccessService::new(database.clone());
        let libraries = LibraryService::new(database.clone());
        let catalog = CatalogService::new(database.clone(), access.clone())
            .with_read_model_mode(crate::application::catalog::ReadModelMode::from_env());
        let home = HomeService::new(catalog.clone(), libraries.clone());
        let image_writes = ImageWriteService::with_config_proxy_and_config_dir(
            database.clone(),
            image_download_config,
            network_proxy_url.clone(),
            config.config_dir.clone(),
        )
        .ok()
        .map(|service| {
            service
                .with_metadata_dir(metadata_dir.clone())
                .with_resource_metrics(resources.clone())
        });
        let library_covers =
            LibraryCoverService::new(database.clone(), config.config_dir.join("library-covers"))
                .with_metadata_directory(metadata_dir.clone());
        let people = PeopleService::new_with_proxy(config_dir.clone(), network_proxy_url.clone())
            .with_metadata_dir(metadata_dir.clone())
            .with_database(database.clone());
        let metadata_selection = image_writes.clone().map(|images| {
            MetadataSelectionService::with_config_dir(database.clone(), images, config_dir.clone())
                .with_metadata_dir(metadata_dir.clone())
                .with_people(people.clone())
                .with_home(home.clone())
        });
        let plugins = PluginService::new_with_proxy(
            database.clone(),
            config_dir.clone(),
            network_proxy_url.clone(),
        )
        .with_metadata_dir(metadata_dir.clone());
        let emby_migration = Arc::new(EmbyMigrationService::new(
            database.clone(),
            plugins.clone(),
            config_dir.clone(),
        ));
        let scraper = ScraperProvider::unconfigured();
        let scraper_resolver = ScraperResolver::new(database.clone(), plugins.clone());
        let collections = CollectionService::with_resolver(
            database.clone(),
            scraper.clone(),
            scraper_resolver.clone(),
        )
        .with_metadata_dir(metadata_dir.clone());
        let playlists =
            crate::application::playlists::PlaylistService::new(database.clone(), catalog.clone());
        let metadata_reidentify = MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            scraper.clone(),
            scraper_resolver.clone(),
            metadata_selection.clone(),
        )
        .with_admin_events(admin_events.clone())
        .with_resource_metrics(resources.clone());
        let image_candidates = ImageCandidateService::with_resolver(
            database.clone(),
            scraper.clone(),
            scraper_resolver.clone(),
        );
        let strm_probe = StrmProbeService::new(database.clone(), plugins.clone())
            .with_resource_metrics(resources.clone());
        let chapter_detection = ChapterDetectionService::new(database.clone(), plugins.clone());
        let webhooks = match WebhookService::new(database.clone(), config_dir.clone())
            .map(|service| service.with_plugins(plugins.clone()))
        {
            Ok(service) => Some(service),
            Err(error) => {
                tracing::error!(%error, "failed to initialize webhook notifications");
                None
            }
        };
        let metadata_reidentify = match webhooks.clone() {
            Some(webhooks) => metadata_reidentify.with_webhooks(webhooks),
            None => metadata_reidentify,
        };
        let local_nfo = LocalNfoMetadataStore::new(database.clone());
        let probe = MediaProbeService::new(database.clone(), FfprobeRunner::default())
            .with_resource_metrics(resources.clone())
            .with_nfo_writer(NfoWriteService::new_with_metadata_dir(
                database.clone(),
                metadata_dir.clone(),
            ));
        let embedded_subtitle = EmbeddedSubtitleService::new();
        let thumbnails =
            ThumbnailService::new(database.clone()).with_metadata_dir(metadata_dir.clone());
        let identity_merge_notify = Arc::new(tokio::sync::Notify::new());
        let scan_jobs = {
            let service = ScanJobService::new(database.clone())
                .with_admin_events(admin_events.clone())
                .with_user_events(user_events.clone())
                .with_log_store(log_store.clone())
                .with_resource_metrics(resources.clone())
                .with_home(home.clone())
                .with_identity_merge_notify(identity_merge_notify.clone());
            let service = service.with_library_covers(library_covers.clone());
            let service = service
                .with_strm_probe(strm_probe.clone())
                .with_people(people.clone())
                .with_nfo_store(local_nfo.clone())
                .with_metadata_dir(metadata_dir.clone());
            let service = match metadata_selection.clone() {
                Some(selection) => service.with_metadata_selection(selection),
                None => service,
            };
            let service = service.with_metadata_reidentify(metadata_reidentify.clone());
            match webhooks.clone() {
                Some(webhooks) => service.with_webhooks(webhooks),
                None => service,
            }
        };
        plugins.set_host_scan_trigger(Some(Arc::new(
            crate::application::plugins::host_api::ScanJobHostStrmTrigger::new(scan_jobs.clone()),
        )));
        plugins.set_host_metadata_searcher(Some(Arc::new(
            crate::application::plugins::host_api::ScraperHostMetadataSearcher::new(
                plugins.clone(),
            ),
        )));
        plugins.set_host_user_lifecycle(Some(Arc::new(
            crate::application::plugins::host_api::LuxHostUserLifecycleBridge::new(
                auth.user_store().clone(),
                plugins.clone(),
            ),
        )));
        if let Some(webhooks_service) = webhooks.clone() {
            plugins.set_host_notification_dispatcher(Some(Arc::new(
                crate::application::plugins::host_api::WebhookHostNotificationDispatcher::new(
                    webhooks_service,
                ),
            )));
        }
        plugins.set_host_runtime_config_reader(Some(Arc::new(
            crate::application::plugins::host_api::DatabaseHostRuntimeConfigReader::new(
                database.clone(),
            ),
        )));
        let danmaku = DanmakuService::new(database.clone())
            .with_plugins(plugins.clone())
            .with_metadata_dir(metadata_dir.clone())
            .with_resource_metrics(resources.clone());
        let library_deletion = crate::application::library_deletion::LibraryDeletionService::new(
            database.clone(),
            Some(scan_jobs.clone()),
            Some(plugins.clone()),
            Some(home.clone()),
        );
        let scheduled_tasks = ScheduledTaskService::new(
            database.clone(),
            plugins.clone(),
            strm_probe.clone(),
            Some(chapter_detection.clone()),
        )
        .with_library_services(
            scan_jobs.clone(),
            Some(metadata_reidentify.clone()),
            Some(probe.clone()),
            Some(thumbnails.clone()),
        )
        .with_library_covers(Some(library_covers.clone()))
        .with_danmaku(danmaku.clone())
        .with_ratings_sync(RatingsSyncService::new(
            database.clone(),
            plugins.clone(),
            NfoWriteService::new_with_metadata_dir(database.clone(), metadata_dir.clone()),
            scan_jobs.clone(),
        ))
        .with_library_deletion(library_deletion.clone());
        let global_collection_sync_worker = GlobalCollectionSyncWorker::start(database.clone());
        let catalog_outbox_workers =
            crate::application::catalog_read_model::CatalogOutboxWorkers::start(database.clone());
        let identity_merge_worker = IdentityMergeWorker::start(
            database.clone(),
            Some(home.clone()),
            Some(catalog.clone()),
            admin_events.clone(),
            config_dir.clone(),
            identity_merge_notify,
        );
        let core = CoreState {
            admin_health_probe_cache: AdminHealthProbeCache::default(),
            database: Some(database.clone()),
            trusted_proxy_cidrs: TrustedProxyCidrCache::default(),
            config_dir: Some(config_dir.clone()),
            metadata_dir: Some(metadata_dir.clone()),
            database_selection_required: false,
            restart_handle: None,
            setup_restart_delay: None,
            server_id,
            filmly_image_compat_mode,
            admin_events,
            user_events,
            resources,
            request_metrics: {
                // Background work reads the foreground p95 from these samples; the feedback is
                // opt-in, so this registration is inert unless it is enabled.
                let request_metrics = RequestMetrics::new();
                crate::application::background_work::install_foreground_request_metrics(
                    request_metrics.clone(),
                );
                request_metrics
            },
            remote_access: RemoteAccessPolicy,
            login_rate_limiter: LoginRateLimiter::default(),
            keyed_rate_limiter: KeyedRateLimiter::default(),
            request_rate_limiter: crate::security::RequestRateLimiter::default(),
            danmaku_search_rate_limiter: crate::security::DanmakuSearchRateLimiter::default(),
            emby_websocket_connections: WebsocketConnections::default(),
            lux_websocket_connections: LuxWebsocketConnections::default(),
            websocket_shutdown: WebsocketShutdown::default(),
        };
        // Built here (not in `start_realtime_watchers`) so the shutdown can reach its stop handle.
        let library_watch = LibraryWatchService::with_scan_jobs_and_metadata(
            database.clone(),
            scan_jobs.clone(),
            Some(metadata_reidentify.clone()),
        )
        .with_probe(Some(probe.clone()))
        .with_library_change_notifications(libraries.change_notifier());
        let discover = DiscoverChartsService::new(
            database.clone(),
            access.clone(),
            plugins.clone(),
            Some(config_dir.clone()),
            network_proxy_url.clone(),
        );
        let virtual_catalog = crate::application::virtual_catalog::VirtualCatalogService::new(
            database.clone(),
            catalog.clone(),
            discover.clone(),
        );
        let ready = ReadyServices {
            database_setup,
            setup,
            auth,
            emby_auth,
            admin_api_key: AdminApiKeyService::new(config_dir.clone(), database.clone()),
            database_diagnostics: DatabaseDiagnosticsService::new(database.clone()),
            libraries,
            catalog,
            discover,
            virtual_catalog,
            home,
            images: ImageService::new_with_metadata_dir(
                database.clone(),
                access.clone(),
                metadata_dir.clone(),
            ),
            image_variants,
            image_writes,
            image_candidates,
            library_covers,
            access,
            metadata_candidates: MetadataCandidateService::new(database.clone()),
            metadata_selection,
            metadata_writes: MetadataWriteService::new_with_metadata_dir(
                database.clone(),
                metadata_dir.clone(),
            ),
            downloads: Some(DownloadService::new(database.clone())),
            // STRM targets can be internal NAS services. This resolver is
            // deliberately outside the global proxy configuration.
            strm_playback: StrmPlaybackResolver::new().ok(),
            metadata_reidentify,
            deletion: match webhooks.clone() {
                Some(webhooks) => MediaDeleteService::new(database.clone()).with_webhooks(webhooks),
                None => MediaDeleteService::new(database.clone()),
            },
            item_merge: ItemMergeService::new(database.clone()),
            probe,
            embedded_subtitle,
            thumbnails,
            scan_jobs,
            strm_probe,
            chapter_detection,
            scheduled_tasks,
            library_deletion,
            webhooks,
            danmaku,
            plugins: plugins.clone(),
            emby_migration,
            scraper_resolver,
            scraper,
            collections,
            playlists,
            global_collection_sync_worker,
            catalog_outbox_workers,
            content_restriction_index_worker: None,
            identity_merge_worker,
            people,
            local_nfo,
            user_cleanup_worker: UserCleanupWorker::start(
                database.clone(),
                user_avatars.clone(),
                Some(config_dir.clone()),
            ),
            library_watch,
            user_avatars,
            ip_location: IpLocationService::new(plugins.clone()),
            web_playback,
            playback_progress,
            hexgate: None,
        };
        // One `Arc<ReadyServices>` is shared by every clone of the state, so handlers, background
        // workers, and plugins keep observing the same service instances.
        Self {
            core,
            ready: Some(Arc::new(ready)),
        }
    }

    #[doc(hidden)]
    pub fn with_restart_handle(mut self, restart_handle: RestartHandle) -> Self {
        self.core.restart_handle = Some(restart_handle);
        self
    }

    /// Overrides the delay between the `setup/complete` response and the restart request.
    #[doc(hidden)]
    pub fn with_setup_restart_delay(mut self, delay: std::time::Duration) -> Self {
        self.core.setup_restart_delay = Some(delay);
        self
    }

    /// Overrides the directory scanned for bundled default plugins during initial setup.
    #[doc(hidden)]
    pub fn with_bundled_plugins_dir(mut self, dir: PathBuf) -> Self {
        debug_assert!(
            self.ready.is_some(),
            "with_bundled_plugins_dir called on a state that is not ready"
        );
        if let Some(ready) = self.ready_services_mut() {
            ready.plugins = ready.plugins.clone().with_bundled_plugins_dir(dir);
        }
        self
    }

    /// Replaces the STRM playback resolver; only valid for a ready state.
    ///
    /// A state built through `Default` carries no services, so the override would be lost; debug
    /// builds fail loudly instead of silently ignoring it, release builds keep the handle unchanged.
    #[doc(hidden)]
    pub fn with_strm_playback_resolver(mut self, resolver: StrmPlaybackResolver) -> Self {
        debug_assert!(
            self.ready.is_some(),
            "with_strm_playback_resolver called on a state that is not ready"
        );
        if let Some(ready) = self.ready_services_mut() {
            ready.strm_playback = Some(resolver);
        }
        self
    }

    /// Replaces the embedded-subtitle executable; only valid for a ready state.
    ///
    /// A state built through `Default` carries no services, so the override would be lost; debug
    /// builds fail loudly instead of silently ignoring it, release builds keep the handle unchanged.
    #[doc(hidden)]
    pub fn with_embedded_subtitle_executable(mut self, executable: PathBuf) -> Self {
        debug_assert!(
            self.ready.is_some(),
            "with_embedded_subtitle_executable called on a state that is not ready"
        );
        if let Some(ready) = self.ready_services_mut() {
            ready.embedded_subtitle = EmbeddedSubtitleService::with_executable(executable);
        }
        self
    }

    /// Replaces the HLS executable; only valid for a ready state.
    ///
    /// A state built through `Default` carries no services, so the override would be lost; debug
    /// builds fail loudly instead of silently ignoring it, release builds keep the handle unchanged.
    #[doc(hidden)]
    pub fn with_hls_executable(mut self, executable: PathBuf) -> Self {
        debug_assert!(
            self.ready.is_some(),
            "with_hls_executable called on a state that is not ready"
        );
        if let Some(ready) = self.ready_services_mut() {
            // The service shares its HLS manager and start locks through `Arc`, so rebuilding it
            // from a clone keeps every other holder on the same instance.
            ready.web_playback = ready.web_playback.clone().with_hls_executable(executable);
        }
        self
    }

    pub fn with_scraper<T>(mut self, scraper: T) -> Self
    where
        T: Into<ScraperProvider>,
    {
        let Some(database) = self.core.database.clone() else {
            return self;
        };
        let config_dir = self.core.config_dir.clone();
        let metadata_dir = self.core.metadata_dir.clone();
        let admin_events = self.core.admin_events.clone();
        let resources = self.core.resources.clone();
        let Some(ready) = self.ready_services_mut() else {
            return self;
        };
        let scraper = scraper.into();
        ready.scraper = scraper.clone();
        let resolver = ready.scraper_resolver.clone();
        let mut collections =
            CollectionService::with_resolver(database.clone(), scraper.clone(), resolver.clone());
        if let Some(metadata_dir) = metadata_dir {
            collections = collections.with_metadata_dir(metadata_dir);
        } else if let Some(config_dir) = config_dir {
            collections = collections.with_config_dir(config_dir);
        }
        ready.collections = collections;
        ready.metadata_reidentify = MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            scraper.clone(),
            resolver.clone(),
            ready.metadata_selection.clone(),
        )
        .with_admin_events(admin_events)
        .with_resource_metrics(resources);
        ready.image_candidates = ImageCandidateService::with_resolver(database, scraper, resolver);
        self
    }

    pub async fn rebuild_people_index(&self) {
        let Some(service) = self.people() else {
            return;
        };
        service.schedule_person_index_rebuild();
    }

    pub async fn start_realtime_watchers(&self) {
        let Some(watch_service) = self.library_watch() else {
            return;
        };
        watch_service.spawn_managed();
    }

    pub async fn start_scheduled_tasks(&self) {
        if let Some(database) = self.core.database.as_ref() {
            crate::application::catalog_read_model::spawn_startup_catalog_read_model(
                database.clone(),
            );
            crate::application::catalog_read_model::spawn_startup_user_series_next(
                database.clone(),
            );
        }
        if let Some(plugins) = self.plugins()
            && let Err(error) = plugins.sync_media_info_scheduled_task().await
        {
            tracing::error!(%error, "failed to synchronize STRM scheduled task");
        }
        if let Some(plugins) = self.plugins()
            && let Err(error) = plugins.sync_chapter_detection_scheduled_tasks().await
        {
            tracing::error!(%error, "failed to synchronize chapter detection scheduled tasks");
        }
        if let Some(plugins) = self.plugins()
            && let Err(error) = plugins.sync_manifest_scheduled_tasks().await
        {
            tracing::error!(%error, "failed to synchronize manifest scheduled tasks");
        }
        if let Some(scheduled_tasks) = self.scheduled_tasks() {
            // Resume deletions that were queued before a restart before the loop starts,
            // so they do not depend on the first tick or on a scheduled plan running.
            scheduled_tasks.drain_queued_library_deletions().await;
            scheduled_tasks.spawn().await;
        }
    }

    pub async fn start_webhook_worker(&self) {
        if let Some(webhooks) = self.webhooks() {
            webhooks.spawn_worker().await;
        }
    }

    #[doc(hidden)]
    pub async fn invalidate_plugin_runtime_caches(&self) {
        if let Some(plugins) = self.plugins() {
            plugins.invalidate_all_runtime_caches().await;
        }
    }

    pub async fn start_database_diagnostics(&self) {
        if self.core.database_selection_required {
            return;
        }
        if let Some(service) = self.database_diagnostics() {
            service.start().await;
        }
    }

    pub async fn start_local_metadata_worker(&self) {
        if let Some(scan_jobs) = self.scan_jobs()
            && let Err(error) = scan_jobs.start_local_metadata_outbox_worker().await
        {
            tracing::error!(%error, "failed to start the local metadata outbox worker");
        }
    }

    pub fn start_content_restriction_index_worker(&mut self) {
        if self.core.database_selection_required
            || self.content_restriction_index_worker().is_some()
        {
            return;
        }
        let Some(database) = self.core.database.clone() else {
            return;
        };
        // Runs before the state is shared, so the `Arc` still has a single owner here.
        let Some(ready) = self.ready_services_mut() else {
            return;
        };
        ready.content_restriction_index_worker =
            Some(ContentRestrictionIndexWorker::start(database));
    }

    /// Requeues scraping that the previous shutdown cancelled mid-way. The
    /// jobs run one library at a time, so this returns immediately.
    pub fn resume_interrupted_metadata_scraping(&self) {
        if self.core.database_selection_required {
            return;
        }
        if let Some(metadata) = self.metadata_reidentify().cloned() {
            tokio::spawn(async move {
                if let Err(error) = metadata.resume_interrupted_metadata_jobs().await {
                    tracing::error!(%error, "failed to requeue interrupted metadata scraping");
                }
            });
        }
    }

    /// Requeues the first scans that the previous shutdown cancelled mid-way.
    ///
    /// Setup starts the first scan of the library it creates, and the restart request that follows
    /// the `201` cancels that scan with `SERVER_SHUTDOWN`. Without this step the new process would
    /// leave the library empty until the administrator triggers a scan by hand. Returns how many
    /// libraries were queued, so the caller can log it and tests can await the work directly.
    pub async fn resume_shutdown_interrupted_first_scans(&self) -> Result<usize, String> {
        if self.core.database_selection_required {
            return Ok(0);
        }
        let (Some(scan_jobs), Some(database)) =
            (self.scan_jobs().cloned(), self.core.database.as_ref())
        else {
            return Ok(0);
        };
        let workers = crate::application::admin_scan_jobs::ScanWorkerServices {
            probe: self.probe().cloned(),
            metadata: self.metadata_reidentify().cloned(),
            thumbnails: self.thumbnails().cloned(),
        };
        crate::application::admin_scan_jobs::resume_shutdown_interrupted_first_scans(
            database, &scan_jobs, workers,
        )
        .await
        .map(|recovery| recovery.resumed)
        .map_err(|error| error.to_string())
    }

    pub fn has_hexgate(&self) -> bool {
        self.hexgate().is_some()
    }

    pub fn with_hexgate(
        mut self,
        hexgate: crate::application::hexgate::EmbeddedHexgateHandle,
    ) -> Self {
        debug_assert!(
            self.ready.is_some(),
            "with_hexgate called on a state that is not ready"
        );
        let database = self.core.database.clone();
        let resources = self.core.resources.clone();
        let config_dir = self.core.config_dir.clone();
        let admin_events = self.core.admin_events.clone();
        if let Some(ready) = self.ready_services_mut() {
            if let Some(database) = database {
                crate::application::hexgate_bridges::wire_hexgate_bridges(
                    &hexgate,
                    database,
                    ready.scan_jobs.clone(),
                    resources,
                    ready.auth.user_store().clone(),
                    ready.user_avatars.clone(),
                    ready.admin_api_key.clone(),
                    config_dir,
                    admin_events,
                    Some(&ready.plugins),
                    ready.webhooks.as_ref(),
                );
            }
            ready.deletion.set_hexgate(Some(hexgate.clone()));
            ready.discover.set_hexgate(Some(hexgate.clone()));
            ready.virtual_catalog.set_hexgate(Some(hexgate.clone()));
            ready.ip_location.set_hexgate(Some(hexgate.clone()));
            ready.user_cleanup_worker.set_hexgate(Some(hexgate.clone()));
            if let Some(webhooks) = ready.webhooks.as_ref() {
                webhooks.set_hexgate(Some(hexgate.clone()));
            }
            ready.hexgate = Some(hexgate);
        }
        self
    }

    pub async fn start_embedded_hexgate(&mut self) -> Result<(), String> {
        if self.core.database_selection_required || self.hexgate().is_some() {
            return Ok(());
        }
        let Some(config_dir) = self.core.config_dir.clone() else {
            return Ok(());
        };
        let config =
            crate::application::hexgate::EmbeddedHexgateConfig::from_lux_config_dir(&config_dir);
        let handle = crate::application::hexgate::EmbeddedHexgateHandle::prepare(config).await?;
        let database = self.core.database.clone();
        let resources = self.core.resources.clone();
        let admin_events = self.core.admin_events.clone();
        if let Some(ready) = self.ready_services_mut() {
            if let Some(database) = database {
                crate::application::hexgate_bridges::wire_hexgate_bridges(
                    &handle,
                    database,
                    ready.scan_jobs.clone(),
                    resources,
                    ready.auth.user_store().clone(),
                    ready.user_avatars.clone(),
                    ready.admin_api_key.clone(),
                    Some(config_dir),
                    admin_events,
                    Some(&ready.plugins),
                    ready.webhooks.as_ref(),
                );
            }
            let legacy_webhook_key = {
                let raw = handle.state().config.read().system.webhook_api_key.clone();
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            if let Err(error) = ready
                .admin_api_key
                .import_legacy_keys(legacy_webhook_key.as_deref())
                .await
            {
                tracing::warn!(
                    event = "legacy_api_key_import_failed",
                    %error,
                    "failed to import legacy admin/webhook API keys into unified token store"
                );
            }
            crate::application::hexgate_bridges::migrate_legacy_hexgate_ban_states_to_lux(
                &handle,
                ready.auth.user_store(),
            )
            .await;
            handle.state().sync_host_tmdb_api_key().await;
            handle.state().sync_host_runtime_config().await;
            handle.start_background_tasks().await?;
            ready.deletion.set_hexgate(Some(handle.clone()));
            ready.discover.set_hexgate(Some(handle.clone()));
            ready.virtual_catalog.set_hexgate(Some(handle.clone()));
            ready.ip_location.set_hexgate(Some(handle.clone()));
            ready.user_cleanup_worker.set_hexgate(Some(handle.clone()));
            if let Some(webhooks) = ready.webhooks.as_ref() {
                webhooks.set_hexgate(Some(handle.clone()));
            }
            ready.hexgate = Some(handle);
        } else {
            handle.start_background_tasks().await?;
        }
        Ok(())
    }

    pub async fn reconcile_virtual_catalog_requests(&self) -> usize {
        if let Some(ready) = self.ready.as_ref() {
            ready.virtual_catalog.reconcile_fulfilled_requests().await
        } else {
            0
        }
    }

    pub fn require_database_selection(mut self) -> Self {
        self.core.database_selection_required = true;
        self
    }
}

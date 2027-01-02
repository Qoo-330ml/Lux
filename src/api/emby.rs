use super::*;
use axum::extract::DefaultBodyLimit;

#[path = "emby_credentials.rs"]
mod credentials;
pub(super) const NORMALIZED_CREDENTIAL_HEADER: &str = "x-lux-internal-emby-credential";

/// Upper bound for the JSON bodies of the Emby administrator media endpoints.
const EMBY_REMOTE_SEARCH_BODY_BYTES: usize = 64 * 1024;

/// Transport limit for Emby image uploads. Clients may send either the raw image or a Base64 text
/// body, so the route limit leaves room for the 4/3 encoding expansion plus 76-column CRLF line
/// breaks; the image services still enforce the decoded 5 MiB item/cover limit (and answer 413
/// when it is exceeded).
const EMBY_IMAGE_UPLOAD_BODY_BYTES: usize =
    crate::application::images::MAX_MANUAL_ITEM_IMAGE_BYTES as usize * 4 / 3 + 256 * 1024;

/// Transport limit for Emby Base64 subtitle uploads (`POST /Videos/{Id}/Subtitles`), sized for
/// the 4/3 Base64 expansion over `MAX_SUBTITLE_BYTES` plus JSON envelope and line-wrap overhead.
const EMBY_SUBTITLE_UPLOAD_BODY_BYTES: usize =
    lux_plugin_protocol::MAX_SUBTITLE_BYTES * 4 / 3 + 256 * 1024;

struct EmbyRouteBuilder {
    router: Router<ReadyAppState>,
    path_templates: Vec<String>,
}

impl EmbyRouteBuilder {
    fn new() -> Self {
        Self {
            router: Router::new(),
            path_templates: Vec::new(),
        }
    }

    fn route(mut self, path: &str, methods: axum::routing::MethodRouter<ReadyAppState>) -> Self {
        if self
            .path_templates
            .iter()
            .any(|registered| registered.eq_ignore_ascii_case(path))
        {
            // Two registrations for one path would silently drop a handler; make it visible.
            tracing::warn!(path, "duplicate Emby route registration was ignored");
            return self;
        }
        self.path_templates.push(path.to_owned());
        self.router = self.router.route(path, methods);
        self
    }

    fn finish(self) -> (Router<ReadyAppState>, Vec<String>) {
        (self.router, self.path_templates)
    }
}

/// Whether `path` is one of the routes a playback-only token may call. Re-exported for the
/// outer middleware, which sees requests that never reach this router.
pub(super) fn path_accepts_playback_token(token: &str, path: &str) -> bool {
    credentials::playback_token_may_call(token, path)
}

pub(super) fn api_routes() -> (Router<ReadyAppState>, Vec<String>) {
    // Discovery and password login do not consume token credentials.
    let (public_routes, public_path_templates) = EmbyRouteBuilder::new()
        .route("/System/Info/Public", get(emby_public_system_info))
        .route("/System/Ping", get(emby_ping).post(emby_ping))
        .route("/Branding/Configuration", get(emby_branding_configuration))
        .route("/Branding/Css", get(emby_branding_css))
        .route("/Branding/Css.css", get(emby_branding_css))
        .route("/Users/Public", get(emby_public_users))
        .route(
            "/Auth/Keys",
            get(emby_auth_keys)
                .post(emby_create_auth_key)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/Users/AuthenticateByName", post(emby_authenticate))
        .route(
            "/Users/{user_id}/Authenticate",
            post(emby_authenticate_user_id),
        )
        .finish();
    let (routes, path_templates) = EmbyRouteBuilder::new()
        .route("/System/Info", get(emby_system_info))
        .route("/System/Endpoint", get(emby_system_endpoint))
        .route("/System/Logs", get(emby_system_logs))
        .route("/System/Logs/{name}", get(emby_system_log_file))
        .route("/System/Logs/{name}/Lines", get(emby_system_log_lines))
        .route(
            "/System/ActivityLog/Entries",
            get(emby_activity_log_entries),
        )
        .route("/Auth/Keys/{key}", delete(emby_delete_auth_key))
        .route("/Auth/Keys/{key}/Delete", post(emby_delete_auth_key))
        .route(
            "/Playback/BitrateTest",
            get(emby_bitrate_test).head(emby_bitrate_test),
        )
        .route("/Devices", get(emby_devices).delete(emby_delete_device))
        .route("/Devices/Info", get(emby_device_info))
        .route("/Devices/Delete", post(emby_delete_device))
        .route("/Localization/Cultures", get(emby_localization_cultures))
        .route("/Localization/Countries", get(emby_localization_countries))
        .route(
            "/Localization/ParentalRatings",
            get(emby_localization_parental_ratings),
        )
        .route("/Localization/Options", get(emby_localization_options))
        .route("/FallbackFont/Fonts", get(emby_fallback_fonts))
        .route("/FallbackFont/Fonts/{name}", get(emby_fallback_font_file))
        .route(
            "/DisplayPreferences/{display_preferences_id}",
            get(emby_display_preferences)
                .post(emby_update_display_preferences)
                .layer(DefaultBodyLimit::max(
                    crate::auth::users::MAX_EMBY_DISPLAY_PREFERENCES_BYTES,
                )),
        )
        .route("/Users", get(emby_users))
        .route("/Users/Query", get(emby_query_users))
        .route("/Users/New", post(emby_create_user))
        .route("/Collections", post(emby_create_collection))
        .route(
            "/Collections/{collection_id}/Items",
            post(emby_add_collection_items).delete(emby_remove_collection_items),
        )
        .route(
            "/Collections/{collection_id}/Items/Delete",
            post(emby_remove_collection_items),
        )
        .route(
            "/Playlists",
            post(emby_create_playlist).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Playlists/{playlist_id}",
            post(emby_update_playlist).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Playlists/{playlist_id}/Items",
            get(emby_playlist_items)
                .post(emby_add_playlist_items)
                .delete(emby_remove_playlist_items),
        )
        .route(
            "/Playlists/{playlist_id}/Items/Delete",
            post(emby_remove_playlist_items).delete(emby_remove_playlist_items),
        )
        .route(
            "/Playlists/{playlist_id}/Items/{item_id}/Move/{new_index}",
            post(emby_move_playlist_item),
        )
        .route("/Library/VirtualFolders", get(emby_library_virtual_folders))
        .route(
            "/Library/SelectableMediaFolders",
            get(emby_library_selectable_media_folders),
        )
        .route("/Library/MediaFolders", get(emby_library_media_folders))
        .route(
            "/Library/Media/Updated",
            post(emby_media_updated).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/ScheduledTasks", get(emby_scheduled_tasks))
        .route("/ScheduledTasks/{task_id}", get(emby_scheduled_task))
        .route(
            "/ScheduledTasks/Running/{task_id}",
            post(emby_run_scheduled_task).delete(emby_stop_scheduled_task),
        )
        .route("/Persons", get(emby_persons))
        .route("/Genres", get(emby_genres))
        .route("/Genres/{name}", get(emby_genre_detail))
        .route("/Studios", get(emby_studios))
        .route("/Studios/{name}", get(emby_studio_detail))
        .route("/Years", get(emby_years))
        .route("/Years/{year}", get(emby_year_detail))
        .route("/OfficialRatings", get(emby_official_ratings))
        .route("/Tags", get(emby_tags))
        .route("/Tags/{name}", get(emby_tag_detail))
        .route("/Persons/{person_id}", get(emby_person))
        .route(
            "/Users/{user_id}",
            get(emby_user)
                .post(emby_update_user)
                .delete(emby_delete_user),
        )
        .route("/Users/Me", get(emby_current_user))
        .route("/Users/{user_id}/Policy", post(emby_update_user_policy))
        .route(
            "/Users/{user_id}/Configuration",
            post(emby_update_user_configuration).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Users/{user_id}/GroupingOptions",
            get(emby_user_grouping_options),
        )
        .route("/Users/{user_id}/Password", post(emby_update_user_password))
        .route(
            "/Users/{user_id}/Images/{image_type}",
            get(emby_user_avatar)
                .head(emby_user_avatar_head)
                .post(emby_update_user_avatar)
                .delete(emby_delete_user_avatar)
                .layer(DefaultBodyLimit::max(MAX_USER_AVATAR_BYTES as usize)),
        )
        .route(
            "/Users/{user_id}/Images/{image_type}/{image_index}",
            get(emby_user_avatar_at_index)
                .head(emby_user_avatar_at_index_head)
                .post(emby_update_user_avatar_at_index)
                .delete(emby_delete_user_avatar_at_index)
                .layer(DefaultBodyLimit::max(MAX_USER_AVATAR_BYTES as usize)),
        )
        .route("/Users/{user_id}/Views", get(emby_user_views))
        .route("/Users/{user_id}/Suggestions", get(emby_user_suggestions))
        .route("/Users/{user_id}/Items/Root", get(emby_user_root))
        .route("/Users/{user_id}/Items/Resume", get(emby_user_resume))
        .route("/Users/{user_id}/Items/Latest", get(emby_user_latest))
        .route("/Users/{user_id}/Items/NextUp", get(emby_user_next_up))
        .route("/Users/{user_id}/Items", get(emby_user_items))
        .route("/Users/{user_id}/Items/{item_id}", get(emby_user_item))
        .route(
            "/Users/{user_id}/Items/{item_id}/UserData",
            get(emby_get_user_item_data)
                .post(emby_update_user_item_data)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Users/{user_id}/Items/{item_id}/SpecialFeatures",
            get(emby_item_special_features),
        )
        .route(
            "/Users/{user_id}/Items/{item_id}/LocalTrailers",
            get(emby_item_local_trailers),
        )
        .route(
            "/Users/{user_id}/Items/{item_id}/Intros",
            get(emby_item_intros),
        )
        .route(
            "/Persons/{person_id}/Images/{image_type}",
            get(emby_person_image).head(emby_person_image),
        )
        .route(
            "/Persons/{person_id}/Images/{image_type}/{image_index}",
            get(emby_person_image_at_index).head(emby_person_image_at_index),
        )
        .route("/Movies/Recommendations", get(emby_movies_recommendations))
        .route("/Shows/NextUp", get(emby_shows_next_up))
        .route("/Shows/Upcoming", get(emby_shows_upcoming))
        .route("/Shows/{series_id}/Seasons", get(emby_show_seasons))
        .route("/Shows/{series_id}/Episodes", get(emby_show_episodes))
        .route("/Items", get(emby_items))
        .route("/Items/Latest", get(emby_items_latest))
        .route("/Items/Counts", get(emby_items_counts))
        .route("/Items/Filters", get(emby_items_filters))
        .route("/Items/Filters2", get(emby_items_filters2))
        .route("/Items/Prefixes", get(emby_items_prefixes))
        .route("/Items/Root", get(emby_items_root))
        .route("/Search/Hints", get(emby_search_hints))
        .route(
            "/Items/SyncMediaInfo",
            post(emby_sync_media_info).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Items/{item_id}",
            get(emby_item)
                .head(emby_item)
                .post(emby_update_item)
                .delete(emby_delete_item),
        )
        // Yamby deletes through the legacy `/Items/{Id}/Delete` suffix.
        .route("/Items/{item_id}/Delete", delete(emby_delete_item))
        .route("/Items/{item_id}/Ancestors", get(emby_item_ancestors))
        .route("/Items/{item_id}/Similar", get(emby_item_similar))
        .route("/Items/{item_id}/ThemeMedia", get(emby_item_theme_media))
        .route("/Items/{item_id}/ThemeSongs", get(emby_item_theme_songs))
        .route("/Items/{item_id}/ThemeVideos", get(emby_item_theme_videos))
        .route("/Items/{item_id}/Images", get(emby_list_item_images))
        .route(
            "/Items/{item_id}/ExternalIdInfos",
            get(emby_item_external_id_infos),
        )
        .route(
            "/Items/RemoteSearch/{search_type}",
            post(emby_remote_search).layer(DefaultBodyLimit::max(EMBY_REMOTE_SEARCH_BODY_BYTES)),
        )
        .route(
            "/Items/RemoteSearch/Apply/{item_id}",
            post(emby_remote_search_apply)
                .layer(DefaultBodyLimit::max(EMBY_REMOTE_SEARCH_BODY_BYTES)),
        )
        .route("/Items/{item_id}/RemoteImages", get(emby_remote_images))
        .route(
            "/Items/{item_id}/RemoteImages/Download",
            post(emby_remote_image_download)
                .layer(DefaultBodyLimit::max(EMBY_REMOTE_SEARCH_BODY_BYTES)),
        )
        .route(
            "/Items/{item_id}/RemoteSearch/Subtitles/{subtitle_key}",
            get(emby_remote_search_subtitles).post(emby_download_remote_subtitle),
        )
        .route(
            "/Items/{item_id}/Images/{image_type}/{image_index}/Delete",
            delete(emby_delete_item_image),
        )
        .route("/Items/{item_id}/Refresh", post(emby_refresh_item))
        .route("/Library/Refresh", post(emby_refresh_library))
        .route("/Items/{item_id}/Children", get(emby_collection_children))
        .route(
            "/MediaSegments/{item_id}",
            get(hexgate_mount::emby_media_segments),
        )
        .route("/api/danmu/{item_id}", get(emby_danmaku_info))
        .route("/api/danmu/{item_id}/raw", get(emby_danmaku_raw))
        .route(
            "/Items/{item_id}/Images/{image_type}",
            get(emby_image)
                .head(emby_image)
                .post(emby_update_person_or_library_image)
                .layer(DefaultBodyLimit::max(EMBY_IMAGE_UPLOAD_BODY_BYTES)),
        )
        // Clients that address an image by index upload and delete through the same path; uploads
        // replace that Backdrop/Fanart slot in place (single-slot types only accept index 0), and
        // deletes select that stored row. Keeping the body limit identical to the unindexed route
        // lets both spellings accept the same payloads.
        .route(
            "/Items/{item_id}/Images/{image_type}/{image_index}",
            get(emby_image_at_index)
                .head(emby_image_at_index)
                .post(emby_update_person_or_library_image_at_index)
                .delete(emby_delete_item_image)
                .layer(DefaultBodyLimit::max(EMBY_IMAGE_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/Videos/ActiveEncodings",
            delete(emby_delete_active_encodings),
        )
        .route(
            "/Videos/ActiveEncodings/Delete",
            post(emby_delete_active_encodings),
        )
        .route(
            "/Videos/MergeVersions",
            post(emby_merge_versions).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Videos/{item_id}/AlternateSources",
            delete(emby_split_alternate_sources),
        )
        .route(
            "/Videos/{item_id}/AlternateSources/Delete",
            post(emby_split_alternate_sources),
        )
        .route(
            "/Videos/{item_id}/AdditionalParts",
            get(emby_video_additional_parts),
        )
        .route(
            "/Videos/{item_id}/Subtitles",
            post(emby_upload_video_subtitle)
                .layer(DefaultBodyLimit::max(EMBY_SUBTITLE_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/Videos/{item_id}/{media_source_id}/Subtitles/{stream_index}/Stream",
            get(emby_subtitle_with_source).head(emby_subtitle_with_source),
        )
        .route(
            "/Videos/{item_id}/{media_source_id}/Subtitles/{stream_index}/Stream.{format}",
            get(emby_subtitle_with_source_and_format).head(emby_subtitle_with_source_and_format),
        )
        .route(
            "/Videos/{item_id}/original.strm",
            get(emby_stream).head(emby_stream),
        )
        .route(
            "/Items/{item_id}/Subtitles/{stream_index}/Stream",
            get(emby_subtitle_without_source).head(emby_subtitle_without_source),
        )
        .route(
            "/Items/{item_id}/Subtitles/{stream_index}/Stream.{format}",
            get(emby_subtitle_without_source_and_format)
                .head(emby_subtitle_without_source_and_format),
        )
        .route(
            "/Videos/{item_id}/stream",
            get(emby_stream).head(emby_stream),
        )
        .route(
            "/Videos/{item_id}/stream.{container}",
            get(emby_stream_with_container).head(emby_stream_with_container),
        )
        .route(
            "/Videos/{item_id}/{media_source_id}/stream",
            get(emby_stream_with_source).head(emby_stream_with_source),
        )
        .route(
            "/Videos/{item_id}/{media_source_id}/stream.{container}",
            get(emby_stream_with_source_and_container).head(emby_stream_with_source_and_container),
        )
        .route(
            "/Videos/{item_id}/master.m3u8",
            get(emby_transcoding_master).head(emby_transcoding_master),
        )
        .route(
            "/Videos/{item_id}/transcoding/{session_id}/{asset}",
            get(emby_transcoding_asset).head(emby_transcoding_asset),
        )
        .route(
            "/Items/{item_id}/PlaybackInfo",
            get(emby_playback_info).post(emby_playback_info),
        )
        .route(
            "/Items/{item_id}/Download",
            get(emby_download).head(emby_download),
        )
        .route("/Sessions", get(emby_sessions))
        .route(
            "/Sessions/Capabilities",
            post(emby_session_capabilities).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/Sessions/Capabilities/Full",
            post(emby_session_capabilities).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/Sessions/Playing", post(emby_playing))
        .route("/Sessions/Playing/Progress", post(emby_playing_progress))
        .route(
            "/Sessions/Playing/Ping",
            post(emby_playing_ping).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/Sessions/Playing/Stopped", post(emby_playing_stopped))
        .route(
            "/Sessions/{session_id}/Playing/Stop",
            post(emby_stop_session),
        )
        .route(
            "/Sessions/{session_id}/Message",
            post(emby_session_message).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/Users/{user_id}/Items/{item_id}/HideFromResume",
            post(emby_hide_from_resume).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/Users/{user_id}/PlayedItems/{item_id}",
            post(emby_mark_played).delete(emby_unmark_played),
        )
        .route("/Users/{user_id}/FavoriteItems", get(emby_user_favorites))
        .route(
            "/Users/{user_id}/FavoriteItems/{item_id}",
            post(emby_mark_favorite).delete(emby_unmark_favorite),
        )
        .route("/Sessions/Logout", post(emby_logout))
        // Yamby (and Emby clients with a server-status page) connect here for the realtime
        // session list and scan state. Registered on both mounts like every other Emby route, so
        // `/embywebsocket` and `/emby/embywebsocket` (any casing) both answer.
        .route("/embywebsocket", get(emby_websocket))
        .finish();
    let routes = routes
        .route_layer(middleware::from_fn(credentials::normalize_credentials))
        .merge(public_routes);
    let mut path_templates = path_templates;
    path_templates.extend(public_path_templates);
    (routes, path_templates)
}

use super::*;

struct EnsuredEpisodeHierarchy {
    episode_id: String,
    created_items: usize,
    episode_created: bool,
}

impl LibraryScanner {
    pub(in crate::application::scanner) async fn scan_episode_file(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        generation: &str,
    ) -> Result<ScanReport, ScannerError> {
        self.scan_episode_file_with_provider_cache(
            library_id_text,
            root,
            root_path,
            path,
            generation,
            None,
        )
        .await
    }

    pub(super) async fn scan_episode_file_with_provider_cache(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        generation: &str,
        mut refreshed_series: Option<&mut HashSet<String>>,
    ) -> Result<ScanReport, ScannerError> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(ScanReport::default());
        };
        let Some(parsed) = parse_episode_filename(file_name) else {
            return Ok(ScanReport::default());
        };
        let is_strm = is_strm_file(path);
        let strm_target = if is_strm {
            Some(read_strm_target(path).await?)
        } else {
            None
        };
        let external_url = strm_target
            .as_ref()
            .and_then(|target| target.value.as_deref());
        let strm_target_kind = strm_target.as_ref().map(strm_target_kind_name);
        let relative_path = path
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?
            .to_owned();
        let metadata = fs::metadata(path)
            .await
            .map_err(|source| ScannerError::Io {
                path: path.to_owned(),
                source,
            })?;
        let size = i64::try_from(metadata.len())
            .map_err(|_| ScannerError::FileSizeOverflow(path.to_owned()))?;
        let modified_at = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
            .unwrap_or(0);
        let (device, inode) = file_identity(&metadata);
        let existing_entry = self
            .database
            .find_filesystem_entry(&root.id, &relative_path)
            .await?;
        let mut existing_entry = existing_entry;
        let device = device.and_then(|value| i64::try_from(value).ok());
        let inode = inode.and_then(|value| i64::try_from(value).ok());
        if existing_entry.is_none()
            && let Some(matched_device) = device
            && let Some(matched_inode) = inode
            && let Some(entry) = self
                .database
                .find_filesystem_entry_by_inode(
                    library_id_text,
                    &root.id,
                    matched_device,
                    matched_inode,
                    &relative_path,
                )
                .await?
        {
            let fingerprint = budgeted_file_fingerprint(
                path,
                relative_path.clone(),
                size,
                modified_at,
                u64::try_from(matched_device).ok(),
                u64::try_from(matched_inode).ok(),
            )
            .await?;
            self.database
                .move_filesystem_entry(FilesystemEntryMove {
                    entry_id: &entry.id,
                    library_root_id: &root.id,
                    relative_path: &relative_path,
                    size,
                    modified_at,
                    device: Some(matched_device),
                    inode: Some(matched_inode),
                    fingerprint: &fingerprint,
                    generation,
                })
                .await?;
            existing_entry = Some(entry);
        }
        let fingerprint = existing_entry
            .as_ref()
            .filter(|entry| {
                scan_fingerprint_matches_observation(
                    entry,
                    &relative_path,
                    size,
                    modified_at,
                    device.and_then(|value| u64::try_from(value).ok()),
                    inode.and_then(|value| u64::try_from(value).ok()),
                )
            })
            .and_then(|entry| entry.fingerprint.clone());
        let fingerprint = match fingerprint {
            Some(fingerprint) => fingerprint,
            None => {
                budgeted_file_fingerprint(
                    path,
                    relative_path.clone(),
                    size,
                    modified_at,
                    device.and_then(|value| u64::try_from(value).ok()),
                    inode.and_then(|value| u64::try_from(value).ok()),
                )
                .await?
            }
        };
        let hierarchy = episode_hierarchy(&relative_path, &parsed);
        let series_identity = format!("series:{}:{}", root.id, hierarchy.series_path);
        let season_identity = format!("{series_identity}:season:{}", hierarchy.season_number);
        let episode_identity = Self::episode_identity_key(root, &hierarchy, &parsed);
        if let Some(existing_item_id) = existing_entry
            .as_ref()
            .and_then(|entry| entry.item_id.as_deref())
            && existing_entry
                .as_ref()
                .and_then(|entry| entry.item_identity_key.as_deref())
                != Some(episode_identity.as_str())
        {
            self.database
                .repair_episode_hierarchy_identities(
                    existing_item_id,
                    &series_identity,
                    &season_identity,
                    &episode_identity,
                )
                .await?;
        }
        let fingerprint_unchanged = existing_entry
            .as_ref()
            .is_some_and(|entry| entry.fingerprint.as_deref() == Some(fingerprint.as_slice()));
        let episode_is_current = fingerprint_unchanged
            && existing_entry
                .as_ref()
                .and_then(|entry| entry.item_identity_key.as_deref())
                == Some(episode_identity.as_str());
        let should_refresh_series_provider_ids = episode_is_current
            && !hierarchy.provider_ids.is_empty()
            && existing_entry.as_ref().is_some_and(|entry| {
                entry
                    .series_provider_ids_json
                    .as_deref()
                    .is_none_or(|value| value.is_empty() || value == "{}")
            })
            && refreshed_series
                .as_ref()
                .is_none_or(|series| !series.contains(&series_identity));
        if should_refresh_series_provider_ids {
            let series_provider_ids_json = provider_ids_json(&hierarchy.provider_ids);
            if let Some(series_provider_ids_json) = series_provider_ids_json.as_deref() {
                self.database
                    .update_local_provider_ids_for_identity_if_empty(
                        &series_identity,
                        series_provider_ids_json,
                    )
                    .await?;
            }
            if let Some(series) = refreshed_series.as_mut() {
                series.insert(series_identity.clone());
            }
        }
        if episode_is_current && let Some(existing_entry) = existing_entry.as_ref() {
            if is_strm {
                self.database
                    .update_media_source_strm_target(
                        &existing_entry.id,
                        strm_target_kind,
                        external_url,
                    )
                    .await?;
            }
            self.database
                .mark_filesystem_entry_seen(&existing_entry.id, generation, device, inode)
                .await?;
            return Ok(ScanReport {
                discovered_files: 1,
                skipped_files: 1,
                ..ScanReport::default()
            });
        }

        let ensured = self
            .ensure_episode_hierarchy(library_id_text, root, &relative_path, &parsed, &hierarchy)
            .await?;
        if let Some(existing_entry) = existing_entry
            .as_ref()
            .filter(|entry| entry.item_id.is_some())
        {
            let hierarchy_changed = self
                .database
                .reassign_media_source_item(&existing_entry.id, &ensured.episode_id)
                .await?;
            self.database
                .update_media_source_variant_labels(
                    &existing_entry.id,
                    hierarchy.source_edition_name(&parsed).as_deref(),
                    parsed.quality_label.as_deref(),
                )
                .await?;
            if fingerprint_unchanged {
                if is_strm {
                    self.database
                        .update_media_source_strm_target(
                            &existing_entry.id,
                            strm_target_kind,
                            external_url,
                        )
                        .await?;
                }
                self.database
                    .mark_filesystem_entry_seen(&existing_entry.id, generation, device, inode)
                    .await?;
                return Ok(ScanReport {
                    discovered_files: 1,
                    created_items: ensured.created_items,
                    changed_files: usize::from(hierarchy_changed),
                    skipped_files: 1,
                    ..ScanReport::default()
                });
            }
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &existing_entry.id,
                    size,
                    modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            self.database
                .reset_media_probe_for_filesystem_entry(&existing_entry.id, size)
                .await?;
            if is_strm {
                self.database
                    .update_media_source_strm_target(
                        &existing_entry.id,
                        strm_target_kind,
                        external_url,
                    )
                    .await?;
            }
            return Ok(ScanReport {
                discovered_files: 1,
                created_items: ensured.created_items,
                changed_files: 1,
                ..ScanReport::default()
            });
        }

        let entry_id = if let Some(orphan_entry) = existing_entry {
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &orphan_entry.id,
                    size,
                    modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            orphan_entry.id
        } else {
            let entry_id = FilesystemEntryId::new().to_string();
            self.database
                .insert_filesystem_entry(NewFilesystemEntry {
                    id: &entry_id,
                    library_root_id: &root.id,
                    relative_path: &relative_path,
                    entry_kind: "FILE",
                    size,
                    modified_at,
                    device,
                    inode,
                    fingerprint: &fingerprint,
                    last_seen_generation: generation,
                })
                .await?;
            entry_id
        };
        let source_id = SourceId::new().to_string();
        let container = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        self.database
            .insert_media_source(NewMediaSource {
                id: &source_id,
                item_id: &ensured.episode_id,
                source_kind: if is_strm { "STRM_URL" } else { "LOCAL_FILE" },
                filesystem_entry_id: &entry_id,
                edition_name: hierarchy.source_edition_name(&parsed).as_deref(),
                quality_label: parsed.quality_label.as_deref(),
                container: &container,
                size,
                external_url,
                strm_target_kind,
                is_default: ensured.episode_created,
            })
            .await?;
        Ok(ScanReport {
            discovered_files: 1,
            created_items: ensured.created_items,
            created_sources: 1,
            ..ScanReport::default()
        })
    }

    pub(in crate::application::scanner) async fn scan_unresolved_file(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        generation: &str,
    ) -> Result<ScanReport, ScannerError> {
        self.scan_plain_file(library_id_text, root, root_path, path, generation, false)
            .await
    }

    pub(in crate::application::scanner) async fn scan_home_video_file(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        generation: &str,
    ) -> Result<ScanReport, ScannerError> {
        self.scan_plain_file(library_id_text, root, root_path, path, generation, true)
            .await
    }

    async fn scan_plain_file(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        generation: &str,
        home_video: bool,
    ) -> Result<ScanReport, ScannerError> {
        let is_strm = is_strm_file(path);
        let strm_target = if is_strm {
            Some(read_strm_target(path).await?)
        } else {
            None
        };
        let external_url = strm_target
            .as_ref()
            .and_then(|target| target.value.as_deref());
        let strm_target_kind = strm_target.as_ref().map(strm_target_kind_name);
        let relative_path = path
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?
            .to_owned();
        let metadata = fs::metadata(path)
            .await
            .map_err(|source| ScannerError::Io {
                path: path.to_owned(),
                source,
            })?;
        let size = i64::try_from(metadata.len())
            .map_err(|_| ScannerError::FileSizeOverflow(path.to_owned()))?;
        let modified_at = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
            .unwrap_or(0);
        let (device, inode) = file_identity(&metadata);
        let device = device.and_then(|value| i64::try_from(value).ok());
        let inode = inode.and_then(|value| i64::try_from(value).ok());
        let existing_entry = self
            .database
            .find_filesystem_entry(&root.id, &relative_path)
            .await?;
        let fingerprint = existing_entry
            .as_ref()
            .filter(|entry| {
                scan_fingerprint_matches_observation(
                    entry,
                    &relative_path,
                    size,
                    modified_at,
                    device.and_then(|value| u64::try_from(value).ok()),
                    inode.and_then(|value| u64::try_from(value).ok()),
                )
            })
            .and_then(|entry| entry.fingerprint.clone());
        let fingerprint = match fingerprint {
            Some(fingerprint) => fingerprint,
            None => {
                budgeted_file_fingerprint(
                    path,
                    relative_path.clone(),
                    size,
                    modified_at,
                    device.and_then(|value| u64::try_from(value).ok()),
                    inode.and_then(|value| u64::try_from(value).ok()),
                )
                .await?
            }
        };
        if let Some(existing_entry) = existing_entry
            .as_ref()
            .filter(|entry| entry.item_id.is_some())
        {
            if existing_entry.fingerprint.as_deref() == Some(fingerprint.as_slice()) {
                let expected_parent_identity =
                    movie_parent_folder_identity(&root.id, &relative_path);
                if existing_entry.parent_identity_key.as_deref()
                    != expected_parent_identity.as_deref()
                    && let Some(item_id) = existing_entry.item_id.as_deref()
                {
                    self.database
                        .repair_movie_parent_folder(
                            library_id_text,
                            &root.id,
                            &relative_path,
                            item_id,
                        )
                        .await?;
                }
                if is_strm {
                    self.database
                        .update_media_source_strm_target(
                            &existing_entry.id,
                            strm_target_kind,
                            external_url,
                        )
                        .await?;
                }
                self.database
                    .mark_filesystem_entry_seen(&existing_entry.id, generation, device, inode)
                    .await?;
                return Ok(ScanReport {
                    discovered_files: 1,
                    skipped_files: 1,
                    ..ScanReport::default()
                });
            }
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &existing_entry.id,
                    size,
                    modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            self.database
                .reset_media_probe_for_filesystem_entry(&existing_entry.id, size)
                .await?;
            if is_strm {
                self.database
                    .update_media_source_strm_target(
                        &existing_entry.id,
                        strm_target_kind,
                        external_url,
                    )
                    .await?;
            }
            return Ok(ScanReport {
                discovered_files: 1,
                changed_files: 1,
                ..ScanReport::default()
            });
        }
        let file_name = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(if home_video { "Video" } else { "Unresolved" });
        let title = clean_hierarchy_title(file_name);
        let title = if title.is_empty() {
            if home_video {
                "Video".to_owned()
            } else {
                "Unresolved".to_owned()
            }
        } else {
            title
        };
        let sort_title = title.to_lowercase();
        let identity_key = format!(
            "{}:{}:{}",
            if home_video { "video" } else { "unresolved" },
            root.id,
            relative_path
        );
        let (item_id, created_item) = if let Some(existing_item) = self
            .database
            .find_media_item_by_identity(&identity_key)
            .await?
        {
            self.database.restore_media_item(&existing_item.id).await?;
            (existing_item.id, false)
        } else {
            let item_id = ItemId::new().to_string();
            self.database
                .insert_hierarchy_item(NewHierarchyItem {
                    id: &item_id,
                    library_id: library_id_text,
                    item_type: if home_video { "VIDEO" } else { "UNRESOLVED" },
                    parent_id: None,
                    series_id: None,
                    season_number: None,
                    episode_number: None,
                    absolute_number: None,
                    title: &title,
                    sort_title: &sort_title,
                    original_title: Some(&title),
                    production_year: None,
                    provider_ids_json: None,
                    identification_status: if home_video {
                        "LOCAL_CONFIRMED"
                    } else {
                        "PENDING"
                    },
                    identity_key: &identity_key,
                })
                .await?;
            (item_id, true)
        };
        let entry_id = if let Some(orphan_entry) = existing_entry {
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &orphan_entry.id,
                    size,
                    modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            orphan_entry.id
        } else {
            let entry_id = FilesystemEntryId::new().to_string();
            self.database
                .insert_filesystem_entry(NewFilesystemEntry {
                    id: &entry_id,
                    library_root_id: &root.id,
                    relative_path: &relative_path,
                    entry_kind: "FILE",
                    size,
                    modified_at,
                    device,
                    inode,
                    fingerprint: &fingerprint,
                    last_seen_generation: generation,
                })
                .await?;
            entry_id
        };
        let source_id = SourceId::new().to_string();
        let container = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        self.database
            .insert_media_source(NewMediaSource {
                id: &source_id,
                item_id: &item_id,
                source_kind: if is_strm { "STRM_URL" } else { "LOCAL_FILE" },
                filesystem_entry_id: &entry_id,
                edition_name: None,
                quality_label: None,
                container: &container,
                size,
                external_url,
                strm_target_kind,
                is_default: true,
            })
            .await?;
        self.database
            .repair_movie_parent_folder(library_id_text, &root.id, &relative_path, &item_id)
            .await?;
        Ok(ScanReport {
            discovered_files: 1,
            created_items: usize::from(created_item),
            created_sources: 1,
            ..ScanReport::default()
        })
    }

    async fn find_or_adopt_hierarchy_item(
        &self,
        item: &NewHierarchyItem<'_>,
        legacy_identity: Option<&str>,
    ) -> Result<Option<String>, ScannerError> {
        if let Some(existing) = self
            .database
            .find_media_item_by_identity(item.identity_key)
            .await?
        {
            self.database
                .update_unconfirmed_hierarchy_item(
                    &existing.id,
                    item.title,
                    item.sort_title,
                    item.original_title,
                    item.production_year,
                    item.provider_ids_json,
                )
                .await?;
            self.database.restore_media_item(&existing.id).await?;
            return Ok(Some(existing.id));
        }
        if let Some(legacy_identity) = legacy_identity
            && let Some(existing) = self
                .database
                .find_media_item_by_identity(legacy_identity)
                .await?
            && self
                .database
                .adopt_media_item_identity(&existing.id, item.identity_key)
                .await?
        {
            self.database
                .update_unconfirmed_hierarchy_item(
                    &existing.id,
                    item.title,
                    item.sort_title,
                    item.original_title,
                    item.production_year,
                    item.provider_ids_json,
                )
                .await?;
            self.database.restore_media_item(&existing.id).await?;
            return Ok(Some(existing.id));
        }
        Ok(None)
    }

    async fn ensure_hierarchy_item(
        &self,
        item: NewHierarchyItem<'_>,
        legacy_identity: Option<&str>,
    ) -> Result<(String, bool), ScannerError> {
        if let Some(existing_id) = self
            .find_or_adopt_hierarchy_item(&item, legacy_identity)
            .await?
        {
            return Ok((existing_id, false));
        }
        let id = item.id.to_owned();
        self.database.insert_hierarchy_item(item).await?;
        Ok((id, true))
    }

    pub(super) fn episode_identity_key(
        root: &StoredLibraryRoot,
        hierarchy: &EpisodeHierarchy,
        parsed: &ParsedEpisodeFilename,
    ) -> String {
        Self::episode_identity_key_for_root(&root.id, hierarchy, parsed)
    }

    pub(super) fn episode_identity_key_for_root(
        root_id: &str,
        hierarchy: &EpisodeHierarchy,
        parsed: &ParsedEpisodeFilename,
    ) -> String {
        let edition_key = parsed
            .edition_name
            .as_deref()
            .unwrap_or("standard")
            .to_ascii_lowercase();
        format!(
            "episode:{}:{}:season:{}:episode:{}:edition:{}",
            root_id, hierarchy.series_path, hierarchy.season_number, parsed.episode, edition_key
        )
    }

    async fn ensure_episode_hierarchy(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        relative_path: &str,
        parsed: &ParsedEpisodeFilename,
        hierarchy: &EpisodeHierarchy,
    ) -> Result<EnsuredEpisodeHierarchy, ScannerError> {
        let series_sort_title = hierarchy.series_title.to_lowercase();
        let series_identity = format!("series:{}:{}", root.id, hierarchy.series_path);
        let legacy_series_identity = legacy_series_identity(root, hierarchy);
        let series_provider_ids_json = provider_ids_json(&hierarchy.provider_ids);
        let series_new_id = ItemId::new().to_string();
        let (series_id, series_created) = self
            .ensure_hierarchy_item(
                NewHierarchyItem {
                    id: &series_new_id,
                    library_id: library_id_text,
                    item_type: "SERIES",
                    parent_id: None,
                    series_id: None,
                    season_number: None,
                    episode_number: None,
                    absolute_number: None,
                    title: &hierarchy.series_title,
                    sort_title: &series_sort_title,
                    original_title: Some(&hierarchy.series_title),
                    production_year: hierarchy.production_year.map(i64::from),
                    provider_ids_json: series_provider_ids_json.as_deref(),
                    identification_status: "PENDING",
                    identity_key: &series_identity,
                },
                legacy_series_identity.as_deref(),
            )
            .await?;
        let season_title = if hierarchy.season_number == 0 {
            "Specials".to_owned()
        } else {
            format!("Season {:02}", hierarchy.season_number)
        };
        let season_identity = format!("{series_identity}:season:{}", hierarchy.season_number);
        let season_sort_title = season_title.to_lowercase();
        let season_new_id = ItemId::new().to_string();
        let legacy_season_identity = legacy_series_identity
            .as_deref()
            .map(|identity| format!("{identity}:season:{}", hierarchy.season_number));
        let season_item = NewHierarchyItem {
            id: &season_new_id,
            library_id: library_id_text,
            item_type: "SEASON",
            parent_id: Some(&series_id),
            series_id: Some(&series_id),
            season_number: Some(i64::from(hierarchy.season_number)),
            episode_number: None,
            absolute_number: None,
            title: &season_title,
            sort_title: &season_sort_title,
            original_title: Some(&season_title),
            production_year: None,
            provider_ids_json: None,
            identification_status: "PENDING",
            identity_key: &season_identity,
        };
        let (season_id, season_created) = if let Some(existing_id) = self
            .find_or_adopt_hierarchy_item(&season_item, legacy_season_identity.as_deref())
            .await?
        {
            (existing_id, false)
        } else if !series_created
            && let Some(existing_id) = self
                .database
                .find_existing_season_for_series(&series_id, i64::from(hierarchy.season_number))
                .await?
        {
            self.database.restore_media_item(&existing_id).await?;
            (existing_id, false)
        } else {
            self.database.insert_hierarchy_item(season_item).await?;
            (season_new_id, true)
        };
        let episode_identity = Self::episode_identity_key(root, hierarchy, parsed);
        let episode_title = parsed.title.clone();
        let episode_sort_title = episode_title.to_lowercase();
        let episode_new_id = ItemId::new().to_string();
        let legacy_episode_identity = format!("episode:{}:{}", root.id, relative_path);
        let episode_item = NewHierarchyItem {
            id: &episode_new_id,
            library_id: library_id_text,
            item_type: "EPISODE",
            parent_id: Some(&season_id),
            series_id: Some(&series_id),
            season_number: Some(i64::from(hierarchy.season_number)),
            episode_number: Some(i64::from(parsed.episode)),
            absolute_number: parsed.absolute_number.map(i64::from),
            title: &episode_title,
            sort_title: &episode_sort_title,
            original_title: Some(&episode_title),
            production_year: None,
            provider_ids_json: None,
            identification_status: "PENDING",
            identity_key: &episode_identity,
        };
        let (episode_id, episode_created) = if let Some(existing_id) = self
            .find_or_adopt_hierarchy_item(&episode_item, Some(&legacy_episode_identity))
            .await?
        {
            (existing_id, false)
        } else if !season_created
            && let Some(existing_id) = self
                .database
                .find_existing_episode_for_season_from_other_identity(
                    &season_id,
                    i64::from(parsed.episode),
                    &episode_identity,
                )
                .await?
        {
            self.database.restore_media_item(&existing_id).await?;
            (existing_id, false)
        } else {
            self.database.insert_hierarchy_item(episode_item).await?;
            (episode_new_id, true)
        };
        Ok(EnsuredEpisodeHierarchy {
            episode_id,
            created_items: usize::from(series_created)
                + usize::from(season_created)
                + usize::from(episode_created),
            episode_created,
        })
    }
}

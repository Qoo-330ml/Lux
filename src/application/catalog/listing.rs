use super::*;

impl CatalogService {
    /// Switch the read model for this service *and* for its library page warm-up.
    ///
    /// The cache owns the warm-up service and is shared through an `Arc`, so this is the single
    /// place that keeps the request path and the background refresh on the same source.
    pub fn with_read_model_mode(mut self, mode: ReadModelMode) -> Self {
        self.read_model_mode = mode;
        self.library_page_cache.set_read_model_mode(mode);
        self
    }

    /// True once the full rebuild watermark exists. Cached after the first positive answer.
    pub(super) async fn read_model_ready(&self) -> bool {
        if self.read_model_ready.load(Ordering::Relaxed) {
            return true;
        }
        let ready = matches!(
            self.database
                .catalog_consumer(&catalog_items_consumer())
                .await,
            Ok(Some(_))
        );
        if ready {
            self.read_model_ready.store(true, Ordering::Relaxed);
        }
        ready
    }

    pub fn new(database: Database, access: MediaAccessService) -> Self {
        let search_flights = SearchFlightRegistry::new();
        let read_model_ready = Arc::new(AtomicBool::new(false));
        let library_page_cache = LibraryPageCache::new(
            database.clone(),
            access.clone(),
            search_flights.clone(),
            read_model_ready.clone(),
        );
        Self {
            database,
            access,
            library_page_cache,
            search_flights,
            recommendation_compute_lock: Arc::new(Mutex::new(())),
            read_model_mode: ReadModelMode::Off,
            read_model_ready,
        }
    }

    #[cfg(test)]
    pub(crate) fn recommendation_compute_lock(&self) -> Arc<Mutex<()>> {
        self.recommendation_compute_lock.clone()
    }

    pub(crate) fn invalidate_library_pages(&self) {
        self.library_page_cache.invalidate();
    }

    /// The permission change counters the playback access cache already stamps its entries with.
    ///
    /// The home snapshot cache reads them too, so any write that changes which libraries or items a
    /// user may see invalidates that user's cached home without a second, forgettable call site.
    pub(crate) fn access_change_epochs(&self) -> &crate::storage::AccessChangeEpochs {
        self.database.access_changes()
    }

    pub async fn list_global_collection_cards(
        &self,
        principal: AccessPrincipal,
        offset: i64,
        limit: i64,
    ) -> Result<GlobalCollectionPage, CatalogError> {
        self.list_global_collection_cards_ordered(principal, offset, limit, false)
            .await
    }

    /// Counts the global collections the principal can see without building any card.
    pub async fn count_global_collection_cards(
        &self,
        principal: AccessPrincipal,
    ) -> Result<i64, CatalogError> {
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.count_global_collection_cards_with_restrictions(
            principal,
            content_restrictions.as_ref(),
        )
        .await
    }

    /// Counts the visible global collections with already resolved content restrictions.
    ///
    /// Listings that batch user access snapshots already hold the restrictions, so they can skip
    /// the extra per-user restriction lookup.
    pub(crate) async fn count_global_collection_cards_with_restrictions(
        &self,
        principal: AccessPrincipal,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<i64, CatalogError> {
        Ok(self
            .database
            .count_visible_global_collections_with_restrictions(
                &principal.user_id_string(),
                principal.bypasses_library_access(),
                None,
                content_restrictions,
            )
            .await?)
    }

    pub async fn list_recent_global_collection_cards(
        &self,
        principal: AccessPrincipal,
        offset: i64,
        limit: i64,
    ) -> Result<GlobalCollectionPage, CatalogError> {
        self.list_global_collection_cards_ordered(principal, offset, limit, true)
            .await
    }

    async fn list_global_collection_cards_ordered(
        &self,
        principal: AccessPrincipal,
        offset: i64,
        limit: i64,
        recently_updated_first: bool,
    ) -> Result<GlobalCollectionPage, CatalogError> {
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let (stored_cards, total) = if recently_updated_first {
            self.database
                .list_recent_global_collection_cards_page_with_restrictions(
                    &principal.user_id_string(),
                    principal.bypasses_library_access(),
                    offset,
                    limit,
                    content_restrictions.as_ref(),
                )
                .await?
        } else {
            self.database
                .list_global_collection_cards_page_with_restrictions(
                    &principal.user_id_string(),
                    principal.bypasses_library_access(),
                    offset,
                    limit,
                    content_restrictions.as_ref(),
                )
                .await?
        };
        let item_ids = stored_cards
            .iter()
            .map(|card| card.item_id.clone())
            .collect::<Vec<_>>();
        if item_ids.is_empty() {
            return Ok(GlobalCollectionPage {
                cards: Vec::new(),
                total,
                offset,
                limit,
            });
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&item_ids),
            self.database.list_catalog_details_by_ids(&item_ids),
        )?;
        let mut items_by_id = assemble_items(rows)
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut cards = Vec::with_capacity(stored_cards.len());
        for stored in stored_cards {
            let Some(mut item) = items_by_id.remove(&stored.item_id) else {
                continue;
            };
            if let Some(detail) = details.get(&stored.item_id) {
                apply_catalog_detail(&mut item, detail);
            }
            if item.poster_image_tag.is_none() {
                item.poster_image_tag = stored.poster_image_tag;
            }
            cards.push(GlobalCollectionCard {
                item,
                member_count: stored.member_count,
                poster_item_id: stored.poster_item_id,
            });
        }
        Ok(GlobalCollectionPage {
            cards,
            total,
            offset,
            limit,
        })
    }

    pub async fn find_global_collection_card(
        &self,
        principal: AccessPrincipal,
        collection_item_id: &str,
    ) -> Result<Option<GlobalCollectionCard>, CatalogError> {
        let Some(mut item) = self.find_item(principal, collection_item_id).await? else {
            return Ok(None);
        };
        if item.library_id != GLOBAL_COLLECTION_LIBRARY_ID || item.item_type != "BOX_SET" {
            return Ok(None);
        }
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let (member_ids, member_count) = self
            .database
            .list_global_collection_member_ids_page_with_restrictions(
                collection_item_id,
                &principal.user_id_string(),
                principal.bypasses_library_access(),
                0,
                1,
                content_restrictions.as_ref(),
            )
            .await?;
        if member_count == 0 {
            return Ok(None);
        }
        let mut poster_item_id = None;
        if item.poster_image_tag.is_none() && !member_ids.is_empty() {
            let work_sources = self
                .global_collection_sources_for_works(
                    principal,
                    &member_ids,
                    content_restrictions.as_ref(),
                )
                .await?;
            if let Some(source) = work_sources.first().and_then(|work| {
                work.copies
                    .iter()
                    .find(|copy| copy.poster_image_tag.is_some())
            }) {
                item.poster_image_tag = source.poster_image_tag.clone();
                poster_item_id = Some(source.item_id.clone());
            }
        } else if item.poster_image_tag.is_some() {
            poster_item_id = Some(item.id.clone());
        }
        Ok(Some(GlobalCollectionCard {
            item,
            member_count,
            poster_item_id,
        }))
    }

    pub async fn list_global_collection_members(
        &self,
        principal: AccessPrincipal,
        collection_item_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<GlobalCollectionMembersPage, CatalogError> {
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let (member_ids, total) = self
            .database
            .list_global_collection_member_ids_page_with_restrictions(
                collection_item_id,
                &principal.user_id_string(),
                principal.bypasses_library_access(),
                offset,
                limit,
                content_restrictions.as_ref(),
            )
            .await?;
        if total == 0 {
            return Err(CatalogError::AccessDenied);
        }
        let (mut page, work_sources) = tokio::try_join!(
            self.catalog_page_from_ids(member_ids.clone(), total, offset, limit),
            self.global_collection_sources_for_works(
                principal,
                &member_ids,
                content_restrictions.as_ref(),
            ),
        )?;
        let mut sources_by_work = work_sources
            .into_iter()
            .map(|work| (work.work_item_id.clone(), work))
            .collect::<HashMap<_, _>>();
        let mut members = Vec::with_capacity(page.items.len());
        for item in page.items.drain(..) {
            let source_group = sources_by_work.remove(&item.id);
            members.push(GlobalCollectionMember {
                item,
                sources: source_group
                    .as_ref()
                    .map(|group| group.copies.clone())
                    .unwrap_or_default(),
                preferred_source_item_id: source_group
                    .as_ref()
                    .and_then(|group| group.preferred_source_item_id.clone()),
                preferred_media_source_id: source_group
                    .and_then(|group| group.preferred_media_source_id),
            });
        }
        Ok(GlobalCollectionMembersPage {
            members,
            total: page.total,
            offset,
            limit,
        })
    }

    pub async fn global_collection_playback_sources(
        &self,
        principal: AccessPrincipal,
        work_item_id: &str,
    ) -> Result<Option<GlobalCollectionPlaybackSources>, CatalogError> {
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let work_sources = self
            .global_collection_sources_for_works(
                principal,
                &[work_item_id.to_owned()],
                content_restrictions.as_ref(),
            )
            .await?;
        let Some(work_sources) = work_sources.into_iter().next() else {
            return Ok(None);
        };
        let copy_item_ids = work_sources
            .copies
            .iter()
            .map(|copy| copy.item_id.clone())
            .collect::<Vec<_>>();
        let mut items_by_id = self.find_items(principal, &copy_item_ids).await?;
        let mut copies = Vec::with_capacity(work_sources.copies.len());
        for source_copy in work_sources.copies {
            let Some(mut item) = items_by_id.remove(&source_copy.item_id) else {
                continue;
            };
            let available_source_ids = source_copy
                .versions
                .iter()
                .map(|version| version.id.as_str())
                .collect::<HashSet<_>>();
            item.media_sources
                .retain(|source| available_source_ids.contains(source.id.as_str()));
            if !item.media_sources.is_empty() {
                copies.push(item);
            }
        }
        let preferred_source_item_id = work_sources
            .preferred_source_item_id
            .filter(|preferred_id| copies.iter().any(|item| item.id == *preferred_id));
        let preferred_media_source_id =
            work_sources.preferred_media_source_id.filter(|source_id| {
                copies.iter().any(|item| {
                    item.media_sources
                        .iter()
                        .any(|source| source.id == *source_id)
                })
            });
        Ok(Some(GlobalCollectionPlaybackSources {
            copies,
            preferred_source_item_id,
            preferred_media_source_id,
        }))
    }

    pub async fn set_global_collection_source_preference(
        &self,
        principal: AccessPrincipal,
        collection_item_id: &str,
        work_item_id: &str,
        source_item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<(), CatalogError> {
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let saved = self
            .database
            .set_global_collection_source_preference_with_restrictions(
                crate::storage::GlobalCollectionSourcePreference {
                    user_id: &principal.user_id_string(),
                    is_admin: principal.bypasses_library_access(),
                    collection_item_id,
                    work_item_id,
                    source_item_id,
                    media_source_id,
                },
                content_restrictions.as_ref(),
            )
            .await?;
        if saved {
            Ok(())
        } else {
            Err(CatalogError::AccessDenied)
        }
    }

    pub(super) async fn global_collection_sources_for_works(
        &self,
        principal: AccessPrincipal,
        work_item_ids: &[String],
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<GlobalCollectionWorkSources>, CatalogError> {
        let stored_sources = self
            .database
            .list_global_collection_sources_for_works_with_restrictions(
                work_item_ids,
                &principal.user_id_string(),
                principal.bypasses_library_access(),
                content_restrictions,
            )
            .await?;
        let mut groups = Vec::<GlobalCollectionWorkSources>::new();
        let mut group_indices = HashMap::<String, usize>::new();
        let mut copy_indices = HashMap::<(String, String), usize>::new();
        for source in stored_sources {
            let work_index = match group_indices.get(&source.work_item_id).copied() {
                Some(index) => index,
                None => {
                    let index = groups.len();
                    group_indices.insert(source.work_item_id.clone(), index);
                    groups.push(GlobalCollectionWorkSources {
                        work_item_id: source.work_item_id.clone(),
                        copies: Vec::new(),
                        preferred_source_item_id: None,
                        preferred_media_source_id: None,
                    });
                    index
                }
            };
            let group = &mut groups[work_index];
            if let Some(preferred_source_item_id) = source.preferred_source_item_id.clone() {
                group.preferred_source_item_id = Some(preferred_source_item_id);
                group.preferred_media_source_id = source.preferred_media_source_id.clone();
            }
            let copy_key = (source.work_item_id.clone(), source.source_item_id.clone());
            let copy_index = match copy_indices.get(&copy_key).copied() {
                Some(index) => index,
                None => {
                    let index = group.copies.len();
                    copy_indices.insert(copy_key, index);
                    group.copies.push(GlobalCollectionSourceCopy {
                        item_id: source.source_item_id.clone(),
                        library_id: source.library_id.clone(),
                        library_name: source.library_name.clone(),
                        title: source.title.clone(),
                        poster_image_tag: source.poster_image_tag.clone(),
                        versions: Vec::new(),
                    });
                    index
                }
            };
            if let Some(id) = source.media_source_id {
                let version = GlobalCollectionSourceVersion {
                    id,
                    edition_name: source.edition_name,
                    quality_label: source.quality_label,
                    container: source.container,
                };
                let versions = &mut group.copies[copy_index].versions;
                if !versions.iter().any(|existing| existing.id == version.id) {
                    versions.push(version);
                }
            }
        }
        Ok(groups)
    }

    pub async fn count_item_types(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        is_favorite: Option<bool>,
    ) -> Result<CatalogItemCounts, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let principal_user_id = principal.user_id_string();
        let (counts, global_collection_count) = tokio::try_join!(
            self.database.count_catalog_item_types(
                &library_ids,
                user_id,
                is_favorite,
                content_restrictions.as_ref(),
            ),
            self.database
                .count_visible_global_collections_with_restrictions(
                    &principal_user_id,
                    principal.bypasses_library_access(),
                    is_favorite,
                    content_restrictions.as_ref(),
                ),
        )?;
        Ok(CatalogItemCounts {
            movie_count: counts.movie_count,
            series_count: counts.series_count,
            video_count: counts.video_count,
            episode_count: counts.episode_count,
            box_set_count: counts.box_set_count + global_collection_count,
            item_count: counts.item_count + global_collection_count,
        })
    }

    pub(crate) async fn count_library_root_items(
        &self,
        library_ids: &[String],
    ) -> Result<HashMap<String, CatalogItemCounts>, CatalogError> {
        let counts = self
            .database
            .count_catalog_root_items_by_library(library_ids)
            .await?;
        Ok(counts
            .into_iter()
            .map(|(library_id, count)| {
                (
                    library_id,
                    CatalogItemCounts {
                        movie_count: count.movie_count,
                        series_count: count.series_count,
                        video_count: count.video_count,
                        episode_count: count.episode_count,
                        box_set_count: count.box_set_count,
                        item_count: count.item_count,
                    },
                )
            })
            .collect())
    }

    pub(crate) async fn list_unplayed_episode_counts(
        &self,
        user_id: &str,
        item_ids: &[String],
    ) -> Result<HashMap<String, i64>, CatalogError> {
        Ok(self
            .database
            .list_unplayed_episode_counts(user_id, item_ids)
            .await?)
    }

    pub async fn list_library_items(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let Some(library) = self.database.find_library(library_id).await? else {
            return Err(CatalogError::LibraryNotFound);
        };
        if !library.is_enabled {
            return Err(CatalogError::LibraryNotFound);
        }
        if !self.access.can_view_library(principal, library_id).await? {
            return Err(CatalogError::AccessDenied);
        }
        let (total, rows) = tokio::try_join!(
            self.database.count_catalog_items(Some(library_id)),
            self.database.list_catalog_rows(
                Some(library_id),
                offset,
                limit,
                crate::storage::CatalogRowProjection::Full,
            ),
        )?;
        let mut items = assemble_items(rows);
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.populate_episode_counts(&mut items, content_restrictions.as_ref())
            .await?;
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    pub async fn list_library_items_filtered_shared(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        filter: &CatalogFilter,
        offset: i64,
        limit: i64,
    ) -> Result<Arc<CatalogPage>, CatalogError> {
        self.list_library_items_in_scope_with_projection_shared(
            principal,
            library_id,
            filter,
            None,
            offset,
            limit,
            CatalogItemProjection::Full,
        )
        .await
    }

    pub async fn list_library_items_filtered(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        filter: &CatalogFilter,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_library_items_in_scope(principal, library_id, filter, None, offset, limit)
            .await
    }

    pub async fn list_library_items_in_scope(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        filter: &CatalogFilter,
        parent_scope: Option<CatalogParentScope>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_library_items_in_scope_with_projection(
            principal,
            library_id,
            filter,
            parent_scope,
            offset,
            limit,
            CatalogItemProjection::Full,
        )
        .await
    }

    /// Library page with an explicit DTO projection, returning a shared `Arc<CatalogPage>` so
    /// read-only HTTP handlers serve cached pages without deep-cloning every item.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_library_items_in_scope_with_projection_shared(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        filter: &CatalogFilter,
        parent_scope: Option<CatalogParentScope>,
        offset: i64,
        limit: i64,
        projection: CatalogItemProjection,
    ) -> Result<Arc<CatalogPage>, CatalogError> {
        let Some(library) = self.database.find_library(library_id).await? else {
            return Err(CatalogError::LibraryNotFound);
        };
        if !library.is_enabled {
            return Err(CatalogError::LibraryNotFound);
        }
        if !self.access.can_view_library(principal, library_id).await? {
            return Err(CatalogError::AccessDenied);
        }
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let request = LibraryPageRequest {
            principal,
            library_id: library_id.to_owned(),
            filter: filter.clone(),
            parent_scope,
            offset,
            limit,
            content_restrictions,
            projection,
        };
        self.library_page_cache.get_or_load(self, request).await
    }

    /// Library page with an explicit DTO projection.
    ///
    /// A [`CatalogItemProjection::Card`] page is read with the summary row projection: the grid
    /// renders the item columns, the image tags and the preferred source duration, so the
    /// per-source stream rows are not read at all. Cached pages keep the projection in their key,
    /// so a card page can never be served to a full-projection request.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_library_items_in_scope_with_projection(
        &self,
        principal: AccessPrincipal,
        library_id: &str,
        filter: &CatalogFilter,
        parent_scope: Option<CatalogParentScope>,
        offset: i64,
        limit: i64,
        projection: CatalogItemProjection,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_library_items_in_scope_with_projection_shared(
            principal,
            library_id,
            filter,
            parent_scope,
            offset,
            limit,
            projection,
        )
        .await
        .map(|page| (*page).clone())
    }

    /// Sort key supported by the read-model slice. `None` means the filter set is not covered yet
    /// and both `shadow` and `on` fall back to the authoritative query.
    fn read_model_sort(
        &self,
        query: &CatalogFilterQuery<'_>,
    ) -> Option<crate::storage::ReadModelSort> {
        if query.library_ids.len() != 1
            || query.person_id.is_some()
            || query.media_source_ids.is_some()
            || query.provider_id_equals.is_some()
            || !query.years.is_empty()
            || !query.genre_keys.is_empty()
            || !query.studio_keys.is_empty()
            || query.is_played.is_some()
            || query.is_favorite.is_some()
            || query.is_resumable.is_some()
            || query.min_date_last_saved.is_some()
            || query.metadata_pending
            || query.parent_id_scope.is_some()
            || query.content_restrictions.is_some()
        {
            return None;
        }
        match query.sort_by {
            StorageCatalogSort::Name | StorageCatalogSort::SortName => {
                Some(crate::storage::ReadModelSort::SortTitle)
            }
            StorageCatalogSort::DateCreated => {
                Some(crate::storage::ReadModelSort::EffectiveAddedAt)
            }
            StorageCatalogSort::Rating => Some(crate::storage::ReadModelSort::Rating),
            StorageCatalogSort::ProductionYear => {
                Some(crate::storage::ReadModelSort::ProductionYear)
            }
            StorageCatalogSort::PremiereDate => None,
        }
    }

    async fn compare_read_model_page(
        &self,
        query: &CatalogFilterQuery<'_>,
        rows: &[StoredCatalogRow],
        total: i64,
    ) {
        let Some(sort) = self.read_model_sort(query) else {
            return;
        };
        let limit = if query.include_total {
            query.limit
        } else {
            query.limit.saturating_add(1)
        };
        // The legacy query joins sources/streams, so one item can appear on several rows.
        let mut seen = std::collections::HashSet::new();
        let legacy = rows
            .iter()
            .map(|row| row.item_id.as_str())
            .filter(|item_id| seen.insert(*item_id))
            .collect::<Vec<_>>();
        match self
            .database
            .shadow_catalog_library_page(&crate::storage::ReadModelPageQuery {
                library_id: &query.library_ids[0],
                item_types: query.item_types,
                excluded_item_types: query.excluded_item_types,
                sort,
                descending: query.descending,
                offset: query.offset,
                limit,
                include_total: query.include_total,
            })
            .await
        {
            Ok((ids, shadow_total)) => {
                let shadow = ids.iter().map(String::as_str).collect::<Vec<_>>();
                if legacy != shadow {
                    tracing::warn!(
                        library_id = %query.library_ids[0],
                        legacy_count = legacy.len(),
                        shadow_count = shadow.len(),
                        "catalog read-model shadow page differs"
                    );
                }
                if query.include_total && total != shadow_total {
                    tracing::warn!(
                        library_id = %query.library_ids[0],
                        legacy_total = total,
                        shadow_total,
                        "catalog read-model shadow total differs"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "catalog read-model shadow query failed");
            }
        }
    }

    /// Thresholds of the continue-watching decision used by `Filters=IsResumable`.
    ///
    /// The settings read is skipped unless the filter asks for it, so ordinary list requests keep
    /// their existing query count. `home_resume_settings` is the same read `Items/Resume` uses, so
    /// the filter cannot drift into a second set of thresholds.
    async fn resume_thresholds(
        &self,
        user_id: &str,
        is_resumable: bool,
    ) -> Result<Option<ResumeThresholds>, CatalogError> {
        if !is_resumable {
            return Ok(None);
        }
        let (played_percent, minimum_ticks) = self.database.home_resume_settings(user_id).await?;
        Ok(Some(ResumeThresholds {
            played_percent,
            minimum_ticks,
        }))
    }

    pub(super) async fn load_library_page(
        &self,
        request: &LibraryPageRequest,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = vec![request.library_id.clone()];
        let user_id = request.principal.user_id_string();
        let filter = &request.filter;
        let is_resumable = self
            .resume_thresholds(&user_id, filter.is_resumable)
            .await?;
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types: &filter.item_types,
            excluded_item_types: &filter.excluded_item_types,
            item_ids: filter.item_ids.as_deref(),
            person_id: filter.person_id.as_deref(),
            media_source_ids: filter.media_source_ids.as_deref(),
            provider_id_equals: filter.provider_id_equals.as_deref(),
            years: &filter.years,
            genre_keys: &filter.genre_keys,
            studio_keys: &filter.studio_keys,
            is_played: filter.is_played,
            is_favorite: filter.is_favorite,
            is_resumable,
            min_date_last_saved: filter.min_date_last_saved,
            metadata_pending: filter.metadata_pending,
            parent_id_scope: request.parent_scope.as_ref().map(|scope| match scope {
                CatalogParentScope::Root => None,
                CatalogParentScope::Item(item_id) => Some(item_id.as_str()),
            }),
            content_restrictions: request.content_restrictions.as_ref(),
            sort_by: match filter.sort_by {
                CatalogSort::Name => StorageCatalogSort::Name,
                CatalogSort::SortName => StorageCatalogSort::SortName,
                CatalogSort::DateCreated => StorageCatalogSort::DateCreated,
                CatalogSort::PremiereDate => StorageCatalogSort::PremiereDate,
                CatalogSort::ProductionYear => StorageCatalogSort::ProductionYear,
                CatalogSort::Rating => StorageCatalogSort::Rating,
            },
            descending: filter.descending,
            include_total: filter.include_total,
            offset: request.offset,
            limit: request.limit,
        };
        let extra = CatalogExtraFilter {
            tag_keys: &filter.tag_keys,
            official_ratings: &filter.official_ratings,
            person_ids: &filter.person_ids,
            person_names: &filter.person_names,
            name_starts_with: filter.name_starts_with.as_deref(),
            name_starts_with_or_greater: filter.name_starts_with_or_greater.as_deref(),
            name_less_than: filter.name_less_than.as_deref(),
        };
        if !extra.is_empty() {
            let (ids, total) = self
                .database
                .list_filtered_item_ids_with_extra(&query, &extra)
                .await?;
            let mut by_id = self.find_items(request.principal, &ids).await?;
            let mut items = ids
                .into_iter()
                .filter_map(|id| by_id.remove(&id))
                .collect::<Vec<_>>();
            return if filter.include_total {
                Ok(CatalogPage::new(
                    items,
                    total,
                    request.offset,
                    request.limit,
                ))
            } else {
                let has_next = items.len() as i64 > request.limit;
                if has_next {
                    items.truncate(request.limit as usize);
                }
                Ok(CatalogPage::without_total(
                    items,
                    request.offset,
                    request.limit,
                    has_next,
                ))
            };
        }
        let read_model_sort = self.read_model_sort(&query);
        let read_model_ready =
            self.read_model_mode == ReadModelMode::On && self.read_model_ready().await;
        let (rows, total) = match (self.read_model_mode, read_model_sort) {
            (ReadModelMode::On, Some(sort)) if read_model_ready => {
                let fetch_limit = if query.include_total {
                    query.limit
                } else {
                    query.limit.saturating_add(1)
                };
                self.database
                    .list_catalog_rows_from_read_model(
                        &crate::storage::ReadModelPageQuery {
                            library_id: &query.library_ids[0],
                            item_types: query.item_types,
                            excluded_item_types: query.excluded_item_types,
                            sort,
                            descending: query.descending,
                            offset: query.offset,
                            limit: fetch_limit,
                            include_total: query.include_total,
                        },
                        request.projection.row_projection(),
                    )
                    .await?
            }
            _ => {
                let (rows, total) = self
                    .database
                    .list_filtered_catalog_rows_with_projection(
                        &query,
                        request.projection.row_projection(),
                    )
                    .await?;
                if self.read_model_mode == ReadModelMode::Shadow && read_model_sort.is_some() {
                    self.compare_read_model_page(&query, &rows, total).await;
                }
                (rows, total)
            }
        };
        let mut items = assemble_items(rows);
        self.populate_item_details_and_episode_counts(
            &mut items,
            request.content_restrictions.as_ref(),
        )
        .await?;
        if filter.include_total {
            Ok(CatalogPage::new(
                items,
                total,
                request.offset,
                request.limit,
            ))
        } else {
            let has_next = items.len() as i64 > request.limit;
            if has_next {
                items.truncate(request.limit as usize);
            }
            Ok(CatalogPage::without_total(
                items,
                request.offset,
                request.limit,
                has_next,
            ))
        }
    }

    /// Resolves an optional library scope for a request.
    ///
    /// `None` means every library `principal` can open; a `Some(id)` that is unknown or not
    /// accessible is answered as not found, so callers cannot use a filter parameter to reach a
    /// library the user cannot see. Shared by the facet, year and official-rating reads and by the
    /// `/Tags` route, which has no data yet but must not become an ACL shortcut once it does.
    pub(crate) async fn library_scope_for_principal(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
    ) -> Result<Vec<String>, CatalogError> {
        let accessible = self.access.accessible_library_ids(principal).await?;
        match library_id {
            Some(library_id) if accessible.iter().any(|id| id == library_id) => {
                Ok(vec![library_id.to_owned()])
            }
            Some(_) => Err(CatalogError::LibraryNotFound),
            None => Ok(accessible),
        }
    }

    /// Distinct genres or studios (`kind`) or production years (`None`) visible to `principal`,
    /// optionally narrowed to one library and to item types. Served from the `media_item_facets`
    /// projection.
    pub(crate) async fn list_facets(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
        kind: Option<MediaFacetKind>,
        item_types: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaFacet>, i64), CatalogError> {
        let library_ids = self
            .library_scope_for_principal(principal, library_id)
            .await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::Name,
            descending: false,
            offset,
            limit,
            include_total: true,
        };
        Ok(match kind {
            Some(kind) => {
                self.database
                    .list_catalog_facets(&query, kind, offset, limit)
                    .await?
            }
            None => {
                self.database
                    .list_catalog_years(&query, offset, limit)
                    .await?
            }
        })
    }

    /// Distinct official rating codes visible to `principal`, optionally narrowed to one library
    /// and to item types. Served from the content restriction index, which already stores the
    /// normalized certification code of each item.
    pub(crate) async fn list_official_ratings(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
        item_types: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaCertification>, i64), CatalogError> {
        let library_ids = self
            .library_scope_for_principal(principal, library_id)
            .await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::Name,
            descending: false,
            offset,
            limit,
            include_total: true,
        };
        Ok(self
            .database
            .list_catalog_certifications(&query, offset, limit)
            .await?)
    }

    /// Distinct tags visible to `principal`, optionally narrowed to one library and to item
    /// types, ordered by their case-insensitive `name_key`.
    ///
    /// The list is de-duplicated on `name_key`, so `Star Wars` and `star wars` are one entry. A
    /// name key can be projected with more than one spelling, so the display name is the
    /// byte-order smallest one (`COLLATE BINARY` on SQLite, `COLLATE "C"` on PostgreSQL): the same
    /// rule on both backends, independent of insertion order, so re-projecting an item never
    /// renames a tag. Visibility follows [`Self::list_official_ratings`]: an unknown or
    /// inaccessible `library_id` is answered as not found, an admin skips the content
    /// restrictions, and every other principal only sees the tags of the items the restriction
    /// policy leaves visible. Served from the `media_item_facets` projection, so a request never
    /// parses NFO JSON or loads a catalog page.
    ///
    /// `limit` is clamped to [`TAGS_MAX_PAGE_LIMIT`]; the routes validate their own bounds first.
    pub(crate) async fn list_tags(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
        item_types: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaFacet>, i64), CatalogError> {
        let library_ids = self
            .library_scope_for_principal(principal, library_id)
            .await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let offset = offset.max(0);
        let limit = clamped_tags_page_limit(limit);
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::Name,
            descending: false,
            offset,
            limit,
            include_total: true,
        };
        Ok(self
            .database
            .list_catalog_tags(&query, offset, limit)
            .await?)
    }

    /// Distinct alphabetical title prefixes (`#` and `A`–`Z`) visible to `principal`, optionally
    /// narrowed to one library and to item types.
    pub(crate) async fn list_prefixes(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
        item_types: &[String],
    ) -> Result<Vec<String>, CatalogError> {
        let library_ids = self
            .library_scope_for_principal(principal, library_id)
            .await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::Name,
            descending: false,
            offset: 0,
            limit: 0,
            include_total: false,
        };
        Ok(self.database.list_catalog_prefixes(&query).await?)
    }

    /// Lists visible unplayed episodes whose stored ISO `premiere_date` is strictly after today
    /// (UTC `YYYY-MM-DD`), ordered soonest first.
    pub(crate) async fn list_upcoming_episodes(
        &self,
        principal: AccessPrincipal,
        library_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self
            .library_scope_for_principal(principal, library_id)
            .await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let item_types = ["EPISODE".to_owned()];
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types: &item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: Some(false),
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::PremiereDate,
            descending: false,
            offset,
            limit,
            include_total: true,
        };
        let now = time::OffsetDateTime::now_utc();
        let today_iso = format!(
            "{:04}-{:02}-{:02}",
            now.year(),
            u8::from(now.month()),
            now.day()
        );
        let (ids, total) = self
            .database
            .list_upcoming_episode_ids(&query, &today_iso, offset, limit)
            .await?;
        if ids.is_empty() {
            return Ok(CatalogPage::new(Vec::new(), total, offset, limit));
        }
        let mut by_id = self.find_items(principal, &ids).await?;
        let items = ids
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect::<Vec<_>>();
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    /// Same-type items that share at least one stored genre with `item_id`, most shared genres
    /// first and then by title.
    ///
    /// Returns `None` when the item does not exist or the principal cannot see it, matching the
    /// item detail endpoint's 404. The caller must already have validated `offset` and `limit`.
    /// The storage query caps the candidate pool before ranking (ten source genres, at most 200
    /// visible candidates each), ranks that bounded union and only then applies `LIMIT`/`OFFSET`,
    /// so paging never re-sorts or scans the catalog. `page.total` is therefore the number of
    /// distinct items in that bounded pool, not the catalog-wide number of similar items. Only the
    /// `media_item_facets` projection is read, so a request never parses NFO JSON or scans the
    /// catalog.
    pub(crate) async fn list_similar_items(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Option<CatalogPage>, CatalogError> {
        let Some(source_item) = self.find_item(principal, item_id).await? else {
            return Ok(None);
        };
        // Emby's Similar endpoint is a movie/series recommendation surface. Any other type has no
        // meaningful same-type genre neighbourhood, so it answers with an empty page.
        if !matches!(source_item.item_type.as_str(), "MOVIE" | "SERIES") {
            return Ok(Some(CatalogPage::new(Vec::new(), 0, offset, limit)));
        }
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let item_types = vec![source_item.item_type.clone()];
        let no_values: [String; 0] = [];
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types: &item_types,
            excluded_item_types: &no_values,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &no_values,
            studio_keys: &no_values,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: StorageCatalogSort::Name,
            descending: false,
            offset,
            limit,
            include_total: true,
        };
        let (rows, total) = self
            .database
            .list_similar_catalog_rows(&query, &source_item.id)
            .await?;
        let mut items = assemble_items(rows);
        self.populate_item_details_and_episode_counts(&mut items, content_restrictions.as_ref())
            .await?;
        Ok(Some(CatalogPage::new(items, total, offset, limit)))
    }

    pub async fn list_all_items_filtered(
        &self,
        principal: AccessPrincipal,
        filter: &CatalogFilter,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let user_id = principal.user_id_string();
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let is_resumable = self
            .resume_thresholds(&user_id, filter.is_resumable)
            .await?;
        let query = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: &user_id,
            item_types: &filter.item_types,
            excluded_item_types: &filter.excluded_item_types,
            item_ids: filter.item_ids.as_deref(),
            person_id: filter.person_id.as_deref(),
            media_source_ids: filter.media_source_ids.as_deref(),
            provider_id_equals: filter.provider_id_equals.as_deref(),
            years: &filter.years,
            genre_keys: &filter.genre_keys,
            studio_keys: &filter.studio_keys,
            is_played: filter.is_played,
            is_favorite: filter.is_favorite,
            is_resumable,
            min_date_last_saved: filter.min_date_last_saved,
            metadata_pending: filter.metadata_pending,
            parent_id_scope: None,
            content_restrictions: content_restrictions.as_ref(),
            sort_by: match filter.sort_by {
                CatalogSort::Name => StorageCatalogSort::Name,
                CatalogSort::SortName => StorageCatalogSort::SortName,
                CatalogSort::DateCreated => StorageCatalogSort::DateCreated,
                CatalogSort::PremiereDate => StorageCatalogSort::PremiereDate,
                CatalogSort::ProductionYear => StorageCatalogSort::ProductionYear,
                CatalogSort::Rating => StorageCatalogSort::Rating,
            },
            descending: filter.descending,
            include_total: filter.include_total,
            offset,
            limit,
        };
        let extra = CatalogExtraFilter {
            tag_keys: &filter.tag_keys,
            official_ratings: &filter.official_ratings,
            person_ids: &filter.person_ids,
            person_names: &filter.person_names,
            name_starts_with: filter.name_starts_with.as_deref(),
            name_starts_with_or_greater: filter.name_starts_with_or_greater.as_deref(),
            name_less_than: filter.name_less_than.as_deref(),
        };
        if !extra.is_empty() {
            let (ids, total) = self
                .database
                .list_filtered_item_ids_with_extra(&query, &extra)
                .await?;
            let mut by_id = self.find_items(principal, &ids).await?;
            let mut items = ids
                .into_iter()
                .filter_map(|id| by_id.remove(&id))
                .collect::<Vec<_>>();
            return if filter.include_total {
                Ok(CatalogPage::new(items, total, offset, limit))
            } else {
                let has_next = items.len() as i64 > limit;
                if has_next {
                    items.truncate(limit as usize);
                }
                Ok(CatalogPage::without_total(items, offset, limit, has_next))
            };
        }
        let (rows, total) = self.database.list_filtered_catalog_rows(&query).await?;
        let mut items = assemble_items(rows);
        self.populate_item_details_and_episode_counts(&mut items, content_restrictions.as_ref())
            .await?;
        if filter.include_total {
            Ok(CatalogPage::new(items, total, offset, limit))
        } else {
            let has_next = items.len() as i64 > limit;
            if has_next {
                items.truncate(limit as usize);
            }
            Ok(CatalogPage::without_total(items, offset, limit, has_next))
        }
    }
}

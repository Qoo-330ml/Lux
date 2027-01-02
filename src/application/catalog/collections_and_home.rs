use super::*;

impl CatalogService {
    pub async fn list_children(
        &self,
        principal: AccessPrincipal,
        parent_id: &str,
        item_types: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_children_ordered(principal, parent_id, item_types, None, offset, limit)
            .await
    }

    pub async fn list_children_with_sort(
        &self,
        principal: AccessPrincipal,
        parent_id: &str,
        item_types: &str,
        sort: (CatalogSort, bool),
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_children_ordered(principal, parent_id, item_types, Some(sort), offset, limit)
            .await
    }

    async fn list_children_ordered(
        &self,
        principal: AccessPrincipal,
        parent_id: &str,
        item_types: &str,
        sort: Option<(CatalogSort, bool)>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        if !self.access.can_view_item(principal, parent_id).await? {
            return Err(CatalogError::AccessDenied);
        }
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let storage_sort = sort.map(|(sort_by, descending)| {
            let sort_by = match sort_by {
                CatalogSort::Name => StorageCatalogSort::Name,
                CatalogSort::SortName => StorageCatalogSort::SortName,
                CatalogSort::DateCreated => StorageCatalogSort::DateCreated,
                CatalogSort::PremiereDate => StorageCatalogSort::PremiereDate,
                CatalogSort::ProductionYear => StorageCatalogSort::ProductionYear,
                CatalogSort::Rating => StorageCatalogSort::Rating,
            };
            (sort_by, descending)
        });
        let (total, rows) = tokio::try_join!(
            self.database.count_catalog_children(
                parent_id,
                item_types,
                content_restrictions.as_ref(),
            ),
            self.database.list_catalog_children(
                parent_id,
                item_types,
                storage_sort,
                content_restrictions.as_ref(),
                offset,
                limit,
            ),
        )?;
        let mut items = assemble_items(rows);
        if matches!(item_types, "SEASON" | "EPISODE") {
            self.populate_item_details_and_episode_counts(
                &mut items,
                content_restrictions.as_ref(),
            )
            .await?;
        } else {
            self.populate_episode_counts(&mut items, content_restrictions.as_ref())
                .await?;
        }
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    pub async fn list_series_episodes(
        &self,
        principal: AccessPrincipal,
        series_id: &str,
        season_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        if !self.access.can_view_item(principal, series_id).await? {
            return Err(CatalogError::AccessDenied);
        }
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        // A few Emby clients (including Yamby) use the selected season ID in
        // the `/Shows/{id}/Episodes` path, even though the protocol names
        // that path parameter `seriesId`. Resolve that compatibility shape to
        // the season's parent series and keep the season filter on the
        // selected season. Standard requests continue to use the supplied
        // series ID unchanged.
        let route_item = self
            .database
            .find_catalog_item_kind_and_parent(series_id)
            .await?;
        let (resolved_series_id, resolved_season_id, season_verified) = match route_item {
            Some(item) if item.item_type == "SEASON" => {
                let verified = item.parent_id.is_some();
                (
                    item.parent_id.unwrap_or_else(|| series_id.to_owned()),
                    Some(series_id.to_owned()),
                    verified,
                )
            }
            _ => (series_id.to_owned(), season_id.map(str::to_owned), false),
        };
        if !season_verified && let Some(season_id) = resolved_season_id.as_deref() {
            let season = self
                .database
                .find_catalog_item_kind_and_parent(season_id)
                .await?
                .filter(|item| {
                    item.item_type == "SEASON"
                        && item.parent_id.as_deref() == Some(resolved_series_id.as_str())
                });
            let Some(_) = season else {
                return Err(CatalogError::LibraryNotFound);
            };
        }

        let (item_ids, total) = self
            .database
            .list_series_episode_ids(
                &resolved_series_id,
                resolved_season_id.as_deref(),
                content_restrictions.as_ref(),
                offset,
                limit,
            )
            .await?;
        if item_ids.is_empty() {
            return Ok(CatalogPage::new(Vec::new(), total, offset, limit));
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&item_ids),
            self.database.list_catalog_details_by_ids(&item_ids),
        )?;
        let mut items_by_id = assemble_items(rows)
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut items = Vec::with_capacity(item_ids.len());
        for item_id in &item_ids {
            if let Some(mut item) = items_by_id.remove(item_id) {
                if let Some(detail) = details.get(item_id) {
                    apply_catalog_detail(&mut item, detail);
                }
                items.push(item);
            }
        }
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    pub async fn list_collection_items(
        &self,
        principal: AccessPrincipal,
        collection_item_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let collection_library_id = self
            .database
            .find_item_library_id(collection_item_id)
            .await?;
        if collection_library_id.as_deref() == Some(GLOBAL_COLLECTION_LIBRARY_ID) {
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
            return self
                .catalog_page_from_ids(member_ids, total, offset, limit)
                .await;
        }
        let Some(collection_library_id) = collection_library_id else {
            return Err(CatalogError::AccessDenied);
        };
        if self
            .database
            .is_collection_container(collection_item_id)
            .await?
        {
            if !self
                .access
                .can_view_library(principal, &collection_library_id)
                .await?
            {
                return Err(CatalogError::AccessDenied);
            }
        } else if !self
            .access
            .can_view_item(principal, collection_item_id)
            .await?
        {
            return Err(CatalogError::AccessDenied);
        }
        let library_ids = if principal.bypasses_library_access() {
            None
        } else {
            Some(self.access.accessible_library_ids(principal).await?)
        };
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let (member_ids, total) = self
            .database
            .list_collection_member_ids_page(
                collection_item_id,
                library_ids.as_deref(),
                content_restrictions.as_ref(),
                offset,
                limit,
            )
            .await?;
        self.catalog_page_from_ids(member_ids, total, offset, limit)
            .await
    }

    pub(super) async fn catalog_page_from_ids(
        &self,
        member_ids: Vec<String>,
        total: i64,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        if member_ids.is_empty() {
            return Ok(CatalogPage::new(Vec::new(), total, offset, limit));
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&member_ids),
            self.database.list_catalog_details_by_ids(&member_ids),
        )?;
        let mut items_by_id = assemble_items(rows)
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut items = Vec::with_capacity(member_ids.len());
        for member_id in member_ids {
            if let Some(mut item) = items_by_id.remove(&member_id) {
                if let Some(detail) = details.get(&member_id) {
                    apply_catalog_detail(&mut item, detail);
                }
                items.push(item);
            }
        }
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    pub async fn list_next_up(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        series_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_progress_items(principal, user_id, series_id, offset, limit, &["EPISODE"])
            .await
    }

    pub(crate) async fn set_resume_hidden(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
        hidden: bool,
    ) -> Result<Option<crate::storage::StoredUserItemState>, CatalogError> {
        if !self.access.can_view_item(principal, item_id).await? {
            return Err(CatalogError::AccessDenied);
        }
        let user_id = principal.user_id_string();
        self.database
            .set_user_item_resume_hidden(&user_id, item_id, hidden)
            .await?;
        Ok(self
            .database
            .find_user_item_state(&user_id, item_id)
            .await?)
    }

    pub async fn list_continue_watching(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.list_continue_watching_for_library_ids(
            &library_ids,
            user_id,
            content_restrictions.as_ref(),
            offset,
            limit,
        )
        .await
    }

    pub async fn list_home_continue_watching(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.list_continue_watching_for_library_ids_with_grouping(
            &library_ids,
            user_id,
            offset,
            limit,
            true,
            content_restrictions.as_ref(),
            crate::storage::CatalogRowProjection::Summary,
        )
        .await
    }

    /// One page of the current user's watch history: seen movies, episodes and videos, newest
    /// play first.
    ///
    /// The page is scoped to the caller (`user_id`), filtered by the same library ACL and content
    /// restrictions as the other catalog lists, and paginated in SQL.
    pub async fn list_watch_history(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let query = WatchHistoryQuery {
            user_id,
            library_ids: &library_ids,
            item_types: &WATCH_HISTORY_ITEM_TYPES,
            content_restrictions: content_restrictions.as_ref(),
            offset,
            limit,
        };
        let (rows, total) = self.database.list_watch_history_items(&query).await?;
        Ok(CatalogPage::new(assemble_items(rows), total, offset, limit))
    }

    pub(crate) async fn list_continue_watching_for_library_ids(
        &self,
        library_ids: &[String],
        user_id: &str,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_continue_watching_for_library_ids_with_grouping(
            library_ids,
            user_id,
            offset,
            limit,
            true,
            content_restrictions,
            crate::storage::CatalogRowProjection::Full,
        )
        .await
    }

    pub(crate) async fn list_home_continue_watching_for_library_ids(
        &self,
        library_ids: &[String],
        user_id: &str,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_continue_watching_for_library_ids_with_grouping(
            library_ids,
            user_id,
            offset,
            limit,
            true,
            content_restrictions,
            crate::storage::CatalogRowProjection::Summary,
        )
        .await
    }

    pub(crate) async fn content_restrictions_for_principal(
        &self,
        principal: AccessPrincipal,
    ) -> Result<Option<UserContentRestrictions>, CatalogError> {
        Ok(self
            .access
            .content_restrictions_for_principal(principal)
            .await?)
    }

    #[allow(clippy::too_many_arguments)]
    async fn list_continue_watching_for_library_ids_with_grouping(
        &self,
        library_ids: &[String],
        user_id: &str,
        offset: i64,
        limit: i64,
        include_next_unplayed_episode: bool,
        content_restrictions: Option<&UserContentRestrictions>,
        projection: crate::storage::CatalogRowProjection,
    ) -> Result<CatalogPage, CatalogError> {
        let (played_percent, minimum_ticks) = self.database.home_resume_settings(user_id).await?;
        let pointer_query = ResumePointerQuery {
            user_id,
            library_ids,
            item_types: &["MOVIE", "EPISODE", "VIDEO"],
            content_restrictions,
            played_percent,
            minimum_ticks,
            offset,
            limit,
        };
        if self.read_model_mode == ReadModelMode::On
            && include_next_unplayed_episode
            && self.read_model_ready().await
        {
            if let Some((items, total)) = self
                .continue_watching_from_pointers(&pointer_query, projection)
                .await?
            {
                return Ok(CatalogPage::new(items, total, offset, limit));
            }
        }
        let query = ResumeItemsQuery {
            user_id,
            library_ids,
            item_types: &["MOVIE", "EPISODE", "VIDEO"],
            content_restrictions,
            played_percent,
            minimum_ticks,
            offset,
            limit,
        };
        let (rows, total) = if include_next_unplayed_episode {
            self.database
                .list_home_resume_items_with_total(&query, true)
                .await?
        } else {
            self.database
                .list_resume_items_with_total(&query, true)
                .await?
        };
        if self.read_model_mode == ReadModelMode::Shadow && include_next_unplayed_episode {
            self.compare_continue_watching(&pointer_query, &rows, total)
                .await;
        }
        Ok(CatalogPage::new(assemble_items(rows), total, offset, limit))
    }

    /// Serves continue watching from `user_series_next` plus the catalog read model.
    ///
    /// Returns `None` when the derived rows are not usable yet (unbuilt read model or missing
    /// entries), so the caller falls back to the authoritative query instead of returning a short
    /// page.
    async fn continue_watching_from_pointers(
        &self,
        query: &ResumePointerQuery<'_>,
        projection: crate::storage::CatalogRowProjection,
    ) -> Result<Option<(Vec<CatalogItem>, i64)>, CatalogError> {
        let (ids, total) = self.database.list_resume_pointer_ids(query).await?;
        if ids.is_empty() {
            if total > 0 {
                return Ok(None);
            }
            let rebuilt = self
                .database
                .catalog_consumer(&user_series_next_consumer())
                .await?
                .is_some();
            return Ok(rebuilt.then_some((Vec::new(), 0)));
        }
        let rows = self
            .database
            .read_model_rows_in_id_order_with_projection(&ids, projection)
            .await?;
        let mut present = HashSet::with_capacity(ids.len());
        for row in &rows {
            present.insert(row.item_id.as_str());
        }
        if present.len() != ids.len() {
            return Ok(None);
        }
        Ok(Some((assemble_items(rows), total)))
    }

    async fn compare_continue_watching(
        &self,
        query: &ResumePointerQuery<'_>,
        legacy_rows: &[StoredCatalogRow],
        legacy_total: i64,
    ) {
        match self.database.list_resume_pointer_ids(query).await {
            Ok((ids, total)) => {
                let mut legacy_ids: Vec<&str> = Vec::with_capacity(legacy_rows.len());
                for row in legacy_rows {
                    if !legacy_ids.contains(&row.item_id.as_str()) {
                        legacy_ids.push(row.item_id.as_str());
                    }
                }
                if total != legacy_total {
                    tracing::warn!(
                        legacy = legacy_total,
                        read_model = total,
                        "continue watching shadow total differs"
                    );
                }
                if ids.len() != legacy_ids.len()
                    || ids
                        .iter()
                        .zip(legacy_ids.iter())
                        .any(|(predicted, legacy)| predicted != legacy)
                {
                    tracing::warn!(
                        legacy = ?legacy_ids,
                        read_model = ?ids,
                        "continue watching shadow page differs"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "continue watching shadow query failed"),
        }
    }

    async fn list_progress_items(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        series_id: Option<&str>,
        offset: i64,
        limit: i64,
        item_types: &[&str],
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let total = self
            .database
            .count_progress_items(user_id, &library_ids, item_types, series_id)
            .await?;
        let rows = self
            .database
            .list_progress_items(user_id, &library_ids, item_types, series_id, offset, limit)
            .await?;
        Ok(CatalogPage::new(assemble_items(rows), total, offset, limit))
    }

    pub async fn list_recently_added(
        &self,
        principal: AccessPrincipal,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.list_recently_added_for_library_ids(
            &library_ids,
            content_restrictions.as_ref(),
            offset,
            limit,
        )
        .await
    }

    pub(crate) async fn list_recently_added_for_library_ids(
        &self,
        library_ids: &[String],
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_recently_added_for_library_ids_with_filter(
            library_ids,
            content_restrictions,
            offset,
            limit,
            false,
        )
        .await
    }

    pub(crate) async fn list_recently_added_movies_and_series_for_library_ids(
        &self,
        library_ids: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.list_recently_added_for_library_ids_with_filter(library_ids, None, offset, limit, true)
            .await
    }

    async fn list_recently_added_for_library_ids_with_filter(
        &self,
        library_ids: &[String],
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
        media_only: bool,
    ) -> Result<CatalogPage, CatalogError> {
        // The read model does not carry the content-restriction index, so a restricted principal
        // keeps the authoritative query instead of returning a filtered page.
        let read_model_query = RecentReadModelQuery {
            library_ids,
            media_only,
            offset,
            limit,
            include_total: true,
        };
        if self.read_model_mode == ReadModelMode::On
            && content_restrictions.is_none()
            && self.read_model_ready().await
        {
            let (item_ids, total) = self
                .database
                .list_recent_read_model_ids(&read_model_query)
                .await?;
            // An empty read model must not shadow the authoritative page: only trust it once the
            // rebuild watermark exists.
            let rebuilt = !(item_ids.is_empty() && total == 0)
                || self
                    .database
                    .catalog_consumer(&catalog_items_consumer())
                    .await?
                    .is_some();
            if rebuilt {
                if let Some(page) = self
                    .assemble_recent_page(&item_ids, total, offset, limit)
                    .await?
                {
                    return Ok(page);
                }
            }
        }
        let (item_ids, total) = self
            .database
            .list_recent_catalog_item_ids(
                library_ids,
                offset,
                limit,
                media_only,
                content_restrictions,
            )
            .await?;
        if self.read_model_mode == ReadModelMode::Shadow && content_restrictions.is_none() {
            self.compare_recently_added(&read_model_query, &item_ids, total)
                .await;
        }
        if item_ids.is_empty() {
            return Ok(CatalogPage::new(Vec::new(), total, offset, limit));
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&item_ids),
            self.database.list_catalog_details_by_ids(&item_ids),
        )?;
        let mut items = assemble_items(rows);
        for item in &mut items {
            if let Some(detail) = details.get(&item.id) {
                apply_catalog_detail(item, detail);
            }
        }
        let items = reorder_catalog_items(items, &item_ids);
        Ok(CatalogPage::new(items, total, offset, limit))
    }

    /// Assembles a recently-added page from read-model ids; `None` when a row is missing so the
    /// caller falls back to the authoritative query.
    async fn assemble_recent_page(
        &self,
        item_ids: &[String],
        total: i64,
        offset: i64,
        limit: i64,
    ) -> Result<Option<CatalogPage>, CatalogError> {
        if item_ids.is_empty() {
            return Ok(Some(CatalogPage::new(Vec::new(), total, offset, limit)));
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(item_ids),
            self.database.list_catalog_details_by_ids(item_ids),
        )?;
        let mut items = assemble_items(rows);
        if items.len() != item_ids.len() {
            return Ok(None);
        }
        for item in &mut items {
            if let Some(detail) = details.get(&item.id) {
                apply_catalog_detail(item, detail);
            }
        }
        let items = reorder_catalog_items(items, item_ids);
        Ok(Some(CatalogPage::new(items, total, offset, limit)))
    }

    async fn compare_recently_added(
        &self,
        query: &RecentReadModelQuery<'_>,
        legacy_ids: &[String],
        legacy_total: i64,
    ) {
        match self.database.list_recent_read_model_ids(query).await {
            Ok((ids, total)) => {
                if total != legacy_total {
                    tracing::warn!(
                        legacy = legacy_total,
                        read_model = total,
                        "recently added shadow total differs"
                    );
                }
                if ids != legacy_ids {
                    tracing::warn!(
                        legacy = ?legacy_ids,
                        read_model = ?ids,
                        "recently added shadow page differs"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "recently added shadow query failed"),
        }
    }

    pub async fn list_recently_added_by_library(
        &self,
        principal: AccessPrincipal,
        limit: i64,
    ) -> Result<Vec<(String, Vec<CatalogItem>)>, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.list_recently_added_by_library_ids(&library_ids, content_restrictions.as_ref(), limit)
            .await
    }

    pub(crate) async fn list_recently_added_by_library_ids(
        &self,
        library_ids: &[String],
        content_restrictions: Option<&UserContentRestrictions>,
        limit: i64,
    ) -> Result<Vec<(String, Vec<CatalogItem>)>, CatalogError> {
        if self.read_model_mode == ReadModelMode::On
            && content_restrictions.is_none()
            && self.read_model_ready().await
        {
            if let Some(grouped) = self
                .recent_by_library_from_read_model(library_ids, limit)
                .await?
            {
                return Ok(grouped);
            }
        }
        let rows = self
            .database
            .list_recent_catalog_rows_by_library_with_restrictions(
                library_ids,
                limit,
                content_restrictions,
            )
            .await?;
        if self.read_model_mode == ReadModelMode::Shadow && content_restrictions.is_none() {
            self.compare_recent_by_library(library_ids, limit, &rows)
                .await;
        }
        let mut items = assemble_items(rows);
        self.populate_episode_counts(&mut items, content_restrictions)
            .await?;
        let mut grouped = BTreeMap::<String, Vec<CatalogItem>>::new();
        for item in items {
            grouped
                .entry(item.library_id.clone())
                .or_default()
                .push(item);
        }
        Ok(grouped.into_iter().collect())
    }

    /// Per-library "latest" rail from the read model; `None` when a row is missing so the caller
    /// keeps the authoritative query.
    async fn recent_by_library_from_read_model(
        &self,
        library_ids: &[String],
        limit: i64,
    ) -> Result<Option<Vec<(String, Vec<CatalogItem>)>>, CatalogError> {
        let grouped_ids = self
            .database
            .list_recent_read_model_ids_by_library(&RecentByLibraryReadModelQuery {
                library_ids,
                limit_per_library: limit,
            })
            .await?;
        if grouped_ids.is_empty() {
            let rebuilt = self
                .database
                .catalog_consumer(&catalog_items_consumer())
                .await?
                .is_some();
            return Ok(rebuilt.then(Vec::new));
        }
        let total_ids = grouped_ids.iter().map(|(_, ids)| ids.len()).sum();
        let mut all_ids = Vec::with_capacity(total_ids);
        let mut seen_ids = HashSet::with_capacity(total_ids);
        for (_, ids) in &grouped_ids {
            for id in ids {
                if seen_ids.insert(id.as_str()) {
                    all_ids.push(id.clone());
                }
            }
        }
        let rows = self
            .database
            .read_model_rows_for_ids(&all_ids, crate::storage::CatalogRowProjection::Summary)
            .await?;
        let mut items = assemble_items(rows);
        if items.len() != all_ids.len() {
            return Ok(None);
        }
        self.populate_episode_counts(&mut items, None).await?;
        let mut items_by_id = items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut grouped = Vec::with_capacity(grouped_ids.len());
        for (library_id, ids) in grouped_ids {
            let mut library_items = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(item) = items_by_id.remove(&id) else {
                    return Ok(None);
                };
                library_items.push(item);
            }
            grouped.push((library_id, library_items));
        }
        Ok(Some(grouped))
    }

    async fn compare_recent_by_library(
        &self,
        library_ids: &[String],
        limit: i64,
        rows: &[StoredCatalogRow],
    ) {
        let mut legacy: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in rows {
            let ids = legacy.entry(row.library_id.clone()).or_default();
            if !ids.contains(&row.item_id) {
                ids.push(row.item_id.clone());
            }
        }
        match self
            .database
            .list_recent_read_model_ids_by_library(&RecentByLibraryReadModelQuery {
                library_ids,
                limit_per_library: limit,
            })
            .await
        {
            Ok(grouped) => {
                let predicted = grouped.into_iter().collect::<BTreeMap<_, _>>();
                if predicted != legacy {
                    tracing::warn!(
                        legacy = ?legacy,
                        read_model = ?predicted,
                        "recent by library shadow page differs"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "recent by library shadow query failed"),
        }
    }

    pub async fn list_recommended(
        &self,
        principal: AccessPrincipal,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<CatalogItem>, CatalogError> {
        let library_ids = self.access.accessible_library_ids(principal).await?;
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        self.list_recommended_for_library_ids_with_policy(
            &library_ids,
            user_id,
            content_restrictions.as_ref(),
            limit,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn list_recommended_for_library_ids(
        &self,
        library_ids: &[String],
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<CatalogItem>, CatalogError> {
        self.list_recommended_for_library_ids_with_policy(library_ids, user_id, None, limit)
            .await
    }

    pub(crate) async fn list_recommended_for_library_ids_with_policy(
        &self,
        library_ids: &[String],
        user_id: &str,
        content_restrictions: Option<&UserContentRestrictions>,
        limit: i64,
    ) -> Result<Vec<CatalogItem>, CatalogError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let batch_key = current_recommendation_batch_key();
        let mut library_scope_key = recommendation_library_scope_key(library_ids);
        if let Some(restrictions) = content_restrictions {
            library_scope_key.push_str(&format!(
                "\u{001e}content-policy-version={}",
                restrictions.version
            ));
        }
        if let Some(item_ids) = self
            .database
            .find_recommendation_daily_batch(user_id, &library_scope_key, batch_key)
            .await?
        {
            if item_ids.is_empty() {
                return Ok(Vec::new());
            }
            // Same reason as the fresh batch below: a slide is looked up by its external ids.
            let (rows, details) = tokio::try_join!(
                self.database.list_catalog_rows_by_ids(&item_ids),
                self.database.list_catalog_details_by_ids(&item_ids),
            )?;
            let mut items = reorder_catalog_items(assemble_items(rows), &item_ids);
            apply_catalog_details(&mut items, &details);
            items.retain(|item| {
                library_ids
                    .iter()
                    .any(|library_id| library_id == &item.library_id)
            });
            self.populate_episode_counts(&mut items, content_restrictions)
                .await?;
            items.truncate(usize::try_from(limit).unwrap_or(0));
            return Ok(items);
        }

        let item_ids = self
            .compute_recommendation_daily_batch(
                user_id,
                library_ids,
                &library_scope_key,
                batch_key,
                content_restrictions.cloned(),
            )
            .await?;
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        // The stored detail row is where an item's external identifiers live, and the carousel is read
        // by them: the client asks the ratings service about a slide by TMDb / IMDb / TVDb id, so a
        // slide assembled without this answers an empty providerIds and has nothing to ask about.
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&item_ids),
            self.database.list_catalog_details_by_ids(&item_ids),
        )?;
        let mut items = reorder_catalog_items(assemble_items(rows), &item_ids);
        apply_catalog_details(&mut items, &details);
        items.retain(|item| {
            library_ids
                .iter()
                .any(|library_id| library_id == &item.library_id)
        });
        self.populate_episode_counts(&mut items, content_restrictions)
            .await?;
        Ok(items
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(0))
            .collect())
    }

    /// Scores the full catalog once and persists the daily batch.
    ///
    /// The scoring query is expensive on large libraries, so the work runs in a detached task:
    /// home-cache refreshes are cancelled whenever the catalog is invalidated (every scan
    /// batch), and dropping the caller mid-query would otherwise discard the result before it is
    /// saved, leaving the orphaned PostgreSQL backend running and the next refresh starting the
    /// same query again. Tasks are serialized and re-check the stored batch, so a burst of
    /// refreshes costs one scoring pass instead of one per request.
    async fn compute_recommendation_daily_batch(
        &self,
        user_id: &str,
        library_ids: &[String],
        library_scope_key: &str,
        batch_key: i64,
        content_restrictions: Option<UserContentRestrictions>,
    ) -> Result<Vec<String>, CatalogError> {
        let service = self.clone();
        let user_id = user_id.to_owned();
        let library_ids = library_ids.to_vec();
        let library_scope_key = library_scope_key.to_owned();
        tokio::spawn(async move {
            let _compute_guard = service.recommendation_compute_lock.lock().await;
            if let Some(item_ids) = service
                .database
                .find_recommendation_daily_batch(&user_id, &library_scope_key, batch_key)
                .await?
            {
                return Ok(item_ids);
            }

            // Global recommendation statistics are refreshed by ScheduledTaskService. This
            // request path must remain read-first so a new user's home page cannot wait on the
            // full refresh transaction while a migration or scan is writing to the database.
            let recent_batches = service
                .database
                .list_recent_recommendation_daily_batches(
                    &user_id,
                    &library_scope_key,
                    batch_key.saturating_sub(RECOMMENDATION_COOLDOWN_BATCHES),
                    batch_key,
                )
                .await?;
            let candidates = service
                .database
                .list_recommendation_candidate_pool_lean_with_restrictions(
                    &user_id,
                    &library_ids,
                    RECOMMENDATION_CANDIDATE_POOL_PER_TYPE,
                    RECOMMENDATION_RECENT_ARRIVAL_POOL,
                    RECOMMENDATION_RECENT_ARRIVAL_WINDOW_SECONDS,
                    content_restrictions.as_ref(),
                )
                .await?;
            let ordered = daily_recommendation_items_with_cooldown(
                candidates,
                &user_id,
                batch_key,
                RECOMMENDATION_FEATURED_LIMIT,
                RECOMMENDATION_CANDIDATE_POOL as usize,
                &recent_batches,
            );
            let item_ids = ordered
                .into_iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>();
            let inserted = service
                .database
                .save_recommendation_daily_batch(&user_id, &library_scope_key, batch_key, &item_ids)
                .await?;
            if inserted {
                return Ok(item_ids);
            }
            Ok(service
                .database
                .find_recommendation_daily_batch(&user_id, &library_scope_key, batch_key)
                .await?
                .unwrap_or(item_ids))
        })
        .await
        .map_err(|error| {
            CatalogError::Storage(StorageError::Serialization(format!(
                "recommendation batch task failed: {error}"
            )))
        })?
    }

    pub(super) async fn populate_episode_counts(
        &self,
        items: &mut [CatalogItem],
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(), CatalogError> {
        let item_ids = items
            .iter()
            .filter(|item| item.item_type == "SERIES" || item.item_type == "SEASON")
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        if item_ids.is_empty() {
            return Ok(());
        }
        let (episode_counts, details) = tokio::try_join!(
            self.database
                .list_episode_counts(&item_ids, content_restrictions),
            self.database
                .list_catalog_details_without_episode_counts_by_ids(&item_ids),
        )?;
        for item in &mut *items {
            if let Some(detail) = details.get(&item.id) {
                item.season_count = Some(detail.season_count);
                item.series_name = detail.series_name.clone();
            }
            item.episode_count = episode_counts.get(&item.id).copied();
        }
        Ok(())
    }

    pub(super) async fn populate_item_details_and_episode_counts(
        &self,
        items: &mut [CatalogItem],
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(), CatalogError> {
        if items.is_empty() {
            return Ok(());
        }
        let item_ids = items.iter().map(|item| item.id.clone()).collect::<Vec<_>>();
        let episode_item_ids = items
            .iter()
            .filter(|item| item.item_type == "SERIES" || item.item_type == "SEASON")
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let (details, episode_counts) = tokio::try_join!(
            self.database
                .list_catalog_details_without_episode_counts_by_ids(&item_ids),
            async {
                if episode_item_ids.is_empty() {
                    Ok(HashMap::new())
                } else {
                    self.database
                        .list_episode_counts(&episode_item_ids, content_restrictions)
                        .await
                }
            },
        )?;
        for item in &mut *items {
            if let Some(detail) = details.get(&item.id) {
                apply_catalog_detail(item, detail);
                item.season_count = Some(detail.season_count);
                item.series_name = detail.series_name.clone();
            }
            item.episode_count = episode_counts.get(&item.id).copied();
        }
        Ok(())
    }

    pub async fn find_item(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
    ) -> Result<Option<CatalogItem>, CatalogError> {
        let Some(library_id) = self.database.find_item_library_id(item_id).await? else {
            return Ok(None);
        };
        let rows = if self.read_model_mode == ReadModelMode::On
            && library_id != GLOBAL_COLLECTION_LIBRARY_ID
            && self.read_model_ready().await
        {
            let rows = self
                .database
                .find_catalog_rows_from_read_model(item_id)
                .await?;
            if rows.is_empty() {
                self.database.find_catalog_rows(item_id).await?
            } else {
                rows
            }
        } else {
            self.database.find_catalog_rows(item_id).await?
        };
        let Some(mut item) = assemble_items(rows).into_iter().next() else {
            return Ok(None);
        };
        if library_id == GLOBAL_COLLECTION_LIBRARY_ID {
            let content_restrictions = self.content_restrictions_for_principal(principal).await?;
            let visible = match item.item_type.as_str() {
                "BOX_SET" => {
                    let (_, total) = self
                        .database
                        .list_global_collection_member_ids_page_with_restrictions(
                            item_id,
                            &principal.user_id_string(),
                            principal.bypasses_library_access(),
                            0,
                            1,
                            content_restrictions.as_ref(),
                        )
                        .await?;
                    total > 0
                }
                "MOVIE" => {
                    let sources = self
                        .global_collection_sources_for_works(
                            principal,
                            std::slice::from_ref(&item.id),
                            content_restrictions.as_ref(),
                        )
                        .await?;
                    sources.iter().any(|work| !work.copies.is_empty())
                }
                _ => false,
            };
            if !visible {
                return Ok(None);
            }
        } else if !self.access.can_view_item(principal, item_id).await? {
            if item.item_type.as_str() != "BOX_SET"
                || !self.database.is_collection_container(item_id).await?
                || !self.access.can_view_library(principal, &library_id).await?
            {
                return Ok(None);
            }
            let library_ids = if principal.bypasses_library_access() {
                None
            } else {
                Some(self.access.accessible_library_ids(principal).await?)
            };
            let content_restrictions = self.content_restrictions_for_principal(principal).await?;
            let (_, visible_member_count) = self
                .database
                .list_collection_member_ids_page(
                    item_id,
                    library_ids.as_deref(),
                    content_restrictions.as_ref(),
                    0,
                    1,
                )
                .await?;
            if visible_member_count == 0 {
                return Ok(None);
            }
        }
        if let Some(detail) = self.database.find_catalog_detail(item_id).await? {
            apply_catalog_detail(&mut item, &detail);
        }
        if matches!(item.item_type.as_str(), "SERIES" | "SEASON") {
            let content_restrictions = self.content_restrictions_for_principal(principal).await?;
            let episode_counts = self
                .database
                .list_episode_counts(
                    std::slice::from_ref(&item.id),
                    content_restrictions.as_ref(),
                )
                .await?;
            item.episode_count = episode_counts.get(&item.id).copied();
        }
        self.populate_chapters(std::slice::from_mut(&mut item))
            .await?;
        Ok(Some(item))
    }

    pub(crate) async fn strm_item_filesystem_paths(
        &self,
        items: &[CatalogItem],
    ) -> Result<HashMap<String, String>, CatalogError> {
        let source_to_item = items
            .iter()
            .filter_map(|item| {
                let source = item
                    .media_sources
                    .iter()
                    .find(|source| source.is_default)
                    .or_else(|| item.media_sources.first())?;
                (source.source_kind == "STRM_URL").then(|| (source.id.clone(), item.id.clone()))
            })
            .collect::<HashMap<_, _>>();
        let mut series_ids = Vec::new();
        let mut season_ids = Vec::new();
        for item in items {
            match item.item_type.as_str() {
                "SERIES" => series_ids.push(item.id.clone()),
                "SEASON" => season_ids.push(item.id.clone()),
                _ => {}
            }
        }
        if source_to_item.is_empty() && series_ids.is_empty() && season_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let source_ids = source_to_item.keys().cloned().collect::<Vec<_>>();
        let (stored_paths, container_paths) = tokio::try_join!(
            async {
                if source_ids.is_empty() {
                    Ok(Vec::new())
                } else {
                    self.database
                        .list_local_source_paths_by_ids(&source_ids)
                        .await
                }
            },
            async {
                if series_ids.is_empty() && season_ids.is_empty() {
                    Ok(HashMap::new())
                } else {
                    self.database
                        .list_container_strm_episode_source_paths(&series_ids, &season_ids)
                        .await
                }
            },
        )?;
        let mut item_paths = HashMap::new();
        for stored_path in stored_paths {
            let Some(item_id) = source_to_item.get(&stored_path.source_id) else {
                continue;
            };
            if let Some(full_path) =
                joined_local_path(&stored_path.root_path, &stored_path.relative_path)
            {
                item_paths.insert(item_id.clone(), full_path);
            }
        }
        for item in items {
            if !matches!(item.item_type.as_str(), "SERIES" | "SEASON") {
                continue;
            }
            let Some(stored_path) = container_paths.get(&item.id) else {
                continue;
            };
            if let Some(container_path) = strm_container_filesystem_path(
                &item.item_type,
                &stored_path.root_path,
                &stored_path.relative_path,
            ) {
                item_paths.insert(item.id.clone(), container_path);
            }
        }
        Ok(item_paths)
    }

    /// Returns the canonical local path of the item's default file-backed source, or `None` when
    /// the item has no indexed local file (for example SMB/FTP or URL-only sources).
    pub(crate) async fn item_local_file_path(
        &self,
        item: &CatalogItem,
    ) -> Result<Option<String>, CatalogError> {
        // Default source first, then the remaining versions in their stored order.
        let mut ordered = item.media_sources.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|source| !source.is_default);
        if ordered.is_empty() {
            return Ok(None);
        }
        let source_ids = ordered
            .iter()
            .map(|source| source.id.clone())
            .collect::<Vec<_>>();
        let stored_paths = self
            .database
            .list_local_source_paths_by_ids(&source_ids)
            .await?;
        for source_id in &source_ids {
            let local = stored_paths
                .iter()
                .filter(|stored| &stored.source_id == source_id)
                .find_map(|stored| joined_local_path(&stored.root_path, &stored.relative_path));
            if local.is_some() {
                return Ok(local);
            }
        }
        Ok(None)
    }

    pub(crate) async fn find_items(
        &self,
        principal: AccessPrincipal,
        item_ids: &[String],
    ) -> Result<HashMap<String, CatalogItem>, CatalogError> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let allowed_libraries = if principal.bypasses_library_access() {
            None
        } else {
            Some(
                self.access
                    .accessible_library_ids(principal)
                    .await?
                    .into_iter()
                    .collect::<HashSet<_>>(),
            )
        };
        let mut items = assemble_items(self.database.list_catalog_rows_by_ids(item_ids).await?);
        if let Some(allowed_libraries) = allowed_libraries {
            items.retain(|item| allowed_libraries.contains(&item.library_id));
        }
        if items.is_empty() {
            return Ok(HashMap::new());
        }
        let filtered_ids = items.iter().map(|item| item.id.clone()).collect::<Vec<_>>();
        let tag_ids = collect_image_tag_lookup_ids(&items);
        let source_ids = items
            .iter()
            .flat_map(|item| item.media_sources.iter().map(|source| source.id.clone()))
            .collect::<Vec<_>>();
        let (details, tags, chapters) = tokio::try_join!(
            self.database.list_catalog_details_by_ids(&filtered_ids),
            self.database.list_catalog_image_tags_by_ids(&tag_ids),
            async {
                if source_ids.is_empty() {
                    Ok(HashMap::new())
                } else {
                    self.database
                        .list_media_chapters_by_source_ids(&source_ids)
                        .await
                }
            },
        )?;
        for item in &mut items {
            if let Some(detail) = details.get(&item.id) {
                apply_catalog_detail(item, detail);
            }
            for source in &mut item.media_sources {
                source.chapters = chapters
                    .get(&source.id)
                    .map(|source_chapters| {
                        source_chapters.iter().map(CatalogChapter::from).collect()
                    })
                    .unwrap_or_default();
            }
        }
        apply_image_tags(&mut items, &tags);
        Ok(items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect())
    }

    /// Like [`Self::find_items`] for callers that only need titles, hierarchy ids, season
    /// numbers and season counts (the admin activity feed). It skips the ACL filter, the
    /// image-tag query and the chapter query; the last two dominate the cost of hydrating items
    /// the caller never renders artwork or chapter lists for.
    ///
    /// The admin activity feed is the only caller, and it runs in the server-management context,
    /// so this method does not accept a principal: a caller that must respect per-user library
    /// access has to use [`Self::find_items`]. Items returned here carry empty image tags and
    /// chapters, so a caller that renders cards or detail views must use [`Self::find_items`]
    /// as well.
    pub(crate) async fn find_item_summaries(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, CatalogItem>, CatalogError> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(item_ids),
            self.database.list_catalog_details_by_ids(item_ids),
        )?;
        let mut items = assemble_items(rows);
        for item in &mut items {
            if let Some(detail) = details.get(&item.id) {
                apply_catalog_detail(item, detail);
            }
        }
        Ok(items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect())
    }

    pub async fn find_item_by_media_source_id(
        &self,
        principal: AccessPrincipal,
        media_source_id: &str,
    ) -> Result<Option<CatalogItem>, CatalogError> {
        // Emby proxy lookups only need the source-bearing catalog rows. Avoid
        // loading detail metadata here; the normal item lookup retains the
        // richer response for clients addressing the item ID directly.
        let Some(item_id) = self
            .database
            .find_item_id_by_media_source_id(media_source_id)
            .await?
        else {
            return Ok(None);
        };
        if !self.access.can_view_item(principal, &item_id).await? {
            return Ok(None);
        }
        let rows = self.database.find_catalog_rows(&item_id).await?;
        Ok(assemble_items(rows).into_iter().next())
    }

    pub async fn populate_chapters(&self, items: &mut [CatalogItem]) -> Result<(), CatalogError> {
        let source_ids = items
            .iter()
            .flat_map(|item| item.media_sources.iter().map(|source| source.id.clone()))
            .collect::<Vec<_>>();
        let chapters = self
            .database
            .list_media_chapters_by_source_ids(&source_ids)
            .await?;
        for item in items {
            for source in &mut item.media_sources {
                source.chapters = chapters
                    .get(&source.id)
                    .map(|source_chapters| {
                        source_chapters.iter().map(CatalogChapter::from).collect()
                    })
                    .unwrap_or_default();
            }
        }
        Ok(())
    }

    pub async fn populate_image_tags(&self, items: &mut [CatalogItem]) -> Result<(), CatalogError> {
        if items.is_empty() {
            return Ok(());
        }
        let all_ids = collect_image_tag_lookup_ids(items);
        let tags = self
            .database
            .list_catalog_image_tags_by_ids(&all_ids)
            .await?;
        apply_image_tags(items, &tags);
        Ok(())
    }

    pub async fn search_items(
        &self,
        principal: AccessPrincipal,
        query: &str,
        like_query: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        let item_types = DEFAULT_SEARCH_ITEM_TYPES
            .iter()
            .map(|item_type| (*item_type).to_owned())
            .collect();
        self.search_items_with_types(principal, query, like_query, item_types, offset, limit)
            .await
    }

    pub async fn search_items_with_types(
        &self,
        principal: AccessPrincipal,
        query: &str,
        like_query: &str,
        item_types: Vec<String>,
        offset: i64,
        limit: i64,
    ) -> Result<CatalogPage, CatalogError> {
        self.search_items_with_types_and_total(
            principal, query, like_query, item_types, offset, limit, true,
        )
        .await
    }

    /// Search with the caller's choice of whether the total is computed. Callers that do not read
    /// the total pass `false`, so the backend can skip the window count that forces it to scan
    /// every match.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_items_with_types_and_total(
        &self,
        principal: AccessPrincipal,
        query: &str,
        like_query: &str,
        item_types: Vec<String>,
        offset: i64,
        limit: i64,
        include_total: bool,
    ) -> Result<CatalogPage, CatalogError> {
        self.search_items_scoped(
            principal,
            CatalogSearchScope::AllAccessible,
            query,
            like_query,
            item_types,
            offset,
            limit,
            include_total,
        )
        .await
    }

    /// Scoped catalog search bounded by [`CatalogSearchScope`]: all accessible libraries, a single
    /// verified library, or the descendant subtree / collection membership of one visible item.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_items_scoped(
        &self,
        principal: AccessPrincipal,
        scope: CatalogSearchScope,
        query: &str,
        like_query: &str,
        item_types: Vec<String>,
        offset: i64,
        limit: i64,
        include_total: bool,
    ) -> Result<CatalogPage, CatalogError> {
        self.apply_pending_search_reindex().await;
        let (library_ids, parent_item_id) = match scope {
            CatalogSearchScope::AllAccessible => {
                let ids = if principal.bypasses_library_access() {
                    None
                } else {
                    Some(self.access.accessible_library_ids(principal).await?)
                };
                (ids, None)
            }
            CatalogSearchScope::Library(library_id) => {
                let Some(library) = self.database.find_library(&library_id).await? else {
                    return Err(CatalogError::LibraryNotFound);
                };
                if !library.is_enabled {
                    return Err(CatalogError::LibraryNotFound);
                }
                if !self.access.can_view_library(principal, &library_id).await? {
                    return Err(CatalogError::AccessDenied);
                }
                (Some(vec![library_id]), None)
            }
            CatalogSearchScope::ParentItem(parent_id) => {
                let Some(parent) = self.find_item(principal, &parent_id).await? else {
                    return Err(CatalogError::LibraryNotFound);
                };
                let ids = if parent.library_id == GLOBAL_COLLECTION_LIBRARY_ID {
                    if principal.bypasses_library_access() {
                        None
                    } else {
                        Some(self.access.accessible_library_ids(principal).await?)
                    }
                } else {
                    Some(vec![parent.library_id])
                };
                (ids, Some(parent.id))
            }
        };
        let content_restrictions = self.content_restrictions_for_principal(principal).await?;
        let canonical_library_ids = library_ids.as_ref().map(|ids| {
            let mut sorted = ids.clone();
            sorted.sort();
            sorted
        });
        let key = SearchFlightKey {
            scoped_user_id: content_restrictions
                .as_ref()
                .map(|_| principal.user_id_string()),
            library_ids: canonical_library_ids,
            parent_item_id: parent_item_id.clone(),
            query: query.to_owned(),
            like_query: like_query.to_owned(),
            item_types: item_types.clone(),
            content_restriction_version: content_restrictions
                .as_ref()
                .map(|restrictions| restrictions.version),
            offset,
            limit,
            include_total,
        };
        let (key, flight) = self.search_flights.begin(key).await;
        match flight {
            SearchFlightHandle::Leader(flight) => {
                let service = self.clone();
                let registry = self.search_flights.clone();
                let task_key = key.clone();
                let task_flight = flight.clone();
                let task_query = query.to_owned();
                let task_like_query = like_query.to_owned();
                let task_library_ids = library_ids.clone();
                let task_parent_item_id = parent_item_id.clone();
                let task_item_types = item_types.clone();
                let task_content_restrictions = content_restrictions.clone();
                let task = tokio::spawn(async move {
                    let result = service
                        .search_items_uncached(CatalogSearchQuery {
                            query: &task_query,
                            like_query: &task_like_query,
                            item_types: &task_item_types,
                            library_ids: task_library_ids.as_deref(),
                            parent_item_id: task_parent_item_id.as_deref(),
                            offset,
                            limit,
                            content_restrictions: task_content_restrictions.as_ref(),
                            include_total,
                        })
                        .await;
                    let page = result.as_ref().ok().map(|page| Arc::new(page.clone()));
                    registry.finish(&task_key, &task_flight, page).await;
                    result
                });
                match task.await {
                    Ok(result) => result,
                    Err(error) => {
                        self.search_flights.finish(&key, &flight, None).await;
                        Err(CatalogError::Storage(StorageError::Serialization(format!(
                            "search worker stopped: {error}"
                        ))))
                    }
                }
            }
            SearchFlightHandle::Waiter(flight) => {
                if let Some(page) = flight.wait().await {
                    return Ok((*page).clone());
                }
                self.search_items_uncached(CatalogSearchQuery {
                    query,
                    like_query,
                    item_types: &item_types,
                    library_ids: library_ids.as_deref(),
                    parent_item_id: parent_item_id.as_deref(),
                    offset,
                    limit,
                    content_restrictions: content_restrictions.as_ref(),
                    include_total,
                })
                .await
            }
            SearchFlightHandle::Bypass => {
                self.search_items_uncached(CatalogSearchQuery {
                    query,
                    like_query,
                    item_types: &item_types,
                    library_ids: library_ids.as_deref(),
                    parent_item_id: parent_item_id.as_deref(),
                    offset,
                    limit,
                    content_restrictions: content_restrictions.as_ref(),
                    include_total,
                })
                .await
            }
        }
    }

    /// Resolves the authorized item and its ordered item-level ancestors (direct parent upward).
    /// Returns `Ok(None)` when the item does not exist or `principal` cannot view it.
    pub async fn list_item_ancestors(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
    ) -> Result<Option<(CatalogItem, Vec<CatalogItem>)>, CatalogError> {
        let Some(item) = self.find_item(principal, item_id).await? else {
            return Ok(None);
        };
        let raw_ancestor_ids = self.database.list_ancestor_item_ids(&item.id).await?;
        let mut seen = HashSet::with_capacity(raw_ancestor_ids.len() + 1);
        seen.insert(item.id.clone());
        let ancestor_ids = raw_ancestor_ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect::<Vec<_>>();
        if ancestor_ids.is_empty() {
            return Ok(Some((item, Vec::new())));
        }
        let (rows, details) = tokio::try_join!(
            self.database
                .list_ancestor_catalog_rows_by_ids(&ancestor_ids),
            self.database.list_catalog_details_by_ids(&ancestor_ids),
        )?;
        let mut items_by_id = assemble_items(rows)
            .into_iter()
            .map(|ancestor| (ancestor.id.clone(), ancestor))
            .collect::<HashMap<_, _>>();
        let mut ancestors = Vec::with_capacity(ancestor_ids.len());
        for ancestor_id in ancestor_ids {
            let Some(mut ancestor) = items_by_id.remove(&ancestor_id) else {
                continue;
            };
            if let Some(detail) = details.get(&ancestor_id) {
                apply_catalog_detail(&mut ancestor, detail);
            }
            ancestors.push(ancestor);
        }
        Ok(Some((item, ancestors)))
    }

    /// Applies queued search-reindex events before the query so a write made just before the
    /// request is already searchable. One bounded batch per request: a backlog is drained by the
    /// background worker instead of making one request pay for it.
    async fn apply_pending_search_reindex(&self) {
        const SEARCH_ON_READ_BATCH: i64 = 200;
        match self
            .database
            .drain_search_reindex(SEARCH_ON_READ_BATCH)
            .await
        {
            Ok(0) => {}
            Ok(items) => tracing::debug!(items, "search reindex applied on read"),
            Err(error) => tracing::warn!(%error, "search reindex on read failed"),
        }
    }

    async fn search_items_uncached(
        &self,
        search: CatalogSearchQuery<'_>,
    ) -> Result<CatalogPage, CatalogError> {
        let (ids, total) = self.database.search_catalog_item_ids(&search).await?;
        if ids.is_empty() {
            return Ok(CatalogPage::new(
                Vec::new(),
                total,
                search.offset,
                search.limit,
            ));
        }
        let (rows, details) = tokio::try_join!(
            self.database.list_catalog_rows_by_ids(&ids),
            self.database.list_catalog_details_by_ids(&ids),
        )?;
        let mut items_by_id = assemble_items(rows)
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut items = Vec::with_capacity(ids.len());
        for item_id in ids {
            // The row is only needed once; taking it out of the map avoids a deep clone per result.
            let Some(mut item) = items_by_id.remove(&item_id) else {
                continue;
            };
            if let Some(detail) = details.get(&item_id) {
                apply_catalog_detail(&mut item, detail);
            }
            items.push(item);
        }
        Ok(CatalogPage::new(items, total, search.offset, search.limit))
    }
}

fn collect_image_tag_lookup_ids(items: &[CatalogItem]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut all_ids = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id.as_str()) {
            all_ids.push(item.id.clone());
        }
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE")
            && let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
            && seen.insert(series_id)
        {
            all_ids.push(series_id.to_owned());
        }
    }
    all_ids
}

fn apply_image_tags(
    items: &mut [CatalogItem],
    tags: &HashMap<String, Vec<crate::storage::StoredCatalogImageTag>>,
) {
    for item in items {
        item.fanart_image_tags.clear();
        if let Some(item_tags) = tags.get(&item.id) {
            for tag in item_tags {
                if tag.image_type != "FANART" && tag.image_index != 0 {
                    continue;
                }
                match tag.image_type.as_str() {
                    "POSTER" => item.poster_image_tag = Some(tag.id.clone()),
                    "FANART" => item.fanart_image_tags.push(tag.id.clone()),
                    "THUMB" => item.thumb_image_tag = Some(tag.id.clone()),
                    "LOGO" => item.logo_image_tag = Some(tag.id.clone()),
                    "BANNER" => item.banner_image_tag = Some(tag.id.clone()),
                    "DISC" => item.disc_image_tag = Some(tag.id.clone()),
                    "ART" => item.art_image_tag = Some(tag.id.clone()),
                    "WALLPAPER" => item.wallpaper_image_tag = Some(tag.id.clone()),
                    _ => {}
                }
            }
            item.fanart_image_tag = item.fanart_image_tags.first().cloned();
        }
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE")
            && let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
            && let Some(series_tags) = tags.get(series_id)
        {
            let mut fanart = Vec::new();
            for tag in series_tags {
                match tag.image_type.as_str() {
                    "POSTER" if tag.image_index == 0 => {
                        item.series_primary_image_tag = Some(tag.id.clone())
                    }
                    "FANART" if tag.image_index == 0 => fanart.push(tag.id.clone()),
                    "LOGO" if tag.image_index == 0 => {
                        item.series_logo_image_tag = Some(tag.id.clone())
                    }
                    "THUMB" if tag.image_index == 0 => {
                        item.series_thumb_image_tag = Some(tag.id.clone())
                    }
                    _ => {}
                }
            }
            item.series_fanart_image_tags = fanart;
        }
    }
}

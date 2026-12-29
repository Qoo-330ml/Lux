use super::*;

#[derive(Clone)]
pub struct MetadataCandidateService {
    pub(super) database: Database,
}

impl MetadataCandidateService {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    pub async fn list_pending(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let total = self.database.count_pending_metadata_candidates().await?;
        let rows = self
            .database
            .list_pending_metadata_candidates(offset, limit)
            .await?;
        let item_ids = rows
            .iter()
            .map(|row| row.item_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let current_by_item = self
            .database
            .list_media_item_metadata_by_ids(&item_ids)
            .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let current = current_by_item.get(&row.item_id);
            items.push(candidate_view(row, current)?);
        }
        Ok(MetadataCandidatePage {
            items,
            total,
            offset,
            limit,
        })
    }

    pub async fn list_for_item(
        &self,
        item_id: &str,
        search: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let current = self
            .database
            .find_media_item_metadata(item_id)
            .await?
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        let search = search.map(str::trim).filter(|value| !value.is_empty());
        if search.is_some_and(|value| value.chars().count() > 128) {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        let total = self
            .database
            .count_pending_metadata_candidates_for_item(item_id, search)
            .await?;
        let rows = self
            .database
            .list_pending_metadata_candidates_for_item(item_id, search, offset, limit)
            .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(candidate_view(row, Some(&current))?);
        }
        Ok(MetadataCandidatePage {
            items,
            total,
            offset,
            limit,
        })
    }

    pub(super) async fn list_pending_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let limit = 50;
        let (rows, total) = self
            .database
            .list_pending_metadata_candidates_for_item_with_count(item_id, 0, limit)
            .await?;
        let items = rows
            .into_iter()
            .map(|row| candidate_view(row, Some(current)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(MetadataCandidatePage {
            items,
            total,
            offset: 0,
            limit,
        })
    }

    pub(super) async fn list_pending_after_search(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        reuse_current_snapshot: bool,
        automatic_match: bool,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let refreshed_current;
        let current = if reuse_current_snapshot {
            current
        } else {
            refreshed_current = self
                .database
                .find_media_item_metadata(item_id)
                .await?
                .ok_or(MetadataCandidateError::ItemNotFound)?;
            &refreshed_current
        };
        if automatic_match {
            let limit = 50;
            let (rows, total) = self
                .database
                .list_best_pending_metadata_candidates_for_item(item_id, limit, 2)
                .await?;
            let items = rows
                .into_iter()
                .map(|row| candidate_view(row, Some(current)))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(MetadataCandidatePage {
                items,
                total,
                offset: 0,
                limit,
            });
        }
        self.list_pending_for_current(item_id, current).await
    }

    /// Manual candidate searches reject items that are soft-deleted or whose library is
    /// disabled. This used to fall out of the media-strategy lookup that also supplied the
    /// (now removed) image-width policy; only its availability result remains. Automatic
    /// plans already carry a resolved policy and deliberately skip this read.
    pub(super) async fn ensure_candidate_item_available(
        &self,
        item_id: &str,
        plan: MetadataRequestPlan,
    ) -> Result<(), MetadataCandidateError> {
        if plan.image_policy.is_some() {
            return Ok(());
        }
        self.database
            .find_item_media_strategy_settings(item_id)
            .await?
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        Ok(())
    }

    pub async fn search_and_store(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::Manual,
                plan: MetadataRequestPlan::full(),
                current: None,
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: false,
            },
        )
        .await
    }

    pub async fn search_and_store_for_automatic_match(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticReuse,
                plan: MetadataRequestPlan::full(),
                current: None,
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: false,
            },
        )
        .await
    }

    /// Manual candidate search on the caller's snapshot of the item.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S3: the manual entry point already read
    /// the item (to reject `VIDEO` items), so the search must not read it a second time.
    #[cfg(test)]
    pub(crate) async fn search_and_store_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::Manual,
                plan: MetadataRequestPlan::full(),
                current: Some(current),
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: false,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_current_with_provider_ids(
        &self,
        item_id: &str,
        query: Option<&str>,
        year: Option<i32>,
        explicit_provider_ids: Option<&BTreeMap<String, String>>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query.unwrap_or_default(),
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::ManualSummary,
                plan: MetadataRequestPlan::full(),
                current: Some(current),
                explicit_provider_ids,
                skip_secondary_on_clear_winner: false,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_with_plan(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticReuse,
                plan,
                current: None,
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: true,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_with_plan_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticReuse,
                plan,
                current: Some(current),
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: true,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_fresh_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticFresh,
                plan: MetadataRequestPlan::full(),
                current: Some(current),
                explicit_provider_ids: None,
                skip_secondary_on_clear_winner: true,
            },
        )
        .await
    }

    pub(super) async fn search_and_store_with_mode(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        options: CandidateSearchOptions<'_>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let CandidateSearchOptions {
            mode,
            plan,
            current,
            explicit_provider_ids,
            skip_secondary_on_clear_winner,
        } = options;
        let automatic_match = matches!(
            mode,
            CandidateSearchMode::AutomaticReuse | CandidateSearchMode::AutomaticFresh
        );
        let reuse_current_snapshot = current.is_some();
        let fetched_current = if current.is_none() {
            Some(
                self.database
                    .find_media_item_metadata(item_id)
                    .await?
                    .ok_or(MetadataCandidateError::ItemNotFound)?,
            )
        } else {
            None
        };
        let current = current
            .or(fetched_current.as_ref())
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        if matches!(mode, CandidateSearchMode::AutomaticReuse)
            && let Some(page) = self
                .reuse_unexpired_automatic_candidates(
                    item_id,
                    current,
                    scraper,
                    plan,
                    skip_secondary_on_clear_winner,
                )
                .await?
        {
            return Ok(page);
        }
        let kind = match current.item_type.as_str() {
            "MOVIE" => MediaKind::Movie,
            "SERIES" => MediaKind::Series,
            "SEASON" | "EPISODE" => {
                return self
                    .search_child_and_store(
                        item_id,
                        query,
                        year,
                        scraper,
                        CandidateSearchContext {
                            current,
                            plan,
                            reuse_current_snapshot,
                            automatic_match,
                        },
                    )
                    .await;
            }
            _ => return Err(MetadataCandidateError::InvalidSearch),
        };
        let explicit_direct_id = explicit_provider_ids
            .and_then(|ids| provider_id_for_key(ids, scraper.provider_key()))
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.chars().count() <= 128
                    && !value.chars().any(char::is_control)
            })
            .map(str::to_owned);
        let parsed = parse_media_name(query, kind);
        let query = parsed
            .as_ref()
            .map(|value| value.title.as_str())
            .unwrap_or_else(|| query.trim());
        let year = year.or_else(|| parsed.as_ref().and_then(|value| value.production_year));
        if explicit_direct_id.is_none() && (query.is_empty() || query.chars().count() > 128) {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        if year.is_some_and(|value| !(1800..=2200).contains(&value)) {
            return Err(MetadataCandidateError::InvalidSearch);
        }

        let item_type = match kind {
            MediaKind::Movie => crate::application::scraper::ScraperItemType::Movie,
            MediaKind::Series => crate::application::scraper::ScraperItemType::Series,
            MediaKind::Episode => return Err(MetadataCandidateError::InvalidSearch),
        };
        self.ensure_candidate_item_available(item_id, plan).await?;
        let direct_provider_id = explicit_direct_id.or_else(|| {
            selected_scraper_provider_id(current, scraper).filter(|_| {
                if plan != MetadataRequestPlan::full() {
                    return true;
                }
                let same_title = crate::application::media_matching::normalize_title(query)
                    == crate::application::media_matching::normalize_title(&current.title);
                let same_year =
                    year.is_none_or(|year| current.production_year == Some(i64::from(year)));
                same_title && same_year
            })
        });
        let (response, direct_details, direct_bundle) = if let Some(provider_id) =
            direct_provider_id.as_deref()
        {
            let (bundle, details) = if plan.capability_count() > 1
                && matches!(
                    item_type,
                    crate::application::scraper::ScraperItemType::Movie
                        | crate::application::scraper::ScraperItemType::Series
                ) {
                match scraper
                    .bundle_generic(ScraperGetRequest::new(item_type, provider_id, "zh-CN"))
                    .await
                {
                    Ok(bundle) => {
                        let meta = bundle.metadata.clone();
                        (Some(bundle), Some(meta))
                    }
                    Err(error) if is_bundle_unsupported_error(&error) => {
                        if plan.needs_metadata || plan == MetadataRequestPlan::full() {
                            (
                                None,
                                Some(
                                    scraper
                                        .get_generic(ScraperGetRequest::new(
                                            item_type,
                                            provider_id,
                                            "zh-CN",
                                        ))
                                        .await
                                        .map_err(MetadataCandidateError::Scraper)?,
                                ),
                            )
                        } else {
                            (None, None)
                        }
                    }
                    Err(error) => return Err(MetadataCandidateError::Scraper(error)),
                }
            } else if plan.needs_metadata || plan == MetadataRequestPlan::full() {
                (
                    None,
                    Some(
                        scraper
                            .get_generic(ScraperGetRequest::new(item_type, provider_id, "zh-CN"))
                            .await
                            .map_err(MetadataCandidateError::Scraper)?,
                    ),
                )
            } else {
                (None, None)
            };
            let mut provider_ids = current_provider_ids(current);
            if let Some(details) = details.as_ref() {
                crate::application::metadata::merge_normalized_provider_ids_replacing(
                    &mut provider_ids,
                    &details.provider_ids,
                );
            }
            insert_provider_id_if_missing(&mut provider_ids, scraper.provider_key(), provider_id);
            (
                ScraperSearchResponse {
                    items: vec![ScraperSearchResult {
                        item_type: Some(item_type.as_str().to_owned()),
                        title: details
                            .as_ref()
                            .and_then(|value| value.title.clone())
                            .or_else(|| Some(current.title.clone())),
                        original_title: details
                            .as_ref()
                            .and_then(|value| value.original_title.clone())
                            .or_else(|| current.original_title.clone()),
                        overview: details
                            .as_ref()
                            .and_then(|value| value.overview.clone())
                            .or_else(|| current.overview.clone()),
                        production_year: details
                            .as_ref()
                            .and_then(|value| value.production_year)
                            .or_else(|| {
                                current
                                    .production_year
                                    .and_then(|value| i32::try_from(value).ok())
                            }),
                        premiere_date: details
                            .as_ref()
                            .and_then(|value| value.premiere_date.clone())
                            .or_else(|| current.premiere_date.clone()),
                        original_language: details
                            .as_ref()
                            .and_then(|value| value.original_language.clone())
                            .or_else(|| current.original_language.clone()),
                        provider_ids,
                        ..ScraperSearchResult::default()
                    }],
                },
                details,
                bundle,
            )
        } else {
            (
                search_generic(scraper, item_type, query, year, automatic_match)
                    .await
                    .map_err(MetadataCandidateError::Scraper)?,
                None,
                None,
            )
        };
        if automatic_match && response.items.is_empty() {
            return Ok(empty_candidate_page());
        }
        let expires_at = candidate_expiry();
        let automatic_search = matches!(
            mode,
            CandidateSearchMode::AutomaticReuse | CandidateSearchMode::AutomaticFresh
        );
        let exact_match_count = response
            .items
            .iter()
            .filter(|result| result.exact_match)
            .count();
        let mut results = response
            .items
            .into_iter()
            .take(20)
            .map(|result| {
                let verified_exact = exact_match_count == 1
                    && is_verified_exact_identifier_match(&current.title, query, scraper, &result);
                let score = if verified_exact {
                    Some(EXACT_IDENTIFIER_MATCH_SCORE)
                } else {
                    automatic_search.then(|| search_result_score(current, &result))
                };
                (result, score, verified_exact)
            })
            .collect::<Vec<_>>();
        if automatic_search {
            results.sort_by(|(_, left_score, _), (_, right_score, _)| {
                right_score
                    .unwrap_or_default()
                    .total_cmp(&left_score.unwrap_or_default())
            });
            results.truncate(2);
        }
        let store_manual_summaries = matches!(mode, CandidateSearchMode::ManualSummary)
            && direct_provider_id.is_none()
            && results.len() > 1;
        let mut first_automatic_candidate_score: Option<f64> = None;
        let mut pending_candidates = Vec::with_capacity(results.len());
        // One transaction for the whole loop (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`
        // S1): each candidate used to commit its own capability rows. A failure while resolving a
        // later candidate still commits what the earlier ones produced, so the flush runs before
        // the error leaves this function.
        let mut capability_writes = Vec::with_capacity(results.len());
        for (result_index, (result, precomputed_score, verified_exact)) in
            results.into_iter().enumerate()
        {
            let Some((provider, provider_id)) = scraper.selected_provider_entry(&result) else {
                continue;
            };
            let provider = provider.to_owned();
            let provider_id = provider_id.to_owned();
            if store_manual_summaries {
                pending_candidates.push((
                    summary_candidate_metadata(
                        current,
                        query,
                        scraper,
                        result,
                        provider,
                        provider_id,
                        precomputed_score,
                    ),
                    expires_at,
                ));
                continue;
            }
            let skip_secondary_automatic = automatic_search
                && result_index > 0
                && ((!plan.needs_metadata && plan != MetadataRequestPlan::full())
                    || (skip_secondary_on_clear_winner
                        && first_automatic_candidate_score.is_some_and(|first_score| {
                            let challenger_score = precomputed_score
                                .unwrap_or_else(|| search_result_score(current, &result));
                            automatic_candidate_is_clear_winner(
                                first_score,
                                current.production_year,
                                &result,
                                challenger_score,
                            )
                        })));
            if skip_secondary_automatic {
                pending_candidates.push((
                    summary_candidate_metadata(
                        current,
                        query,
                        scraper,
                        result,
                        provider,
                        provider_id,
                        precomputed_score,
                    ),
                    expires_at,
                ));
                continue;
            }
            let bundle = if let Some(bundle) = direct_bundle.as_ref() {
                Some(bundle.clone())
            } else if direct_details.is_none()
                && plan.capability_count() > 1
                && matches!(
                    item_type,
                    crate::application::scraper::ScraperItemType::Movie
                        | crate::application::scraper::ScraperItemType::Series
                )
            {
                scraper
                    .bundle_generic(ScraperGetRequest::new(
                        item_type,
                        provider_id.clone(),
                        "zh-CN",
                    ))
                    .await
                    .ok()
            } else {
                None
            };
            let details = if direct_details.is_some() {
                direct_details.clone()
            } else if let Some(bundle) = bundle.as_ref() {
                Some(bundle.metadata.clone())
            } else if plan.needs_metadata {
                match scraper
                    .get_generic(crate::application::scraper::ScraperGetRequest::new(
                        item_type,
                        provider_id.clone(),
                        "zh-CN",
                    ))
                    .await
                {
                    Ok(details) => Some(details),
                    Err(error) => {
                        self.record_capability_writes(item_id, &capability_writes)
                            .await?;
                        return Err(MetadataCandidateError::Scraper(error));
                    }
                }
            } else {
                None
            };
            let title = result
                .title
                .clone()
                .or_else(|| details.as_ref().and_then(|value| value.title.clone()))
                .or_else(|| result.original_title.clone())
                .unwrap_or_else(|| query.to_owned());
            let mut capability_results = Vec::new();
            let mut capability_failures = Vec::new();
            let image_original_language = details
                .as_ref()
                .and_then(|value| value.original_language.clone())
                .or_else(|| result.original_language.clone());
            let (images_response, credits, external_ids, trailers) = if let Some(bundle) = bundle {
                let bundle_images = bundle.images;
                capability_results.extend([
                    MetadataCapabilityResult {
                        capability: CAPABILITY_CREDITS,
                        has_data: !bundle.credits.cast.is_empty()
                            || !bundle.credits.crew.is_empty(),
                    },
                    MetadataCapabilityResult {
                        capability: CAPABILITY_EXTERNAL_IDS,
                        has_data: !bundle.external_ids.provider_ids.is_empty(),
                    },
                    MetadataCapabilityResult {
                        capability: CAPABILITY_TRAILERS,
                        has_data: bundle.trailers.trailers.iter().any(|trailer| {
                            trailer.url.as_deref().is_some_and(|url| !url.is_empty())
                        }),
                    },
                ]);
                (
                    Some(bundle_images),
                    bundle.credits,
                    Some(bundle.external_ids),
                    bundle
                        .trailers
                        .trailers
                        .into_iter()
                        .filter_map(|trailer| trailer.url)
                        .collect(),
                )
            } else {
                let (images_response, credits_result, external_ids_result, trailers_result) = tokio::join!(
                    async {
                        if plan.needs_images {
                            let mut image_request =
                                crate::application::scraper::ScraperImageRequest::new(
                                    item_type,
                                    provider_id.clone(),
                                    "zh-CN",
                                );
                            image_request.original_language = image_original_language.clone();
                            scraper.images_generic(image_request).await.ok()
                        } else {
                            None
                        }
                    },
                    async {
                        if (plan.needs_credits || plan.needs_actor_profiles)
                            && matches!(
                                item_type,
                                crate::application::scraper::ScraperItemType::Movie
                                    | crate::application::scraper::ScraperItemType::Series
                            )
                        {
                            Some(
                                scraper
                                    .credits_generic(
                                        crate::application::scraper::ScraperGetRequest::new(
                                            item_type,
                                            provider_id.clone(),
                                            "zh-CN",
                                        ),
                                    )
                                    .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if plan.needs_external_ids && item_type == ScraperItemType::Movie {
                            Some(
                                scraper
                                    .external_ids_generic(ScraperGetRequest::new(
                                        item_type,
                                        provider_id.clone(),
                                        "zh-CN",
                                    ))
                                    .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if plan.needs_trailers
                            && matches!(item_type, ScraperItemType::Movie | ScraperItemType::Series)
                        {
                            Some(
                                scraper
                                    .trailers_generic(ScraperGetRequest::new(
                                        item_type,
                                        provider_id.clone(),
                                        "zh-CN",
                                    ))
                                    .await,
                            )
                        } else {
                            None
                        }
                    }
                );
                let credits = match credits_result {
                    Some(Ok(value)) => {
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_CREDITS,
                            has_data: !value.cast.is_empty() || !value.crew.is_empty(),
                        });
                        value
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_CREDITS, error));
                        crate::application::scraper::ScraperCreditsResponse::default()
                    }
                    None => crate::application::scraper::ScraperCreditsResponse::default(),
                };
                let external_ids = match external_ids_result {
                    Some(Ok(value)) => {
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_EXTERNAL_IDS,
                            has_data: !value.provider_ids.is_empty(),
                        });
                        Some(value)
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_EXTERNAL_IDS, error));
                        None
                    }
                    None => None,
                };
                let trailers = match trailers_result {
                    Some(Ok(response)) => {
                        let trailers = response
                            .trailers
                            .into_iter()
                            .filter_map(|trailer| trailer.url)
                            .collect::<Vec<_>>();
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_TRAILERS,
                            has_data: !trailers.is_empty(),
                        });
                        trailers
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_TRAILERS, error));
                        Vec::new()
                    }
                    None => Vec::new(),
                };
                (images_response, credits, external_ids, trailers)
            };
            let now = current_unix_timestamp();
            let mut transient_capability_failures = Vec::new();
            for (capability, error) in capability_failures {
                if capability_error_is_permanent(&error) {
                    capability_results.push(MetadataCapabilityResult {
                        capability,
                        has_data: false,
                    });
                } else {
                    transient_capability_failures.push(capability);
                }
            }
            if !capability_results.is_empty() || !transient_capability_failures.is_empty() {
                capability_writes.push(MetadataCapabilityWrite {
                    provider: scraper.provider_key().to_owned(),
                    provider_id: provider_id.clone(),
                    results: capability_results,
                    transient_failures: transient_capability_failures,
                    now,
                });
            }
            if plan.needs_images
                && images_response
                    .as_ref()
                    .is_some_and(|response| response.images.is_empty())
                && let Err(error) = self
                    .record_explicitly_unavailable_images(
                        item_id,
                        &current.item_type,
                        plan,
                        scraper,
                        &provider_id,
                        details
                            .as_ref()
                            .and_then(|value| value.poster_url.as_deref()),
                        details
                            .as_ref()
                            .and_then(|value| value.backdrop_url.as_deref()),
                    )
                    .await
            {
                self.record_capability_writes(item_id, &capability_writes)
                    .await?;
                return Err(error);
            }
            let actors = generic_candidate_actors(&credits.cast);
            let mut provider_ids = details
                .as_ref()
                .map(|value| {
                    crate::application::metadata::normalize_provider_ids(&value.provider_ids)
                })
                .unwrap_or_default();
            insert_provider_id_if_missing(&mut provider_ids, scraper.provider_key(), &provider_id);
            if let Some(external_ids) = external_ids {
                crate::application::metadata::merge_normalized_provider_ids_replacing(
                    &mut provider_ids,
                    &external_ids.provider_ids,
                );
            }
            let candidate = CandidateMetadata {
                title,
                original_title: details
                    .as_ref()
                    .and_then(|value| value.original_title.clone())
                    .or(result.original_title),
                overview: details
                    .as_ref()
                    .and_then(|value| value.overview.clone())
                    .or(result.overview),
                tagline: details.as_ref().and_then(|value| value.tagline.clone()),
                website: details.as_ref().and_then(|value| value.website.clone()),
                release_date: details
                    .as_ref()
                    .and_then(|value| value.premiere_date.clone())
                    .or(result.premiere_date),
                end_date: details.as_ref().and_then(|value| value.end_date.clone()),
                status: details.as_ref().and_then(|value| value.status.clone()),
                set_name: details.as_ref().and_then(|value| value.set_name.clone()),
                set_id: details.as_ref().and_then(|value| value.set_id.clone()),
                collection_name: details
                    .as_ref()
                    .and_then(|value| value.collection.as_ref()?.name.clone()),
                collection_provider_id: details
                    .as_ref()
                    .and_then(|value| value.collection.as_ref()?.provider_id.clone()),
                poster_url: details
                    .as_ref()
                    .and_then(|value| value.poster_url.clone())
                    .or(result.image_url),
                backdrop_url: details
                    .as_ref()
                    .and_then(|value| value.backdrop_url.clone())
                    .or(result.backdrop_image_url),
                production_year: details
                    .as_ref()
                    .and_then(|value| value.production_year)
                    .or(result.production_year),
                rating: details
                    .as_ref()
                    .and_then(|value| value.rating)
                    .or(result.rating),
                original_language: details
                    .as_ref()
                    .and_then(|value| value.original_language.clone())
                    .or(result.original_language),
                runtime: details.as_ref().and_then(|value| value.runtime),
                votes: details.as_ref().and_then(|value| value.votes),
                certification: details
                    .as_ref()
                    .and_then(|value| value.certification.clone()),
                countries: details
                    .as_ref()
                    .map(|value| value.countries.clone())
                    .unwrap_or_default(),
                genres: details
                    .as_ref()
                    .map(|value| value.genres.clone())
                    .unwrap_or_default(),
                studios: details
                    .as_ref()
                    .map(|value| value.studios.clone())
                    .unwrap_or_default(),
                provider_ids,
                directors: generic_candidate_crew(&credits.crew, CrewRole::Director),
                writers: generic_candidate_crew(&credits.crew, CrewRole::Writer),
                trailers,
                provider,
                provider_id,
                images: images_response
                    .as_ref()
                    .map(|response| candidate_images_by_type(&response.images, item_type))
                    .unwrap_or_default(),
                image_crops: images_response
                    .as_ref()
                    .map(|response| candidate_image_crops(&response.images, item_type))
                    .unwrap_or_default(),
                actors,
                metadata_fetched: details.is_some(),
                score: direct_provider_id
                    .as_ref()
                    .map(|_| 100.0)
                    .or_else(|| verified_exact.then_some(EXACT_IDENTIFIER_MATCH_SCORE)),
            };
            if automatic_search && first_automatic_candidate_score.is_none() {
                let candidate_score = candidate.score.unwrap_or_else(|| {
                    metadata_match_score(
                        &current.title,
                        current.production_year,
                        Some(&candidate.title),
                        candidate.original_title.as_deref(),
                        candidate.production_year,
                    )
                });
                first_automatic_candidate_score = Some(candidate_score);
            }
            pending_candidates.push((candidate, expires_at));
        }
        self.record_capability_writes(item_id, &capability_writes)
            .await?;
        self.store_candidates(item_id, current, pending_candidates)
            .await?;
        self.list_pending_after_search(item_id, current, reuse_current_snapshot, automatic_match)
            .await
    }

    /// Commits every candidate's capability rows in one transaction.
    ///
    /// The candidate loop collects `(provider, provider_id)` writes and calls this once, so a
    /// manual search of 20 results costs one metadata write transaction instead of one per
    /// result (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S1).
    pub(super) async fn record_capability_writes(
        &self,
        item_id: &str,
        writes: &[MetadataCapabilityWrite<'_>],
    ) -> Result<(), MetadataCandidateError> {
        self.database
            .record_metadata_capability_writes(item_id, writes)
            .await
            .map_err(MetadataCandidateError::Storage)
    }

    pub(super) async fn reuse_unexpired_automatic_candidates(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
        skip_secondary_on_clear_winner: bool,
    ) -> Result<Option<MetadataCandidatePage>, MetadataCandidateError> {
        let provider_key = provider_key_from_plugin_id(scraper.provider_key());
        let mut rows = self
            .database
            .list_unexpired_pending_metadata_candidates_for_item(item_id, &provider_key, 50)
            .await?;
        rows.retain(|row| provider_key_from_plugin_id(&row.provider) == provider_key);
        rows.truncate(2);
        if rows.is_empty() {
            return Ok(None);
        }
        let mut candidate_values = Vec::with_capacity(rows.len());
        if plan.needs_metadata {
            let item_type = match current.item_type.as_str() {
                "MOVIE" => ScraperItemType::Movie,
                "SERIES" => ScraperItemType::Series,
                _ => return Ok(None),
            };
            let first_row_clear_winner = skip_secondary_on_clear_winner
                && rows
                    .first()
                    .is_some_and(|row| row.score >= MAX_TITLE_YEAR_MATCH_SCORE);
            for (index, row) in rows.iter_mut().enumerate() {
                let mut value =
                    serde_json::from_str::<Value>(&row.candidate_json).map_err(|error| {
                        MetadataCandidateError::InvalidCandidateJson(error.to_string())
                    })?;
                if (index == 0 || !first_row_clear_winner)
                    && !Self::candidate_metadata_was_fetched(&value)
                {
                    let details = scraper
                        .get_generic(ScraperGetRequest::new(
                            item_type,
                            row.provider_id.clone(),
                            "zh-CN",
                        ))
                        .await
                        .map_err(MetadataCandidateError::Scraper)?;
                    value = Self::merge_scraper_metadata_into_candidate(value, &details)?;
                    let candidate_json = serde_json::to_string(&value).map_err(|error| {
                        MetadataCandidateError::InvalidCandidateJson(error.to_string())
                    })?;
                    if !self
                        .database
                        .update_pending_metadata_candidate_json(item_id, &row.id, &candidate_json)
                        .await?
                    {
                        return Ok(None);
                    }
                    row.candidate_json = candidate_json;
                }
                candidate_values.push(Some(value));
            }
        }
        let items = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let candidate = candidate_values.get_mut(index).and_then(Option::take);
                match candidate {
                    Some(candidate) => Ok(candidate_view_with_value(row, Some(current), candidate)),
                    None => candidate_view(row, Some(current)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let total = i64::try_from(items.len()).unwrap_or(i64::MAX);
        Ok(Some(MetadataCandidatePage {
            items,
            total,
            offset: 0,
            limit: 50,
        }))
    }

    pub(super) fn candidate_metadata_was_fetched(candidate: &Value) -> bool {
        candidate
            .get("metadataFetched")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && candidate
                .get("metadataDetailsVersion")
                .and_then(Value::as_u64)
                .is_some_and(|version| version >= CANDIDATE_METADATA_DETAILS_VERSION)
    }

    pub(super) fn merge_scraper_metadata_into_candidate(
        mut value: Value,
        details: &ScraperMetadata,
    ) -> Result<Value, MetadataCandidateError> {
        let mut provider_ids = candidate_provider_ids(&value)
            .map_err(|error| MetadataCandidateError::InvalidCandidateJson(error.to_string()))?;
        crate::application::metadata::merge_normalized_provider_ids_replacing(
            &mut provider_ids,
            &details.provider_ids,
        );
        let object = value.as_object_mut().ok_or_else(|| {
            MetadataCandidateError::InvalidCandidateJson("candidate must be an object".to_owned())
        })?;

        macro_rules! set_optional {
            ($field:ident, $key:literal) => {
                if let Some(value) = details.$field.as_ref() {
                    object.insert($key.to_owned(), json!(value));
                }
            };
        }
        set_optional!(title, "title");
        set_optional!(original_title, "originalTitle");
        set_optional!(overview, "overview");
        set_optional!(tagline, "tagline");
        set_optional!(website, "website");
        set_optional!(production_year, "productionYear");
        set_optional!(rating, "rating");
        set_optional!(votes, "votes");
        set_optional!(runtime, "runtime");
        set_optional!(premiere_date, "premiereDate");
        set_optional!(original_language, "originalLanguage");
        set_optional!(end_date, "endDate");
        set_optional!(status, "status");
        set_optional!(set_name, "setName");
        set_optional!(set_id, "setId");
        set_optional!(poster_url, "posterUrl");
        set_optional!(backdrop_url, "backdropUrl");
        set_optional!(certification, "certification");
        if !details.genres.is_empty() {
            object.insert("genres".to_owned(), json!(details.genres));
        }
        if !details.countries.is_empty() {
            object.insert("countries".to_owned(), json!(details.countries));
        }
        if !details.studios.is_empty() {
            object.insert("studios".to_owned(), json!(details.studios));
        }
        object.insert("providerIds".to_owned(), json!(provider_ids));
        object.insert("metadataFetched".to_owned(), Value::Bool(true));
        object.insert(
            "metadataDetailsVersion".to_owned(),
            Value::from(CANDIDATE_METADATA_DETAILS_VERSION),
        );
        Ok(value)
    }

    pub(super) async fn search_child_and_store(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        context: CandidateSearchContext<'_>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let CandidateSearchContext {
            current,
            plan,
            reuse_current_snapshot,
            automatic_match,
        } = context;
        let item_type = match current.item_type.as_str() {
            "SEASON" => ScraperItemType::Season,
            "EPISODE" => ScraperItemType::Episode,
            _ => return Err(MetadataCandidateError::InvalidSearch),
        };
        self.ensure_candidate_item_available(item_id, plan).await?;
        let season_number = current
            .season_number
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| (-1..=1000).contains(value))
            .ok_or(MetadataCandidateError::InvalidSearch)?;
        let episode_number = match item_type {
            ScraperItemType::Episode => Some(
                current
                    .episode_number
                    .and_then(|value| i32::try_from(value).ok())
                    .filter(|value| (0..=10000).contains(value))
                    .ok_or(MetadataCandidateError::InvalidSearch)?,
            ),
            ScraperItemType::Season => None,
            _ => None,
        };
        let raw_series_query = current
            .series_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(query.trim());
        let parsed = parse_media_name(raw_series_query, MediaKind::Series);
        let series_query = parsed
            .as_ref()
            .map(|value| value.title.as_str())
            .unwrap_or_else(|| raw_series_query.trim());
        let series_year = year.or_else(|| {
            current
                .series_production_year
                .and_then(|value| i32::try_from(value).ok())
        });
        if series_query.is_empty() || series_query.chars().count() > 128 {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        if series_year.is_some_and(|value| !(1800..=2200).contains(&value)) {
            return Err(MetadataCandidateError::InvalidSearch);
        }

        let parents = self
            .parent_providers(current, scraper, series_query, series_year, automatic_match)
            .await?;
        if parents.is_empty() {
            if automatic_match {
                return Ok(empty_candidate_page());
            }
            return Err(MetadataCandidateError::Scraper(ScraperError::Provider(
                "series scraper returned no candidates".to_owned(),
            )));
        }
        let expires_at = candidate_expiry();
        let mut stored_candidates = Vec::with_capacity(parents.len());
        let mut last_error: Option<ScraperError> = None;
        for parent in parents {
            let request = match item_type {
                ScraperItemType::Season => {
                    ScraperGetRequest::for_season(&parent.provider_id, season_number, "zh-CN")
                }
                ScraperItemType::Episode => ScraperGetRequest::for_episode(
                    &parent.provider_id,
                    season_number,
                    episode_number.unwrap_or_default(),
                    "zh-CN",
                ),
                _ => continue,
            };
            let selected_child_provider_id = selected_scraper_provider_id(current, scraper);
            let metadata_fetched = plan.needs_metadata || selected_child_provider_id.is_none();
            let (metadata_result, mut images_response) = tokio::join!(
                async {
                    if metadata_fetched {
                        scraper.get_generic(request).await
                    } else {
                        Ok(ScraperMetadata {
                            item_type: Some(item_type.as_str().to_owned()),
                            title: Some(current.title.clone()),
                            original_title: current.original_title.clone(),
                            overview: current.overview.clone(),
                            production_year: current
                                .production_year
                                .and_then(|value| i32::try_from(value).ok()),
                            premiere_date: current.premiere_date.clone(),
                            original_language: current.original_language.clone(),
                            provider_ids: current_provider_ids(current),
                            ..ScraperMetadata::default()
                        })
                    }
                },
                async {
                    if plan.needs_images {
                        let mut image_request =
                            ScraperImageRequest::new(item_type, &parent.provider_id, "zh-CN");
                        image_request.original_language = current.original_language.clone();
                        image_request.season_number = Some(season_number);
                        image_request.episode_number = episode_number;
                        scraper.images_generic(image_request).await.ok()
                    } else {
                        None
                    }
                }
            );
            let metadata = match metadata_result {
                Ok(metadata) => metadata,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            let Some(provider_id) = selected_child_provider_id
                .or_else(|| selected_metadata_provider_id(&metadata, &parent.provider))
            else {
                continue;
            };
            if plan.needs_images
                && current.original_language.is_none()
                && images_response
                    .as_ref()
                    .is_some_and(|response| response.original_language_mode)
                && let Some(discovered_language) = metadata
                    .original_language
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            {
                let mut image_request =
                    ScraperImageRequest::new(item_type, &parent.provider_id, "zh-CN");
                image_request.original_language = Some(discovered_language.to_owned());
                image_request.season_number = Some(season_number);
                image_request.episode_number = episode_number;
                if let Ok(refreshed) = scraper.images_generic(image_request).await {
                    images_response = Some(refreshed);
                }
            }
            if images_response
                .as_ref()
                .is_some_and(|response| response.images.is_empty())
            {
                self.record_explicitly_unavailable_images(
                    item_id,
                    &current.item_type,
                    plan,
                    scraper,
                    &parent.provider_id,
                    metadata.poster_url.as_deref(),
                    metadata.backdrop_url.as_deref(),
                )
                .await?;
            }
            let images = images_response.unwrap_or_default();
            let title = metadata
                .title
                .clone()
                .or_else(|| metadata.original_title.clone())
                .unwrap_or_else(|| current.title.clone());
            let mut provider_ids =
                crate::application::metadata::normalize_provider_ids(&metadata.provider_ids);
            insert_provider_id_if_missing(&mut provider_ids, &parent.provider, &parent.provider_id);
            stored_candidates.push((
                CandidateMetadata {
                    title,
                    original_title: metadata.original_title,
                    overview: metadata.overview,
                    release_date: metadata.premiere_date,
                    end_date: metadata.end_date,
                    status: metadata.status,
                    production_year: metadata.production_year,
                    rating: metadata.rating,
                    original_language: metadata.original_language,
                    tagline: metadata.tagline,
                    website: metadata.website,
                    set_name: metadata.set_name,
                    set_id: metadata.set_id,
                    collection_name: metadata
                        .collection
                        .as_ref()
                        .and_then(|collection| collection.name.clone()),
                    collection_provider_id: metadata
                        .collection
                        .as_ref()
                        .and_then(|collection| collection.provider_id.clone()),
                    poster_url: metadata.poster_url,
                    backdrop_url: metadata.backdrop_url,
                    runtime: metadata.runtime,
                    votes: metadata.votes,
                    certification: metadata.certification,
                    countries: metadata.countries,
                    genres: metadata.genres,
                    studios: metadata.studios,
                    provider_ids,
                    directors: Vec::new(),
                    writers: Vec::new(),
                    trailers: Vec::new(),
                    provider: parent.provider,
                    provider_id,
                    images: candidate_images_by_type(&images.images, item_type),
                    image_crops: candidate_image_crops(&images.images, item_type),
                    actors: Vec::new(),
                    metadata_fetched,
                    score: Some(parent.score),
                },
                expires_at,
            ));
        }
        if stored_candidates.is_empty() {
            return Err(MetadataCandidateError::Scraper(last_error.unwrap_or_else(
                || ScraperError::Provider("scraper returned no child metadata".to_owned()),
            )));
        }
        self.store_candidates(item_id, current, stored_candidates)
            .await?;
        self.list_pending_after_search(item_id, current, reuse_current_snapshot, automatic_match)
            .await
    }

    pub(super) async fn parent_providers(
        &self,
        current: &StoredMediaMetadata,
        scraper: &ScraperProvider,
        series_query: &str,
        series_year: Option<i32>,
        allow_empty_result: bool,
    ) -> Result<Vec<ParentProvider>, MetadataCandidateError> {
        if let (Some(provider), Some(provider_id)) = (
            current.series_provider_name.as_deref(),
            current
                .series_provider_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
        ) && provider_matches_scraper(provider, scraper)
        {
            return Ok(vec![ParentProvider {
                provider: provider.to_owned(),
                provider_id: provider_id.to_owned(),
                score: 100.0,
            }]);
        }
        if let Some(series_item_id) = current.series_item_id.as_deref() {
            if let Some(series_provider_ids_json) = self
                .database
                .find_media_item_provider_ids_json(series_item_id)
                .await?
            {
                let series_provider_ids =
                    crate::application::metadata::parse_normalized_provider_ids_json(Some(
                        &series_provider_ids_json,
                    ));
                if let Some(provider_id) =
                    provider_id_for_key(&series_provider_ids, scraper.provider_key())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                {
                    let canonical_provider = provider_key_from_plugin_id(scraper.provider_key());
                    let provider = if canonical_provider.is_empty() {
                        scraper.provider_key().to_owned()
                    } else {
                        canonical_provider
                    };
                    return Ok(vec![ParentProvider {
                        provider,
                        provider_id: provider_id.to_owned(),
                        score: 100.0,
                    }]);
                }
            }
            let candidates = self
                .database
                .list_pending_metadata_candidates_for_item(series_item_id, None, 0, 20)
                .await?;
            // Keep each child bounded to one parent identity matching the active scraper;
            // alternatives remain on the series.
            if let Some(candidate) = candidates
                .into_iter()
                .filter(|candidate| provider_matches_scraper(&candidate.provider, scraper))
                .max_by(|left, right| left.score.total_cmp(&right.score))
            {
                return Ok(vec![ParentProvider {
                    provider: candidate.provider,
                    provider_id: candidate.provider_id,
                    score: candidate.score,
                }]);
            }
        }
        let response = search_generic(
            scraper,
            ScraperItemType::Series,
            series_query,
            series_year,
            allow_empty_result,
        )
        .await
        .map_err(MetadataCandidateError::Scraper)?;
        let best = response
            .items
            .into_iter()
            .filter_map(|result| {
                let (provider, provider_id) = scraper.selected_provider_entry(&result)?;
                Some(ParentProvider {
                    provider: provider.to_owned(),
                    provider_id: provider_id.to_owned(),
                    score: metadata_match_score(
                        current.series_title.as_deref().unwrap_or(series_query),
                        current.series_production_year,
                        result.title.as_deref(),
                        result.original_title.as_deref(),
                        result.production_year,
                    ),
                })
            })
            .max_by(|left, right| left.score.total_cmp(&right.score));
        Ok(best.into_iter().collect())
    }

    pub(super) async fn store_candidates(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        candidates: Vec<(CandidateMetadata, Option<i64>)>,
    ) -> Result<(), MetadataCandidateError> {
        let prepared = candidates
            .into_iter()
            .map(|(candidate, expires_at)| {
                let score = candidate.score.unwrap_or_else(|| {
                    metadata_match_score(
                        &current.title,
                        current.production_year,
                        Some(&candidate.title),
                        candidate.original_title.as_deref(),
                        candidate.production_year,
                    )
                });
                let provider = candidate.provider.clone();
                let provider_id = candidate.provider_id.clone();
                let candidate_json = json!({
                    "title": candidate.title,
                    "originalTitle": candidate.original_title,
                    "overview": candidate.overview,
                    "tagline": candidate.tagline,
                    "website": candidate.website,
                    "releaseDate": candidate.release_date,
                    "premiereDate": candidate.release_date,
                    "endDate": candidate.end_date,
                    "status": candidate.status,
                    "setName": candidate.set_name,
                    "setId": candidate.set_id,
                    "collectionName": candidate.collection_name,
                    "collectionProviderId": candidate.collection_provider_id,
                    "posterUrl": candidate.poster_url,
                    "backdropUrl": candidate.backdrop_url,
                    "productionYear": candidate.production_year,
                    "rating": candidate.rating,
                    "votes": candidate.votes,
                    "runtime": candidate.runtime,
                    "certification": candidate.certification,
                    "countries": candidate.countries,
                    "genres": candidate.genres,
                    "studios": candidate.studios,
                    "providerIds": candidate.provider_ids,
                    "directors": candidate.directors,
                    "writers": candidate.writers,
                    "trailers": candidate.trailers,
                    "originalLanguage": candidate.original_language,
                    "images": candidate.images,
                    "imageCrops": candidate.image_crops,
                    "actors": candidate.actors,
                    "metadataFetched": candidate.metadata_fetched,
                    "metadataDetailsVersion": candidate
                        .metadata_fetched
                        .then_some(CANDIDATE_METADATA_DETAILS_VERSION),
                })
                .to_string();
                PreparedMetadataCandidate {
                    id: uuid::Uuid::now_v7().to_string(),
                    provider,
                    provider_id,
                    candidate_json,
                    score,
                    expires_at,
                }
            })
            .collect::<Vec<_>>();
        let inputs = prepared
            .iter()
            .map(|candidate| NewMetadataCandidate {
                id: &candidate.id,
                item_id,
                provider: &candidate.provider,
                provider_id: &candidate.provider_id,
                candidate_json: &candidate.candidate_json,
                score: candidate.score,
                expires_at: candidate.expires_at,
            })
            .collect::<Vec<_>>();
        self.database
            .insert_metadata_candidates(&inputs)
            .await
            .map_err(MetadataCandidateError::Storage)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_explicitly_unavailable_images(
        &self,
        item_id: &str,
        item_type: &str,
        plan: MetadataRequestPlan,
        scraper: &ScraperProvider,
        provider_id: &str,
        poster_url: Option<&str>,
        backdrop_url: Option<&str>,
    ) -> Result<(), MetadataCandidateError> {
        let image_types =
            explicitly_unavailable_image_types_for_plan(plan, item_type, poster_url, backdrop_url);
        if image_types.is_empty() {
            return Ok(());
        }
        let canonical_source = provider_key_from_plugin_id(scraper.provider_key());
        let source = if canonical_source.is_empty() {
            scraper.provider_key()
        } else {
            canonical_source.as_str()
        };
        let now = current_unix_timestamp();
        let mut candidate_keys = Vec::with_capacity(image_types.len());
        for image_type in &image_types {
            candidate_keys.push((
                *image_type,
                image_no_candidate_key(source, image_type, provider_id),
            ));
        }
        let unavailable = candidate_keys
            .iter()
            .map(|(image_type, candidate_key)| MetadataImageUnavailable {
                image_type,
                candidate_key,
            })
            .collect::<Vec<_>>();
        self.database
            .mark_metadata_images_unavailable(item_id, &unavailable, now)
            .await
            .map_err(MetadataCandidateError::Storage)
    }
}

/// Image types an empty typed-image response may mark as unavailable for good.
///
/// An empty `metadata.images` result only means the provider has no *typed* image entries. When
/// the same response's metadata payload still carries a poster or backdrop URL, that artwork is
/// not missing: the candidate keeps the URL and Lux downloads it as a fallback. Recording
/// `NO_IMAGE` for those types would drop the artwork and make every later fill-missing run skip
/// the item, because the missing image is treated as settled.
pub(super) fn explicitly_unavailable_image_types(
    poster_url: Option<&str>,
    backdrop_url: Option<&str>,
) -> Vec<&'static str> {
    let has_poster = poster_url.is_some_and(|url| !url.trim().is_empty());
    let has_backdrop = backdrop_url.is_some_and(|url| !url.trim().is_empty());
    IMAGE_TYPE_KEYS
        .into_iter()
        .filter(|image_type| match *image_type {
            // `Primary` typed images feed both POSTER and DISC (DISC only as a fallback for an
            // item that has no disc artwork), so a poster URL covers both.
            "POSTER" | "DISC" => !has_poster,
            // `Backdrop` typed images feed FANART/THUMB/BANNER/ART/WALLPAPER.
            "FANART" | "THUMB" | "BANNER" | "ART" | "WALLPAPER" => !has_backdrop,
            _ => true,
        })
        .collect()
}

/// Restricts `NO_IMAGE` attempt recording to image types the current request plan actually wants,
/// preventing disabled artwork types (such as DISC/BANNER/ART/WALLPAPER under default settings)
/// and already-present local images from fanning out into redundant `metadata_image_attempts` rows.
pub(super) fn explicitly_unavailable_image_types_for_plan(
    plan: MetadataRequestPlan,
    item_type: &str,
    poster_url: Option<&str>,
    backdrop_url: Option<&str>,
) -> Vec<&'static str> {
    let candidates = explicitly_unavailable_image_types(poster_url, backdrop_url);
    if plan.missing_image_mask != 0 {
        return candidates
            .into_iter()
            .filter(|image_type| {
                image_type_bit(image_type).is_some_and(|bit| plan.missing_image_mask & bit != 0)
            })
            .collect();
    }
    if let Some(policy) = plan.image_policy {
        let enabled = policy.enabled_types_for_item_type(item_type);
        return candidates
            .into_iter()
            .filter(|image_type| enabled.contains(image_type))
            .collect();
    }
    candidates
}

pub(super) struct CandidateMetadata {
    pub(super) title: String,
    pub(super) original_title: Option<String>,
    pub(super) overview: Option<String>,
    pub(super) tagline: Option<String>,
    pub(super) website: Option<String>,
    pub(super) release_date: Option<String>,
    pub(super) end_date: Option<String>,
    pub(super) status: Option<String>,
    pub(super) set_name: Option<String>,
    pub(super) set_id: Option<String>,
    pub(super) collection_name: Option<String>,
    pub(super) collection_provider_id: Option<String>,
    pub(super) poster_url: Option<String>,
    pub(super) backdrop_url: Option<String>,
    pub(super) production_year: Option<i32>,
    pub(super) rating: Option<f64>,
    pub(super) original_language: Option<String>,
    pub(super) runtime: Option<i32>,
    pub(super) votes: Option<i64>,
    pub(super) certification: Option<String>,
    pub(super) countries: Vec<String>,
    pub(super) genres: Vec<String>,
    pub(super) studios: Vec<String>,
    pub(super) provider_ids: BTreeMap<String, String>,
    pub(super) directors: Vec<MovieNfoCredit>,
    pub(super) writers: Vec<MovieNfoCredit>,
    pub(super) trailers: Vec<String>,
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) images: BTreeMap<String, Vec<String>>,
    pub(super) image_crops: BTreeMap<String, crate::application::scraper::ScraperImageCrop>,
    pub(super) actors: Vec<ActorCredit>,
    pub(super) metadata_fetched: bool,
    pub(super) score: Option<f64>,
}

pub(super) struct PreparedMetadataCandidate {
    pub(super) id: String,
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) candidate_json: String,
    pub(super) score: f64,
    pub(super) expires_at: Option<i64>,
}

#[derive(Clone, Copy)]
pub(super) enum CandidateSearchMode {
    Manual,
    ManualSummary,
    AutomaticReuse,
    AutomaticFresh,
}

pub(super) struct CandidateSearchOptions<'a> {
    pub(super) mode: CandidateSearchMode,
    pub(super) plan: MetadataRequestPlan,
    pub(super) current: Option<&'a StoredMediaMetadata>,
    pub(super) explicit_provider_ids: Option<&'a BTreeMap<String, String>>,
    pub(super) skip_secondary_on_clear_winner: bool,
}

const AUTO_MATCH_MIN_SCORE: f64 = 85.0;
const MAX_TITLE_YEAR_MATCH_SCORE: f64 = 95.0;
const EXACT_IDENTIFIER_MATCH_SCORE: f64 = 100.0;

/// Verifies a provider's `exactMatch` claim against the item's title/query before granting
/// an automatic-match score.
///
/// Guards against buggy or over-eager plugins marking arbitrary results as exact:
/// 1. `result.exact_match` must be true.
/// 2. The result must carry a non-empty provider ID for the active scraper.
/// 3. The normalized provider ID must be at least 3 characters and contain an ASCII digit
///    (catalog codes, product IDs, ISBNs, IMDb IDs, etc. — never bare common words).
/// 4. The normalized title or search query must contain the normalized provider ID
///    (allowing leading-zero normalization in numeric runs and optional `PPV` omission for
///    `FC2-PPV-*` codes).
pub(super) fn is_verified_exact_identifier_match(
    current_title: &str,
    query: &str,
    scraper: &ScraperProvider,
    result: &ScraperSearchResult,
) -> bool {
    if !result.exact_match {
        return false;
    }
    let Some((_, provider_id)) = scraper.selected_provider_entry(result) else {
        return false;
    };
    let normalized_id = crate::application::media_matching::normalize_title(provider_id);
    if normalized_id.len() < 3 || !normalized_id.bytes().any(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let compact_id = strip_leading_zeros_in_digit_runs(&normalized_id);
    let fc2_short_id = normalized_id
        .strip_prefix("fc2ppv")
        .map(|rest| format!("fc2{rest}"));
    let fc2_short_compact = fc2_short_id
        .as_deref()
        .map(strip_leading_zeros_in_digit_runs);

    for candidate_text in [current_title, query] {
        let normalized_text = crate::application::media_matching::normalize_title(candidate_text);
        if normalized_text.is_empty() {
            continue;
        }
        if normalized_text.contains(&normalized_id) {
            return true;
        }
        let compact_text = strip_leading_zeros_in_digit_runs(&normalized_text);
        if compact_text.contains(&compact_id) {
            return true;
        }
        if let Some(short) = fc2_short_id.as_deref()
            && normalized_text.contains(short)
        {
            return true;
        }
        if let Some(short_compact) = fc2_short_compact.as_deref()
            && compact_text.contains(short_compact)
        {
            return true;
        }
    }
    false
}

fn strip_leading_zeros_in_digit_runs(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            let run = &value[start..index];
            let trimmed = run.trim_start_matches('0');
            if trimmed.is_empty() {
                output.push('0');
            } else {
                output.push_str(trimmed);
            }
        } else {
            let ch = value[index..].chars().next().unwrap_or_default();
            output.push(ch);
            index += ch.len_utf8();
        }
    }
    output
}

fn summary_candidate_metadata(
    current: &StoredMediaMetadata,
    query: &str,
    scraper: &ScraperProvider,
    result: ScraperSearchResult,
    provider: String,
    provider_id: String,
    precomputed_score: Option<f64>,
) -> CandidateMetadata {
    let score = precomputed_score.unwrap_or_else(|| search_result_score(current, &result));
    let mut provider_ids =
        crate::application::metadata::normalize_provider_ids(&result.provider_ids);
    insert_provider_id_if_missing(&mut provider_ids, scraper.provider_key(), &provider_id);
    CandidateMetadata {
        title: result
            .title
            .clone()
            .or_else(|| result.original_title.clone())
            .unwrap_or_else(|| query.to_owned()),
        original_title: result.original_title,
        overview: result.overview,
        tagline: None,
        website: None,
        release_date: result.premiere_date,
        end_date: None,
        status: None,
        set_name: None,
        set_id: None,
        collection_name: None,
        collection_provider_id: None,
        poster_url: result.image_url,
        backdrop_url: result.backdrop_image_url,
        production_year: result.production_year,
        rating: result.rating,
        original_language: result.original_language,
        runtime: None,
        votes: None,
        certification: None,
        countries: Vec::new(),
        genres: Vec::new(),
        studios: Vec::new(),
        provider_ids,
        directors: Vec::new(),
        writers: Vec::new(),
        trailers: Vec::new(),
        provider,
        provider_id,
        images: BTreeMap::new(),
        image_crops: BTreeMap::new(),
        actors: Vec::new(),
        metadata_fetched: false,
        score: Some(score),
    }
}

fn automatic_candidate_is_clear_winner(
    first_score: f64,
    current_year: Option<i64>,
    challenger: &ScraperSearchResult,
    challenger_precomputed_score: f64,
) -> bool {
    if first_score < AUTO_MATCH_MIN_SCORE {
        return false;
    }
    if first_score >= MAX_TITLE_YEAR_MATCH_SCORE {
        return true;
    }
    if let Some(challenger_year) = challenger.production_year {
        let challenger_year_score = match current_year.and_then(|value| i32::try_from(value).ok()) {
            Some(current) => match current.abs_diff(challenger_year) {
                0 => 30.0,
                1 => 20.0,
                2..=3 => 5.0,
                _ => -20.0,
            },
            None => 0.0,
        };
        if (65.0_f64 + challenger_year_score).max(0.0) <= first_score {
            return true;
        }
    }
    challenger.title.is_some()
        && challenger.original_title.is_some()
        && challenger.production_year.is_some()
        && first_score >= challenger_precomputed_score
}

pub(super) struct CandidateSearchContext<'a> {
    pub(super) current: &'a StoredMediaMetadata,
    pub(super) plan: MetadataRequestPlan,
    pub(super) reuse_current_snapshot: bool,
    pub(super) automatic_match: bool,
}

pub(super) struct ParentProvider {
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) score: f64,
}

pub(super) async fn search_generic(
    scraper: &ScraperProvider,
    item_type: crate::application::scraper::ScraperItemType,
    query: &str,
    year: Option<i32>,
    allow_empty_result: bool,
) -> Result<
    crate::application::scraper::ScraperSearchResponse,
    crate::application::scraper::ScraperError,
> {
    let terms = title_candidates(query);
    let years = match year {
        Some(year) => vec![Some(year), None],
        None => vec![None],
    };
    let mut last_empty_response = None;
    for search_year in years {
        for term in &terms {
            let response = scraper
                .search_generic(
                    crate::application::scraper::ScraperSearchRequest::new(
                        item_type,
                        term,
                        search_year,
                        "zh-CN",
                    )
                    .with_raw_name(Some(query.to_owned())),
                )
                .await?;
            if !response.items.is_empty() {
                return Ok(response);
            }
            last_empty_response = Some(response);
        }
    }
    if allow_empty_result {
        return Ok(last_empty_response.unwrap_or_default());
    }
    Err(crate::application::scraper::ScraperError::Provider(
        "scraper returned no candidates".to_owned(),
    ))
}

pub(super) fn empty_candidate_page() -> MetadataCandidatePage {
    MetadataCandidatePage {
        items: Vec::new(),
        total: 0,
        offset: 0,
        limit: 50,
    }
}

pub(super) fn candidate_expiry() -> Option<i64> {
    current_unix_timestamp().checked_add(24 * 60 * 60)
}

pub(super) fn current_unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

pub(super) fn is_bundle_unsupported_error(error: &ScraperError) -> bool {
    match error {
        ScraperError::UnsupportedCapability(_) => true,
        ScraperError::Plugin(crate::application::plugins::PluginServiceError::Runtime(
            crate::application::plugin_runtime::PluginRuntimeError::Plugin { code, .. },
        )) => code.eq_ignore_ascii_case("PLUGIN_UNSUPPORTED_METHOD"),
        _ => false,
    }
}

pub(super) fn capability_error_is_permanent(error: &ScraperError) -> bool {
    match error {
        ScraperError::UnsupportedCapability(_) => true,
        ScraperError::Provider(message) => {
            let message = message.to_ascii_lowercase();
            message.contains("not found") || message.contains("404")
        }
        ScraperError::Plugin(crate::application::plugins::PluginServiceError::Runtime(
            crate::application::plugin_runtime::PluginRuntimeError::Plugin { code, .. },
        )) => {
            let code = code.to_ascii_lowercase();
            code == "plugin_provider_not_found" || code == "not_found" || code == "404"
        }
        _ => false,
    }
}

pub(super) fn selected_metadata_provider_id(
    metadata: &ScraperMetadata,
    provider: &str,
) -> Option<String> {
    let short_provider = provider.rsplit(['.', ':', '/']).next().unwrap_or(provider);
    metadata
        .provider_id(provider)
        .or_else(|| {
            (short_provider != provider)
                .then(|| metadata.provider_id(short_provider))
                .flatten()
        })
        .map(str::to_owned)
}

pub(super) fn current_provider_ids(current: &StoredMediaMetadata) -> BTreeMap<String, String> {
    crate::application::metadata::parse_normalized_provider_ids_json(
        current.provider_ids_json.as_deref(),
    )
}

pub(super) fn insert_provider_id_if_missing(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) {
    crate::application::metadata::insert_normalized_provider_id_if_missing(
        provider_ids,
        provider,
        provider_id,
    );
}

/// Candidate payloads carry the identity Lux resolved itself, so they win over any provider id
/// read from a sidecar NFO. Removing the old key before inserting also covers case variants such
/// as `Imdb` versus `imdb`, and normalizes the stored key to lowercase.
pub(super) fn replace_provider_id_with_candidate(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) {
    crate::application::metadata::replace_normalized_provider_id(
        provider_ids,
        provider,
        provider_id,
    );
}

pub(super) fn image_attempt_identities(
    capability_identity: Option<&(String, String)>,
) -> Vec<(String, String)> {
    capability_identity
        .map(|(source, provider_id)| {
            vec![(provider_key_from_plugin_id(source), provider_id.clone())]
        })
        .unwrap_or_default()
}

pub(super) fn selected_capability_identity(
    current: &StoredMediaMetadata,
) -> Option<(String, String)> {
    let provider = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())?
        .trim();
    let provider_ids = current_provider_ids(current);
    let provider_id = provider_id_for_key(&provider_ids, provider)?.trim();
    (!provider_id.is_empty()).then(|| (provider.to_owned(), provider_id.to_owned()))
}

fn find_capability_state<'a>(
    states: &'a [StoredMetadataCapabilityAttempt],
    identity: Option<&(String, String)>,
    capability: &str,
) -> Option<&'a StoredMetadataCapabilityAttempt> {
    let (provider, provider_id) = identity?;
    let expected_provider = provider_key_from_plugin_id(provider);
    states.iter().find(|state| {
        state.capability.eq_ignore_ascii_case(capability)
            && state.provider_id == *provider_id
            && provider_key_from_plugin_id(&state.provider) == expected_provider
    })
}

pub(super) fn capability_needs_request(
    states: &[StoredMetadataCapabilityAttempt],
    identity: Option<&(String, String)>,
    capability: &str,
) -> bool {
    let Some(state) = find_capability_state(states, identity, capability) else {
        return true;
    };
    match state.status.as_str() {
        "AVAILABLE" | "UNAVAILABLE" => false,
        "FAILED" => state
            .next_retry_at
            .is_none_or(|retry_at| retry_at <= current_unix_timestamp()),
        _ => true,
    }
}

pub(super) fn credits_capability_allows_actor_profiles(
    states: &[StoredMetadataCapabilityAttempt],
    identity: Option<&(String, String)>,
) -> bool {
    let Some(state) = find_capability_state(states, identity, CAPABILITY_CREDITS) else {
        return true;
    };
    match state.status.as_str() {
        "UNAVAILABLE" => false,
        "FAILED" => state
            .next_retry_at
            .is_none_or(|retry_at| retry_at <= current_unix_timestamp()),
        _ => true,
    }
}

pub(super) fn selected_scraper_provider_id(
    current: &StoredMediaMetadata,
    scraper: &ScraperProvider,
) -> Option<String> {
    let selected_scraper = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())
        .map(str::trim);
    if selected_scraper
        .is_some_and(|selected| !selected.is_empty() && !scraper.matches_scraper_id(selected))
    {
        return None;
    }
    let raw = current.provider_ids_json.as_deref()?;
    let provider_ids = serde_json::from_str::<BTreeMap<String, String>>(raw).ok()?;
    provider_id_for_key(&provider_ids, scraper.provider_key())
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.chars().count() <= 128
                && !value.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

pub(super) fn metadata_match_score(
    current_title: &str,
    current_year: Option<i64>,
    candidate_title: Option<&str>,
    candidate_original_title: Option<&str>,
    candidate_year: Option<i32>,
) -> f64 {
    let current_normalized = crate::application::media_matching::normalize_title(current_title);
    let title_score = [candidate_title, candidate_original_title]
        .into_iter()
        .flatten()
        .map(crate::application::media_matching::normalize_title)
        .filter(|title| !title.is_empty())
        .map(|candidate_normalized| {
            title_similarity_score(&current_normalized, &candidate_normalized)
        })
        .max_by(f64::total_cmp)
        .unwrap_or(0.0);
    if title_score == 0.0 {
        return 0.0;
    }

    let year_score = match (
        current_year.and_then(|value| i32::try_from(value).ok()),
        candidate_year,
    ) {
        (Some(current), Some(candidate)) => match current.abs_diff(candidate) {
            0 => 30.0,
            1 => 20.0,
            2..=3 => 5.0,
            _ => -20.0,
        },
        _ => 0.0,
    };
    (title_score + year_score).max(0.0)
}

pub(super) fn search_result_score(
    current: &StoredMediaMetadata,
    result: &ScraperSearchResult,
) -> f64 {
    metadata_match_score(
        &current.title,
        current.production_year,
        result.title.as_deref(),
        result.original_title.as_deref(),
        result.production_year,
    )
}

pub(super) fn title_similarity_score(current: &str, candidate: &str) -> f64 {
    if current == candidate {
        return 65.0;
    }
    if candidate.contains(current) || current.contains(candidate) {
        return 45.0;
    }
    match crate::application::media_matching::similarity_percent_at_least(current, candidate, 80) {
        90..=100 => 50.0,
        80..=89 => 35.0,
        _ => 0.0,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataCandidatePage {
    pub items: Vec<MetadataCandidateView>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataCandidateView {
    pub id: String,
    pub item_id: String,
    pub item_title: String,
    pub provider: String,
    pub provider_id: String,
    pub candidate: Value,
    pub score: f64,
    pub status: String,
    pub expires_at: Option<i64>,
    pub field_diffs: Vec<MetadataFieldDiff>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataFieldDiff {
    pub field: String,
    pub current: Value,
    pub candidate: Value,
    pub provenance: Option<String>,
}

/// One configured scraper that could not answer a candidate search.
#[derive(Debug)]
pub struct ScraperAttemptFailure {
    /// The configured scraper id (the plugin id when the plugin store resolved it).
    pub scraper_id: String,
    /// The plugin's display name when the host knows it, so the administrator can act on the right
    /// plugin instead of reading a raw id.
    pub label: Option<String>,
    pub cause: ScraperFailureCause,
}

#[derive(Debug)]
pub enum MetadataCandidateError {
    ItemNotFound,
    InvalidSearch,
    InvalidCandidateJson(String),
    /// A single scraper call failed before the caller aggregated per-source failures.
    Scraper(crate::application::scraper::ScraperError),
    /// Every configured scraper failed; each entry names the source and the stable cause.
    ScraperFailed(Vec<ScraperAttemptFailure>),
    /// The item has no usable online scraper: none is configured for the library, or the library
    /// fell back to the host's unconfigured placeholder.
    ScraperNotConfigured,
    /// Home video items never have an online metadata source.
    VideoItemUnsupported,
    Storage(StorageError),
}

impl fmt::Display for MetadataCandidateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemNotFound => formatter.write_str("media item not found"),
            Self::InvalidSearch => formatter.write_str("candidate search is too long"),
            Self::InvalidCandidateJson(error) => {
                write!(formatter, "candidate JSON is invalid: {error}")
            }
            Self::Scraper(error) => error.fmt(formatter),
            Self::ScraperFailed(failures) => {
                formatter.write_str("every configured scraper failed")?;
                for failure in failures {
                    let source = failure
                        .label
                        .as_deref()
                        .filter(|label| !label.trim().is_empty())
                        .unwrap_or(&failure.scraper_id);
                    write!(formatter, " [{source}: {}]", failure.cause)?;
                }
                Ok(())
            }
            Self::ScraperNotConfigured => {
                formatter.write_str("no usable metadata scraper is configured for the item")
            }
            Self::VideoItemUnsupported => {
                formatter.write_str("home video items have no online metadata source")
            }
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MetadataCandidateError {}

impl From<StorageError> for MetadataCandidateError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) fn candidate_image_targets(
    image_type: &str,
    item_type: ScraperItemType,
) -> &'static [&'static str] {
    match image_type {
        "Primary" | "Poster" | "POSTER" => &["POSTER", "DISC"],
        "Logo" | "LOGO" => &["LOGO"],
        "Backdrop" | "Fanart" | "FANART" if item_type == ScraperItemType::Episode => &["FANART"],
        "Backdrop" | "Fanart" | "FANART" => &["FANART", "THUMB", "BANNER", "ART", "WALLPAPER"],
        "Thumb" | "THUMB" if item_type == ScraperItemType::Episode => &["FANART"],
        "Thumb" | "THUMB" => &["THUMB"],
        "Banner" | "BANNER" => &["BANNER"],
        "Disc" | "DISC" => &["DISC"],
        "Art" | "ART" => &["ART"],
        "Wallpaper" | "WALLPAPER" => &["WALLPAPER"],
        _ => &[],
    }
}

pub(super) fn candidate_image_entries(
    images: &[crate::application::scraper::ScraperImage],
    item_type: ScraperItemType,
) -> Vec<(&'static str, &str)> {
    let mut entries = Vec::new();
    for image in images {
        for image_type in candidate_image_targets(&image.image_type, item_type) {
            entries.push((*image_type, image.url.as_str()));
        }
    }
    entries
}

/// Candidate images grouped by the local image type they can fill. Every URL the
/// scraper returned is kept: the minimum width moved to the scraper plugin, so the width
/// the upstream reports no longer affects what is stored.
pub(super) fn candidate_images_by_type(
    images: &[crate::application::scraper::ScraperImage],
    scraper_item_type: ScraperItemType,
) -> BTreeMap<String, Vec<String>> {
    let mut result = BTreeMap::<String, Vec<String>>::new();
    for (image_type, url) in candidate_image_entries(images, scraper_item_type) {
        result
            .entry(image_type.to_owned())
            .or_default()
            .push(url.to_owned());
    }
    result
}

pub(super) fn image_crop_key(image_type: &str, url: &str) -> String {
    format!("{image_type}|{url}")
}

pub(super) fn candidate_image_crops(
    images: &[crate::application::scraper::ScraperImage],
    scraper_item_type: ScraperItemType,
) -> BTreeMap<String, crate::application::scraper::ScraperImageCrop> {
    let mut result = BTreeMap::new();
    for image in images {
        let Some(crop) = image.crop.as_ref().filter(|crop| crop.is_valid()) else {
            continue;
        };
        for image_type in candidate_image_targets(&image.image_type, scraper_item_type) {
            result
                .entry(image_crop_key(image_type, &image.url))
                .or_insert_with(|| crop.clone());
        }
    }
    result
}

/// `DISC` candidate URLs separated by where the candidate got them from.
#[derive(Default)]
pub(super) struct CandidateDiscUrls {
    /// URLs an upstream `Disc` typed image supplied; they are tried first and keep the normal
    /// overwrite rules.
    pub(super) explicit: Vec<String>,
    /// URLs that only reached `DISC` because a `Primary`/`Poster` typed image fills both types.
    /// They are the fallback for an item without disc artwork, used only when no explicit disc
    /// candidate produced an image.
    pub(super) poster_fallback: Vec<String>,
}

/// Splits the stored `DISC` bucket into explicit disc artwork and poster-derived fallbacks.
///
/// `Primary`/`Poster` typed images are stored under both `POSTER` and `DISC`, so the candidate
/// map cannot tell the two apart by key alone: a poster URL appears in both buckets. The poster
/// bucket is the marker. Both lists are kept because the fallback is still needed when every
/// explicit disc URL fails.
pub(super) fn candidate_disc_urls(images: &BTreeMap<String, Vec<String>>) -> CandidateDiscUrls {
    let poster_urls = images.get("POSTER").map(Vec::as_slice).unwrap_or_default();
    let mut urls = CandidateDiscUrls::default();
    for url in images.get("DISC").into_iter().flatten() {
        if poster_urls.iter().any(|poster| poster == url) {
            urls.poster_fallback.push(url.clone());
        } else {
            urls.explicit.push(url.clone());
        }
    }
    urls
}

pub(super) fn generic_candidate_actors(
    cast: &[crate::application::scraper::ScraperActorCredit],
) -> Vec<ActorCredit> {
    cast.iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .filter_map(|member| {
            let id = member.provider_id.trim();
            if !id.is_empty() && !valid_person_id(id) {
                return None;
            }
            let name = member.name.as_deref()?.trim();
            (!name.is_empty()).then(|| ActorCredit {
                id: id.to_owned(),
                provider: None,
                identities: Vec::new(),
                name: name.to_owned(),
                character: member
                    .character
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                order: member.order,
                profile_url: member.profile_url.clone(),
                person: None,
            })
        })
        .collect()
}

pub(super) fn has_complete_local_person_metadata(
    person: &crate::application::people::PersonMetadata,
) -> bool {
    person
        .biography
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        && person
            .birthday
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
}

pub(super) async fn enrich_actor_metadata(scraper: &ScraperProvider, actors: &mut [ActorCredit]) {
    let requests = actors
        .iter()
        .take(MAX_ACTOR_DETAIL_FETCHES)
        .enumerate()
        .filter_map(|(index, actor)| {
            if actor
                .person
                .as_ref()
                .is_some_and(has_complete_local_person_metadata)
            {
                return None;
            }
            let provider_id = actor.id.trim();
            (!provider_id.is_empty()).then(|| (index, provider_id.to_owned()))
        })
        .collect::<Vec<_>>();
    let mut pending = BoundedTaskPool::new(ACTOR_METADATA_FETCH_CONCURRENCY);
    for (index, provider_id) in requests {
        while let Some(result) = pending.wait_for_slot().await {
            apply_enriched_actor_metadata(actors, result);
        }
        let scraper = scraper.clone();
        pending.spawn(async move {
            let request = ScraperGetRequest::new(ScraperItemType::Person, provider_id, "zh-CN");
            (index, scraper.get_generic(request).await.ok())
        });
    }
    while let Some(result) = pending.join_next().await {
        apply_enriched_actor_metadata(actors, result);
    }
}

fn apply_enriched_actor_metadata(
    actors: &mut [ActorCredit],
    result: Result<(usize, Option<ScraperMetadata>), tokio::task::JoinError>,
) {
    let Ok((index, Some(metadata))) = result else {
        return;
    };
    let person = crate::application::people::PersonMetadata {
        biography: metadata.overview,
        birthday: metadata.birthday,
        deathday: metadata.deathday,
        known_for_department: metadata.known_for_department,
        place_of_birth: metadata.place_of_birth,
        provider_ids: std::collections::BTreeMap::new(),
        genres: Vec::new(),
        tags: Vec::new(),
        production_locations: Vec::new(),
        premiere_date: None,
        production_year: None,
        taglines: Vec::new(),
    };
    if person.biography.is_some()
        || person.birthday.is_some()
        || person.deathday.is_some()
        || person.known_for_department.is_some()
        || person.place_of_birth.is_some()
    {
        match &mut actors[index].person {
            Some(existing) => merge_missing_person_fields(existing, &person),
            None => actors[index].person = Some(person),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum CrewRole {
    Director,
    Writer,
}

pub(super) fn generic_candidate_crew(
    crew: &[crate::application::scraper::ScraperCrewCredit],
    role: CrewRole,
) -> Vec<MovieNfoCredit> {
    crew.iter()
        .filter(|credit| {
            let department = credit.department.as_deref().unwrap_or_default();
            let job = credit.job.as_deref().unwrap_or_default();
            match role {
                CrewRole::Director => {
                    department.eq_ignore_ascii_case("Directing")
                        && job.eq_ignore_ascii_case("Director")
                }
                CrewRole::Writer => {
                    department.eq_ignore_ascii_case("Writing")
                        && matches!(
                            job.to_ascii_lowercase().as_str(),
                            "writer" | "screenplay" | "story" | "author"
                        )
                }
            }
        })
        .filter_map(|credit| {
            let id = credit.provider_id.trim();
            let name = credit.name.as_deref()?.trim();
            (valid_person_id(id) && !name.is_empty()).then(|| MovieNfoCredit {
                provider_id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect()
}

pub(super) fn valid_person_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

pub(super) fn provider_matches_scraper(provider: &str, scraper: &ScraperProvider) -> bool {
    let provider = provider.trim();
    if provider.is_empty() {
        return false;
    }
    if scraper.matches_scraper_id(provider) {
        return true;
    }
    let scraper_key = provider_key_from_plugin_id(scraper.provider_key());
    let candidate_key = provider_key_from_plugin_id(provider);
    !scraper_key.is_empty() && candidate_key == scraper_key
}

#[cfg(test)]
mod child_scrape_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{
        application::scraper::{
            ScraperAdapter, ScraperCreditsResponse, ScraperExternalIdsResponse, ScraperFuture,
            ScraperImage, ScraperImagesResponse, ScraperMetadataBundle, ScraperSearchRequest,
            ScraperTrailersResponse,
        },
        config::Config,
    };

    struct DoubanSeriesSearchAdapter {
        search_calls: Arc<AtomicUsize>,
        series_id: String,
    }

    impl ScraperAdapter for DoubanSeriesSearchAdapter {
        fn provider_key(&self) -> &str {
            "douban"
        }

        fn search(
            &self,
            request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            let series_id = self.series_id.clone();
            Box::pin(async move {
                assert_eq!(request.item_type, ScraperItemType::Series);
                Ok(ScraperSearchResponse {
                    items: vec![ScraperSearchResult {
                        item_type: Some("Series".to_owned()),
                        title: Some("三体".to_owned()),
                        production_year: Some(2023),
                        provider_ids: BTreeMap::from([("douban".to_owned(), series_id)]),
                        ..ScraperSearchResult::default()
                    }],
                })
            })
        }

        fn get(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadata::default())))
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadataBundle::default())))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    struct ConcurrentEpisodeAdapter {
        barrier: Arc<tokio::sync::Barrier>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl ScraperAdapter for ConcurrentEpisodeAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperSearchResponse::default())))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            let barrier = Arc::clone(&self.barrier);
            let active = Arc::clone(&self.active);
            let max_active = Arc::clone(&self.max_active);
            Box::pin(async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                barrier.wait().await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(ScraperMetadata {
                    item_type: Some("Episode".to_owned()),
                    title: Some("第一集".to_owned()),
                    original_language: Some("zh".to_owned()),
                    provider_ids: BTreeMap::from([(
                        "tmdb".to_owned(),
                        format!("{}-ep1", request.provider_id),
                    )]),
                    ..ScraperMetadata::default()
                })
            })
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadataBundle::default())))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            let barrier = Arc::clone(&self.barrier);
            let active = Arc::clone(&self.active);
            let max_active = Arc::clone(&self.max_active);
            Box::pin(async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                barrier.wait().await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(ScraperImagesResponse {
                    images: vec![ScraperImage {
                        image_type: "Backdrop".to_owned(),
                        url: "https://images.example.test/still.jpg".to_owned(),
                        ..ScraperImage::default()
                    }],
                    original_language_mode: false,
                })
            })
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    #[tokio::test]
    async fn parent_providers_does_not_pass_tmdb_id_to_douban_scraper()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-s', 'Shows', 'SERIES')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 provider_ids_json, metadata_scraper_id, identification_status, has_available_source
             ) VALUES (
                 'series-tmdb-only', 'lib-s', 'SERIES', '三体', '三体', 2023,
                 '{\"tmdb\":\"207468\"}', 'org.lux.tmdb', 'ONLINE_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, series_id, season_number, episode_number,
                 title, sort_title, identification_status, has_available_source
             ) VALUES (
                 'episode-1', 'lib-s', 'EPISODE', 'series-tmdb-only', 1, 1,
                 '第 1 集', '第 1 集', 'LOCAL_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;

        let service = MetadataCandidateService::new(database.clone());
        let current = database
            .find_media_item_metadata("episode-1")
            .await?
            .ok_or("episode metadata missing")?;
        assert_eq!(current.series_provider_name.as_deref(), Some("tmdb"));
        assert_eq!(current.series_provider_id.as_deref(), Some("207468"));

        // Series only has a TMDb ID: a Douban backup/supplemental scraper must NOT receive the
        // TMDb ID "207468" and must fall through to searching Douban for the series.
        let search_calls = Arc::new(AtomicUsize::new(0));
        let douban_scraper = ScraperProvider::from_adapter(DoubanSeriesSearchAdapter {
            search_calls: Arc::clone(&search_calls),
            series_id: "26647087".to_owned(),
        });
        let parents = service
            .parent_providers(&current, &douban_scraper, "三体", Some(2023), false)
            .await?;
        assert_eq!(search_calls.load(Ordering::SeqCst), 1);
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].provider, "douban");
        assert_eq!(parents[0].provider_id, "26647087");

        // Once the series also records a Douban ID alongside TMDb, `parent_providers` resolves the
        // Douban ID directly from `series_provider_ids_json` without running a search.
        sqlx::query(
            "UPDATE media_items
             SET provider_ids_json = '{\"tmdb\":\"207468\",\"douban\":\"26647087\"}'
             WHERE id = 'series-tmdb-only'",
        )
        .execute(database.pool())
        .await?;
        let parents_from_series = service
            .parent_providers(&current, &douban_scraper, "三体", Some(2023), false)
            .await?;
        assert_eq!(
            search_calls.load(Ordering::SeqCst),
            1,
            "matching series provider id should avoid an extra series search"
        );
        assert_eq!(parents_from_series.len(), 1);
        assert_eq!(parents_from_series[0].provider, "douban");
        assert_eq!(parents_from_series[0].provider_id, "26647087");

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn search_child_and_store_overlaps_metadata_get_and_images_rpc()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-ep', 'Shows', 'SERIES')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 provider_ids_json, metadata_scraper_id, identification_status, has_available_source
             ) VALUES (
                 'series-ep', 'lib-ep', 'SERIES', '三体', '三体', 2023,
                 '{\"tmdb\":\"207468\"}', 'org.lux.tmdb', 'ONLINE_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, series_id, season_number, episode_number,
                 title, sort_title, identification_status, has_available_source
             ) VALUES (
                 'episode-join', 'lib-ep', 'EPISODE', 'series-ep', 1, 1,
                 '第 1 集', '第 1 集', 'LOCAL_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;

        let current = database
            .find_media_item_metadata("episode-join")
            .await?
            .ok_or("episode metadata missing")?;
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        // A 2-party barrier only completes if `get_generic` and `images_generic` run concurrently.
        let scraper = ScraperProvider::from_adapter(ConcurrentEpisodeAdapter {
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            active: Arc::clone(&active),
            max_active: Arc::clone(&max_active),
        });
        let service = MetadataCandidateService::new(database.clone());
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            service.search_child_and_store(
                "episode-join",
                "三体",
                Some(2023),
                &scraper,
                CandidateSearchContext {
                    current: &current,
                    plan: MetadataRequestPlan::full(),
                    reuse_current_snapshot: true,
                    automatic_match: true,
                },
            ),
        )
        .await??;

        assert_eq!(max_active.load(Ordering::SeqCst), 2);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].provider_id, "207468-ep1");
        assert_eq!(
            page.items[0].candidate["images"]["FANART"][0],
            "https://images.example.test/still.jpg"
        );

        database.close().await;
        Ok(())
    }

    struct CountingMovieSearchAdapter {
        results: Vec<ScraperSearchResult>,
        bundle_calls: Arc<AtomicUsize>,
        get_calls: Arc<AtomicUsize>,
        person_get_calls: Arc<AtomicUsize>,
    }

    impl ScraperAdapter for CountingMovieSearchAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            let items = self.results.clone();
            Box::pin(std::future::ready(Ok(ScraperSearchResponse { items })))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            if request.item_type == ScraperItemType::Person {
                self.person_get_calls.fetch_add(1, Ordering::SeqCst);
                return Box::pin(std::future::ready(Ok(ScraperMetadata {
                    item_type: Some("Person".to_owned()),
                    overview: Some(format!("Bio {}", request.provider_id)),
                    birthday: Some("1980-01-01".to_owned()),
                    ..ScraperMetadata::default()
                })));
            }
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ScraperMetadata {
                item_type: Some("Movie".to_owned()),
                title: Some(format!("Details {}", request.provider_id)),
                provider_ids: BTreeMap::from([("tmdb".to_owned(), request.provider_id)]),
                ..ScraperMetadata::default()
            })))
        }

        fn bundle(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            self.bundle_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ScraperMetadataBundle {
                metadata: ScraperMetadata {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie".to_owned()),
                    overview: Some(format!("Bundle overview {}", request.provider_id)),
                    production_year: Some(2020),
                    provider_ids: BTreeMap::from([("tmdb".to_owned(), request.provider_id)]),
                    ..ScraperMetadata::default()
                },
                images: ScraperImagesResponse {
                    images: vec![ScraperImage {
                        image_type: "Primary".to_owned(),
                        url: "https://images.example.test/poster.jpg".to_owned(),
                        ..ScraperImage::default()
                    }],
                    original_language_mode: false,
                },
                ..ScraperMetadataBundle::default()
            })))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    #[tokio::test]
    async fn manual_summary_search_stores_summaries_without_overfetching_bundles()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-m', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 identification_status, has_available_source
             ) VALUES (
                 'movie-manual', 'lib-m', 'MOVIE', 'Example Movie', 'example movie', 2020,
                 'LOCAL_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;

        let current = database
            .find_media_item_metadata("movie-manual")
            .await?
            .ok_or("movie metadata missing")?;
        let bundle_calls = Arc::new(AtomicUsize::new(0));
        let get_calls = Arc::new(AtomicUsize::new(0));
        let results = (0..5)
            .map(|index| ScraperSearchResult {
                item_type: Some("Movie".to_owned()),
                title: Some(format!("Example Movie {index}")),
                overview: Some(format!("Summary {index}")),
                production_year: Some(2020),
                rating: Some(8.2),
                image_url: Some(format!("https://images.example.test/p-{index}.jpg")),
                provider_ids: BTreeMap::from([("tmdb".to_owned(), format!("m-{index}"))]),
                ..ScraperSearchResult::default()
            })
            .collect();
        let scraper = ScraperProvider::from_adapter(CountingMovieSearchAdapter {
            results,
            bundle_calls: Arc::clone(&bundle_calls),
            get_calls: Arc::clone(&get_calls),
            person_get_calls: Arc::new(AtomicUsize::new(0)),
        });

        let service = MetadataCandidateService::new(database.clone());
        let page = service
            .search_and_store_for_current_with_provider_ids(
                "movie-manual",
                Some("Example Movie"),
                Some(2020),
                None,
                &scraper,
                &current,
            )
            .await?;

        assert_eq!(page.items.len(), 5);
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 0);
        assert_eq!(get_calls.load(Ordering::SeqCst), 0);
        assert!(
            page.items
                .iter()
                .all(|item| item.candidate["metadataFetched"] == false)
        );
        assert!(page.items.iter().any(|item| {
            item.provider_id == "m-0"
                && item.candidate["overview"] == "Summary 0"
                && item.candidate["posterUrl"] == "https://images.example.test/p-0.jpg"
        }));

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn automatic_clear_winner_skips_fetching_second_candidate_bundle()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-a', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 identification_status, has_available_source
             ) VALUES (
                 'movie-auto', 'lib-a', 'MOVIE', 'Example Movie', 'example movie', 2020,
                 'LOCAL_CONFIRMED', 1
             )",
        )
        .execute(database.pool())
        .await?;

        let current = database
            .find_media_item_metadata("movie-auto")
            .await?
            .ok_or("movie metadata missing")?;
        let bundle_calls = Arc::new(AtomicUsize::new(0));
        let get_calls = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(CountingMovieSearchAdapter {
            results: vec![
                ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie".to_owned()),
                    production_year: Some(2020),
                    provider_ids: BTreeMap::from([("tmdb".to_owned(), "winner".to_owned())]),
                    ..ScraperSearchResult::default()
                },
                ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Runner Up".to_owned()),
                    original_title: Some("Runner Up".to_owned()),
                    overview: Some("Summary only".to_owned()),
                    production_year: Some(2015),
                    provider_ids: BTreeMap::from([("tmdb".to_owned(), "runner-up".to_owned())]),
                    ..ScraperSearchResult::default()
                },
            ],
            bundle_calls: Arc::clone(&bundle_calls),
            get_calls: Arc::clone(&get_calls),
            person_get_calls: Arc::new(AtomicUsize::new(0)),
        });

        let service = MetadataCandidateService::new(database.clone());
        let page = service
            .search_and_store_for_automatic_match_fresh_for_current(
                "movie-auto",
                "Example Movie",
                Some(2020),
                &scraper,
                &current,
            )
            .await?;

        assert_eq!(page.items.len(), 2);
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 1);
        assert_eq!(get_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.items[0].provider_id, "winner");
        assert_eq!(page.items[0].candidate["metadataFetched"], true);
        assert_eq!(page.items[1].provider_id, "runner-up");
        assert_eq!(page.items[1].candidate["metadataFetched"], false);
        assert_eq!(page.items[1].candidate["overview"], "Summary only");

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn enrich_actor_metadata_skips_actors_with_complete_local_metadata() {
        let person_get_calls = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(CountingMovieSearchAdapter {
            results: Vec::new(),
            bundle_calls: Arc::new(AtomicUsize::new(0)),
            get_calls: Arc::new(AtomicUsize::new(0)),
            person_get_calls: Arc::clone(&person_get_calls),
        });
        let mut actors = vec![
            ActorCredit {
                id: "actor-complete".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: "Complete Actor".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: Some(crate::application::people::PersonMetadata {
                    biography: Some("Existing local bio".to_owned()),
                    birthday: Some("1970-05-05".to_owned()),
                    ..Default::default()
                }),
            },
            ActorCredit {
                id: "actor-missing".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: "Missing Bio Actor".to_owned(),
                character: None,
                order: Some(1),
                profile_url: None,
                person: None,
            },
        ];

        enrich_actor_metadata(&scraper, &mut actors).await;

        assert_eq!(person_get_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            actors[0]
                .person
                .as_ref()
                .and_then(|person| person.biography.as_deref()),
            Some("Existing local bio")
        );
        assert_eq!(
            actors[1]
                .person
                .as_ref()
                .and_then(|person| person.biography.as_deref()),
            Some("Bio actor-missing")
        );
    }
}

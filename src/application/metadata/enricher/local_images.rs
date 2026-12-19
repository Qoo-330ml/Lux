use super::super::*;

impl MetadataEnricher {
    pub(in crate::application::metadata) async fn index_images_batch(
        &self,
        candidates: Vec<(String, Vec<LocalImage>)>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for page in candidates.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
            let item_ids = page
                .iter()
                .map(|(item_id, _)| item_id.clone())
                .collect::<Vec<_>>();
            let indexed_images = match self.database.list_item_images_by_ids(&item_ids).await {
                Ok(images) => images,
                Err(error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %error,
                        "local series image page could not read existing images; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                    continue;
                }
            };

            let mut inserts = Vec::with_capacity(page.len());
            for (item_id, images) in page {
                let indexed = indexed_images
                    .get(item_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let prepared = prepare_local_image_batch_item(
                    item_id,
                    images.clone(),
                    indexed,
                    background_cpu_budgeted,
                )
                .await;
                if prepared.skipped_image_count > 0 {
                    report.mark_item_image_skipped(item_id);
                }
                inserts.push(prepared.insert);
            }

            if inserts.is_empty() {
                continue;
            }
            match self
                .database
                .insert_item_images_batch_at_indices(&inserts)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(batch_error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %batch_error,
                        "local series image page failed; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn index_images_individually(
        &self,
        candidates: &[(String, Vec<LocalImage>)],
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for (item_id, images) in candidates {
            match self
                .index_images(item_id, images.clone(), report, background_cpu_budgeted)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(error) => {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local series images could not be indexed"
                    );
                    report.mark_item_error(item_id, &error);
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn index_images(
        &self,
        item_id: &str,
        images: Vec<LocalImage>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) -> Result<usize, MetadataError> {
        let indexed_images = self.database.list_item_images(item_id).await?;
        let prepared = prepare_local_image_batch_item(
            item_id,
            images,
            &indexed_images,
            background_cpu_budgeted,
        )
        .await;
        if prepared.skipped_image_count > 0 {
            report.mark_item_image_skipped(item_id);
        }
        self.database
            .insert_item_images_batch_at_indices(&[prepared.insert])
            .await
            .map_err(MetadataError::Storage)
    }
}

pub(in crate::application::metadata) struct PreparedItemImageBatch {
    pub(in crate::application::metadata) insert: ItemImageBatchInsert,
    pub(in crate::application::metadata) skipped_image_count: usize,
}

pub(in crate::application::metadata) async fn prepare_local_image_batch_item(
    item_id: &str,
    images: Vec<LocalImage>,
    indexed_images: &[StoredItemImage],
    background_cpu_budgeted: bool,
) -> PreparedItemImageBatch {
    let images = images
        .into_iter()
        .filter(|image| {
            !(image.image_type == ImageType::Thumb
                && indexed_images.iter().any(|indexed| {
                    indexed.image_type.eq_ignore_ascii_case("FANART")
                        && Path::new(&indexed.local_path) == image.path
                }))
        })
        .collect::<Vec<_>>();
    let prepared = prepare_local_images(images, background_cpu_budgeted).await;
    let mut assigned_indexes = BTreeMap::<&'static str, BTreeSet<i64>>::new();
    let mut records = Vec::new();
    let mut skipped_image_count = 0;
    for result in prepared {
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(
                    item_id,
                    path = %error.path.display(),
                    error = %error.error,
                    "local series image could not be read; skipping image"
                );
                skipped_image_count += 1;
                continue;
            }
        };
        let image_index = next_local_image_index(
            prepared.image.image_type,
            &prepared.image.path,
            indexed_images,
            &mut assigned_indexes,
        );
        records.push(ItemImageInsert {
            image_type: prepared.image.image_type.as_str().to_owned(),
            image_index,
            local_path: prepared.image.path.to_string_lossy().into_owned(),
            file_size: prepared.file_size,
            width: prepared.dimensions.map(|(width, _)| width),
            height: prepared.dimensions.map(|(_, height)| height),
            content_tag: prepared.content_tag,
            source: "LOCAL".to_owned(),
            source_url: None,
        });
    }
    let clear_poster_fallback = records
        .iter()
        .any(|image| image.image_type == "POSTER" || image.image_type == "THUMB");
    PreparedItemImageBatch {
        insert: ItemImageBatchInsert {
            item_id: item_id.to_owned(),
            images: records,
            clear_poster_fallback,
        },
        skipped_image_count,
    }
}

pub(in crate::application::metadata) async fn prepare_scan_local_movie_image_batch_item(
    source: &StoredMediaSourcePath,
    indexed_images: &[StoredItemImage],
    directory_cache: &mut DirectoryPathCache,
    report: &mut MetadataReport,
    background_cpu_budgeted: bool,
) -> Option<(ItemImageBatchInsert, usize)> {
    let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
    let mut image_paths = match directory_cache
        .get(media_path.parent().unwrap_or(Path::new(".")))
        .await
    {
        Ok(paths) => paths.as_ref().clone(),
        Err(error) => {
            tracing::warn!(item_id = %source.item_id, %error, "local movie image directory failed");
            report.mark_item_failed(&source.item_id);
            return None;
        }
    };
    let resource_directory = media_path.parent().unwrap_or(Path::new("."));
    if let Err(error) =
        append_extrafanart_image_paths(&mut image_paths, resource_directory, directory_cache).await
    {
        tracing::warn!(
            item_id = %source.item_id,
            %error,
            "local movie extrafanart directory could not be read"
        );
        report.mark_item_failed(&source.item_id);
        return None;
    }
    let local_image_paths = image_paths
        .iter()
        .filter(|path| !is_resource_extrafanart_image(path, resource_directory))
        .cloned()
        .collect::<Vec<_>>();
    let mut images =
        if let Some(media_stem) = media_path.file_stem().and_then(|value| value.to_str()) {
            find_local_images_for_media(local_image_paths.iter(), media_stem)
        } else {
            find_local_images(local_image_paths.iter())
        };
    images.extend(extrafanart_local_images(&image_paths, resource_directory));
    images.sort_by(|left, right| left.path.cmp(&right.path));
    let prepared = prepare_local_images(images, background_cpu_budgeted).await;
    let mut assigned_indexes = BTreeMap::<&'static str, BTreeSet<i64>>::new();
    let mut records = Vec::new();
    let mut skipped_image_count = 0;
    for result in prepared {
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(
                    item_id = %source.item_id,
                    path = %error.path.display(),
                    error = %error.error,
                    "local movie image could not be read; skipping image"
                );
                skipped_image_count += 1;
                continue;
            }
        };
        let image_index = next_local_image_index(
            prepared.image.image_type,
            &prepared.image.path,
            indexed_images,
            &mut assigned_indexes,
        );
        records.push(ItemImageInsert {
            image_type: prepared.image.image_type.as_str().to_owned(),
            image_index,
            local_path: prepared.image.path.to_string_lossy().into_owned(),
            file_size: prepared.file_size,
            width: prepared.dimensions.map(|(width, _)| width),
            height: prepared.dimensions.map(|(_, height)| height),
            content_tag: prepared.content_tag,
            source: "LOCAL".to_owned(),
            source_url: None,
        });
    }
    let clear_poster_fallback = records
        .iter()
        .any(|image| image.image_type == "POSTER" || image.image_type == "THUMB");
    Some((
        ItemImageBatchInsert {
            item_id: source.item_id.clone(),
            images: records,
            clear_poster_fallback,
        },
        skipped_image_count,
    ))
}

/// Picks the image index one local image registers under.
///
/// Fanart is the only type with several indexes. An index the item already registers for this
/// exact path is kept, so a rescan never renumbers a file that is already indexed. Any other
/// registered index of the same type, and every index an earlier image of this pass took, is
/// avoided: `next_local_image_index` must not hand a new file an index that points at a different
/// file. Other types keep the single canonical index the scanner assigns.
pub(in crate::application::metadata) fn next_local_image_index(
    image_type: ImageType,
    path: &Path,
    indexed_images: &[StoredItemImage],
    assigned: &mut BTreeMap<&'static str, BTreeSet<i64>>,
) -> i64 {
    let key = image_type.as_str();
    if image_type != ImageType::Fanart {
        return 0;
    }
    let assigned = assigned.entry(key).or_default();
    let registered_index = indexed_images
        .iter()
        .find(|image| {
            image.image_type.eq_ignore_ascii_case(key) && Path::new(&image.local_path) == path
        })
        .map(|image| image.image_index)
        .filter(|index| *index >= 0 && !assigned.contains(index));
    if let Some(index) = registered_index {
        assigned.insert(index);
        return index;
    }
    let mut index = 0_i64;
    loop {
        let taken = assigned.contains(&index)
            || indexed_images.iter().any(|image| {
                image.image_type.eq_ignore_ascii_case(key)
                    && image.image_index == index
                    && Path::new(&image.local_path) != path
            });
        if !taken {
            assigned.insert(index);
            return index;
        }
        match index.checked_add(1) {
            Some(next) => index = next,
            None => return 0,
        }
    }
}

#[derive(Debug)]
pub(in crate::application::metadata) struct PreparedLocalImage {
    pub(in crate::application::metadata) image: LocalImage,
    pub(in crate::application::metadata) file_size: i64,
    pub(in crate::application::metadata) content_tag: String,
    pub(in crate::application::metadata) dimensions: Option<(i32, i32)>,
}

#[derive(Debug)]
pub(in crate::application::metadata) struct LocalImageReadError {
    pub(in crate::application::metadata) path: PathBuf,
    pub(in crate::application::metadata) error: std::io::Error,
}

pub(in crate::application::metadata) async fn prepare_local_images(
    images: Vec<LocalImage>,
    background_cpu_budgeted: bool,
) -> Vec<Result<PreparedLocalImage, LocalImageReadError>> {
    let permits = local_image_read_permits();
    let mut pending = JoinSet::new();
    let mut results = (0..images.len())
        .map(|_| None)
        .collect::<Vec<Option<Result<PreparedLocalImage, LocalImageReadError>>>>();
    for (index, image) in images.into_iter().enumerate() {
        while pending.len() >= LOCAL_IMAGE_READ_CONCURRENCY {
            collect_local_image_task(&mut pending, &mut results).await;
        }
        let path = image.path.clone();
        let permit = match permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(error) => {
                results[index] = Some(Err(LocalImageReadError {
                    path,
                    error: std::io::Error::other(format!("image read semaphore closed: {error}")),
                }));
                continue;
            }
        };
        pending.spawn(async move {
            let _permit = permit;
            (
                index,
                prepare_local_image(image, background_cpu_budgeted).await,
            )
        });
    }
    while !pending.is_empty() {
        collect_local_image_task(&mut pending, &mut results).await;
    }
    results.into_iter().flatten().collect()
}

pub(in crate::application::metadata) async fn collect_local_image_task(
    pending: &mut JoinSet<(usize, Result<PreparedLocalImage, LocalImageReadError>)>,
    results: &mut [Option<Result<PreparedLocalImage, LocalImageReadError>>],
) {
    if let Some(result) = pending.join_next().await {
        match result {
            Ok((index, result)) => results[index] = Some(result),
            Err(error) => {
                tracing::error!(%error, "local image metadata worker panicked");
            }
        }
    }
}

pub(in crate::application::metadata) async fn prepare_local_image(
    image: LocalImage,
    background_cpu_budgeted: bool,
) -> Result<PreparedLocalImage, LocalImageReadError> {
    let bytes = fs::read(&image.path)
        .await
        .map_err(|error| LocalImageReadError {
            path: image.path.clone(),
            error,
        })?;
    let file_size = i64::try_from(bytes.len()).map_err(|_| LocalImageReadError {
        path: image.path.clone(),
        error: std::io::Error::other(format!(
            "image is too large for storage: {} bytes",
            bytes.len()
        )),
    })?;
    let dimensions_and_tag = if background_cpu_budgeted {
        background_image_content_tag_and_dimensions_from_bytes(bytes).await
    } else {
        image_content_tag_and_dimensions_from_bytes(bytes).await
    };
    let (content_tag, dimensions) = dimensions_and_tag.map_err(|error| LocalImageReadError {
        path: image.path.clone(),
        error,
    })?;
    Ok(PreparedLocalImage {
        image,
        file_size,
        content_tag,
        dimensions,
    })
}

pub(in crate::application::metadata) fn local_nfo_premiere_date(
    details: &crate::application::nfo::LocalNfoDetails,
) -> Option<&str> {
    details
        .premiered
        .as_deref()
        .or(details.release_date.as_deref())
        .or(details.aired.as_deref())
}

pub(in crate::application::metadata) fn local_nfo_defaults_missing(
    metadata: &StoredMediaMetadata,
    details: &crate::application::nfo::LocalNfoDetails,
) -> bool {
    let provider_id_missing =
        merged_provider_ids_json(metadata.provider_ids_json.as_deref(), &details.provider_ids)
            .is_some();
    let premiere_date_missing = local_nfo_premiere_date(details)
        .filter(|value| !value.trim().is_empty())
        .is_some_and(|_| {
            metadata
                .premiere_date
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
        });

    provider_id_missing || premiere_date_missing
}

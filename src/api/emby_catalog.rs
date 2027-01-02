use super::*;
use crate::application::metadata::NfoError;
use crate::application::playback::session::EMBY_DIRECT_STREAM_TICKET_VERSION;
use std::collections::BTreeSet;
use tokio::{sync::Semaphore, task::JoinSet};

const EMBY_ITEM_EXTRA_CONCURRENCY: usize = 8;
const EMBY_SHOW_EPISODE_DEFAULT_LIMIT: i64 = EMBY_MAX_PAGE_LIMIT;
pub(super) const EMBY_MAX_PAGE_LIMIT: i64 = 1_000;

use crate::application::catalog::CatalogItemCounts;
use crate::storage::{GLOBAL_COLLECTION_LIBRARY_ID, GLOBAL_PLAYLIST_LIBRARY_ID, MediaFacetKind};

#[path = "emby_catalog/item_detail.rs"]
mod item_detail;
#[path = "emby_catalog/item_dto.rs"]
mod item_dto;
#[path = "emby_catalog/listing.rs"]
mod listing;
#[path = "emby_catalog/query.rs"]
mod query;
#[path = "emby_catalog/streams_and_libraries_dto.rs"]
mod streams_and_libraries_dto;
#[cfg(test)]
#[path = "emby_catalog/tests.rs"]
mod tests;
#[path = "emby_catalog/views_and_facets.rs"]
mod views_and_facets;

pub(super) use item_detail::*;
pub(super) use item_dto::*;
pub(super) use listing::*;
pub(super) use query::*;
pub(super) use streams_and_libraries_dto::*;
pub(super) use views_and_facets::*;

use item_detail::{EmbyNfoCrewCreditView, EmbyPersonView, emby_person_json_with_field_set};
use item_dto::{EmbyCatalogItemView, encode_lower_hex, encode_lower_hex_with_prefix};
#[cfg(test)]
use item_dto::{EmbyMediaSourceView, emby_media_type};
use listing::{
    EmbyCatalogBatchRenderOptions, emby_unplayed_episode_count, load_emby_catalog_batch_context,
};
use query::emby_catalog_items_page_params;
use streams_and_libraries_dto::{EmbyMediaSourceStreamView, emby_selectable_media_folder_json};
#[cfg(test)]
use streams_and_libraries_dto::{
    EmbyMediaStreamView, emby_language_code, emby_language_display, emby_media_source_stream_json,
};
use views_and_facets::emby_global_collection_library_detail;
#[cfg(test)]
use views_and_facets::emby_library_root_paths;

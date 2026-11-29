use super::*;
use crate::application::image_variants::{
    ImageVariantIntent, ImageVariantRequest, ImageVariantSelection, ImageVariantService,
    OriginalImageReason, source_pixel_dimensions,
};
use crate::application::playback::session::EMBY_DIRECT_STREAM_TICKET_VERSION;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

#[path = "media/images.rs"]
mod images;
#[path = "media/lux_catalog.rs"]
mod lux_catalog;
#[path = "media/lux_dto.rs"]
mod lux_dto;
#[path = "media/lux_item.rs"]
mod lux_item;
#[path = "media/streaming.rs"]
mod streaming;
#[cfg(test)]
#[path = "media/tests.rs"]
mod tests;

pub(crate) use images::ItemImage;
pub(super) use images::*;
pub(super) use lux_catalog::*;
pub(super) use lux_dto::*;
pub(super) use lux_item::*;
pub(super) use streaming::*;

#[cfg(test)]
use images::response_carries_image;
use lux_dto::{add_global_collection_card_fields, lux_global_collection_source_copy_json};
#[cfg(test)]
use lux_item::{
    LUX_SIMILAR_DEFAULT_LIMIT, LUX_SIMILAR_MAX_LIMIT, lux_similar_limit, lux_similar_page,
};
#[cfg(test)]
use streaming::danmaku_info_json;

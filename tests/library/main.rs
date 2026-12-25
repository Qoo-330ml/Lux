#[path = "../common/http.rs"]
mod test_http;

#[path = "../common/mod.rs"]
mod common;

mod catalog;
mod cd_movie_versions;
mod collections;
mod item_merge;
mod item_unmerge;
mod libraries_api;
mod library;
mod library_cover_generation;
mod library_deletion;
mod library_order;
mod media_deletion;
mod series_api;
mod similar_api;
mod tags_api;

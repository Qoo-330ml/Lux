#[path = "../common/http.rs"]
mod test_http;

mod acl;
mod api_error_contract;
mod domain;
mod health;
mod hexgate_embedded;
mod rate_limit;
mod ready_version;
mod remote;
mod response_compression;
mod web_auth;
mod web_playback;
mod web_static;
mod webhooks;
mod webhooks_api;

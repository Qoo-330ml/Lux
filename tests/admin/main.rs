#[path = "../common/http.rs"]
mod test_http;

#[path = "../common/realtime.rs"]
mod realtime;

mod admin_api_key;
mod admin_client_token;
mod admin_dashboard;
mod admin_database_diagnostics;
mod admin_health;
mod admin_jobs;
mod admin_library_audit;
mod admin_mail_settings;
mod admin_performance_metrics;
mod admin_settings;
mod admin_user_invitations;
mod log_export;
mod lux_websocket;
mod observability;
mod realtime_contract;
mod removed_event_streams;
mod user_event_scoping;
mod user_query_events;

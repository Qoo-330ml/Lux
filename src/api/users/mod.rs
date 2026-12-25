use super::*;

use crate::{
    application::settings::{
        DEFAULT_LOGIN_BACKGROUND_SOURCE, RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE,
        is_valid_login_background_source, login_background_plugin_id,
    },
    application::user_account_preferences::{
        AccountPreferencesError, UpdateAccountPreferences, get_account_preferences,
        update_account_preferences,
    },
    application::user_email_verification::{
        UserEmailVerificationError, clear_user_email_change, pending_user_email_change,
        request_user_email_change, resend_user_email_change, verify_user_email_change,
    },
    application::user_invitations::{
        AcceptUserInvitationInput, UserInvitationAcceptanceError, accept_user_invitation,
    },
    application::user_registration::{
        SubmitUserRegistrationInput, UserRegistrationError, resend_public_user_registration_email,
        submit_public_user_registration, verify_public_user_registration_email,
    },
    auth::sessions::AuthenticatedSession,
};

const MAX_LOGIN_BACKGROUND_IMAGES: i64 = 40;

mod account_and_sessions;
mod registration;
mod setup_and_auth;

#[allow(unused_imports)]
pub(super) use account_and_sessions::*;
pub(super) use account_and_sessions::{
    require_web_csrf, require_web_principal, require_web_user, require_web_user_read_only,
};
#[allow(unused_imports)]
pub(super) use registration::*;
#[allow(unused_imports)]
pub(super) use setup_and_auth::*;

/// The setup wizard routes, mounted by both the ready tree and the setup tree.
///
/// Their handlers extract `State<SetupState>`, which both `SetupState` (via the blanket
/// `FromRef<T> for T`) and `ReadyAppState` (via `impl FromRef<ReadyAppState> for SetupState`)
/// satisfy without exposing any other business services on the setup tree.
pub(super) fn setup_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    SetupState: FromRef<S>,
{
    Router::new()
        .route("/api/v1/setup/status", get(users::setup_status))
        .route("/api/v1/setup/database", get(users::setup_database_status))
        .route(
            "/api/v1/setup/database/test",
            post(users::setup_database_test),
        )
        .route(
            "/api/v1/setup/database/select",
            post(users::setup_database_select),
        )
        .route(
            "/api/v1/setup/database/restart",
            post(users::setup_database_restart),
        )
        .route("/api/v1/setup/complete", post(users::setup_complete))
}

/// The fixed answer of `GET /api/v1/auth/me` while no administrator exists: no session can exist.
pub(super) async fn setup_auth_me(headers: HeaderMap) -> Response {
    api_error(
        &headers,
        StatusCode::UNAUTHORIZED,
        lux::ApiErrorCode::AuthenticationRequired,
        "需要登录",
    )
    .into_response()
}

pub(super) fn api_routes() -> Router<ReadyAppState> {
    // `/health/live`, `/health/ready` and `/api/v1/version` live in
    // `routes::core_routes()` now: both router trees mount them.
    Router::new()
        .route(
            "/api/v1/auth/login-background",
            get(users::login_background),
        )
        .route(
            "/api/v1/auth/login-background/custom-image",
            get(users::login_background_custom_image),
        )
        .route(
            "/api/v1/auth/login",
            post(users::auth_login).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/auth/invitations/accept",
            post(users::auth_accept_user_invitation).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/auth/registrations/settings",
            get(users::public_registration_settings),
        )
        .route(
            "/api/v1/auth/registrations",
            post(users::auth_submit_public_user_registration)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/auth/registrations/verify-email",
            post(users::auth_verify_public_user_registration_email)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/auth/registrations/resend",
            post(users::auth_resend_public_user_registration_email)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/v1/auth/logout", post(users::auth_logout))
        .route("/api/v1/auth/me", get(users::auth_me))
        .route(
            "/api/v1/auth/profile",
            get(users::auth_account_profile).patch(users::auth_update_account_profile),
        )
        .route(
            "/api/v1/auth/profile/email-verification/resend",
            post(users::auth_resend_account_email_change),
        )
        .route(
            "/api/v1/auth/profile/email-verification/verify",
            post(users::auth_verify_account_email_change).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/auth/settings",
            get(users::auth_settings).patch(users::auth_update_settings),
        )
        .route(
            "/api/v1/auth/account-preferences",
            get(users::auth_account_preferences).patch(users::auth_update_account_preferences),
        )
        .route("/api/v1/auth/password", patch(users::auth_update_password))
        .route(
            "/api/v1/auth/library-order",
            get(users::auth_library_order).patch(users::auth_update_library_order),
        )
        .route(
            "/api/v1/auth/avatar",
            get(users::auth_avatar)
                .put(users::auth_update_avatar)
                .layer(DefaultBodyLimit::max(MAX_USER_AVATAR_BYTES as usize)),
        )
        .route("/api/v1/auth/sessions", get(users::auth_sessions))
        .route(
            "/api/v1/auth/sessions/{session_id}",
            delete(users::auth_revoke_session),
        )
}

#[cfg(test)]
mod users_tests;

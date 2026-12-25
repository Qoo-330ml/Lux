use super::super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailOutboxTemplateKind {
    Invitation,
    EmailVerification,
}

impl_str_enum! {
    pub(crate) enum MailOutboxTemplateKind,
    err = StorageError,
    unknown = StorageError::Serialization("unknown mail template kind".to_owned()),
    {
        Invitation => "INVITATION",
        EmailVerification => "EMAIL_VERIFICATION",
    }
}

// `as_str` is currently only exercised by the test-only outbox listing helper.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailOutboxStatus {
    Pending,
    Sending,
    RetryWait,
    Sent,
    Failed,
}

impl_str_enum! {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) enum MailOutboxStatus,
    err = StorageError,
    unknown = StorageError::Serialization("unknown mail outbox status".to_owned()),
    {
        Pending => "PENDING",
        Sending => "SENDING",
        RetryWait => "RETRY_WAIT",
        Sent => "SENT",
        Failed => "FAILED",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailDeliveryErrorCode {
    SmtpUnavailable,
    SettingsMissing,
    TemplateMissing,
    ReferenceMissing,
}

impl_str_enum! {
    pub(crate) enum MailDeliveryErrorCode,
    err = StorageError,
    unknown = StorageError::Serialization("unknown mail delivery error code".to_owned()),
    {
        SmtpUnavailable => "SMTP_UNAVAILABLE",
        SettingsMissing => "SETTINGS_UNAVAILABLE",
        TemplateMissing => "TEMPLATE_UNAVAILABLE",
        ReferenceMissing => "REFERENCE_UNAVAILABLE",
    }
}

pub(crate) struct NewMailOutboxMessage<'a> {
    pub(crate) idempotency_key: &'a str,
    pub(crate) recipient_email: &'a str,
    pub(crate) template_kind: MailOutboxTemplateKind,
    pub(crate) reference_id: &'a str,
    pub(crate) available_at: i64,
}

// LUX-783 consumes the delivery fields and LUX-784 exposes the safe status fields.
#[allow(dead_code)]
pub(crate) struct StoredMailOutboxMessage {
    pub(crate) id: String,
    pub(crate) idempotency_key: String,
    pub(crate) recipient_email: String,
    pub(crate) template_kind: MailOutboxTemplateKind,
    pub(crate) reference_id: String,
    pub(crate) status: MailOutboxStatus,
    pub(crate) attempt_count: i64,
    pub(crate) available_at: i64,
    pub(crate) lease_expires_at: Option<i64>,
    pub(crate) last_error_code: Option<MailDeliveryErrorCode>,
    pub(crate) sent_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

#[cfg(test)]
pub(crate) struct MailOutboxPage {
    pub(crate) messages: Vec<StoredMailOutboxMessage>,
    pub(crate) total_count: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserInvitationStatus {
    Pending,
    Accepted,
    Revoked,
    Expired,
}

impl_str_enum! {
    pub(crate) enum UserInvitationStatus,
    err = StorageError,
    unknown = StorageError::Serialization("unknown user invitation status".to_owned()),
    {
        Pending => "PENDING",
        Accepted => "ACCEPTED",
        Revoked => "REVOKED",
        Expired => "EXPIRED",
    }
}

pub(crate) struct NewUserInvitation<'a> {
    pub(crate) id: &'a str,
    pub(crate) recipient_email: &'a str,
    pub(crate) created_by_user_id: Option<&'a str>,
    pub(crate) preset_id: &'a str,
    pub(crate) preset_name: &'a str,
    pub(crate) preset_version: i64,
    pub(crate) permission_snapshot_json: &'a str,
    pub(crate) expires_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserInvitationCreateResult {
    Created,
    AlreadyPending,
    RateLimited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserInvitationResendResult {
    Queued,
    NotResendable,
    RateLimited,
}

pub(crate) const INVITATION_EMAIL_RATE_LIMIT_PER_HOUR: i64 = 5;
pub(crate) const INVITATION_EMAIL_RATE_WINDOW_SECONDS: i64 = 60 * 60;

#[allow(dead_code)] // LUX-789 consumes the full invitation profile in its admin API.
pub(crate) struct StoredUserInvitation {
    pub(crate) id: String,
    pub(crate) recipient_email: String,
    pub(crate) created_by_user_id: Option<String>,
    pub(crate) accepted_user_id: Option<String>,
    pub(crate) status: UserInvitationStatus,
    pub(crate) preset_id: String,
    pub(crate) preset_name: String,
    pub(crate) preset_version: i64,
    pub(crate) permission_snapshot_json: String,
    pub(crate) expires_at: i64,
    pub(crate) accepted_at: Option<i64>,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) struct UserInvitationPage {
    pub(crate) entries: Vec<StoredUserInvitation>,
    pub(crate) page_size: i64,
    pub(crate) total_count: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailChallengeKind {
    Invitation,
    EmailVerification,
}

impl_str_enum! {
    pub(crate) enum MailChallengeKind,
    err = StorageError,
    unknown = StorageError::Serialization("unknown mail challenge kind".to_owned()),
    {
        Invitation => "INVITATION",
        EmailVerification => "EMAIL_VERIFICATION",
    }
}

pub(crate) struct NewMailChallenge<'a> {
    pub(crate) id: &'a str,
    pub(crate) kind: MailChallengeKind,
    pub(crate) recipient_email: &'a str,
    pub(crate) reference_id: &'a str,
    pub(crate) token_hash: &'a [u8],
    pub(crate) expires_at: i64,
}

// The digest is internal storage state and must never be mapped into an API DTO.
pub(crate) struct StoredMailChallenge {
    pub(crate) id: String,
    pub(crate) kind: MailChallengeKind,
    pub(crate) recipient_email: String,
    pub(crate) reference_id: String,
    pub(crate) token_hash: Vec<u8>,
    pub(crate) expires_at: i64,
    pub(crate) consumed_at: Option<i64>,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) created_at: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct MailChallengeRecord {
    pub(crate) id: String,
    pub(crate) challenge_kind: String,
    pub(crate) recipient_email: String,
    pub(crate) reference_id: String,
    pub(crate) token_hash: Vec<u8>,
    pub(crate) expires_at: i64,
    pub(crate) consumed_at: Option<i64>,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) created_at: i64,
}

impl TryFrom<MailChallengeRecord> for StoredMailChallenge {
    type Error = StorageError;

    fn try_from(record: MailChallengeRecord) -> Result<Self, Self::Error> {
        if record.token_hash.len() != 32 {
            return Err(StorageError::Serialization(
                "mail challenge digest has invalid length".to_owned(),
            ));
        }
        Ok(Self {
            id: record.id,
            kind: MailChallengeKind::parse(&record.challenge_kind)?,
            recipient_email: record.recipient_email,
            reference_id: record.reference_id,
            token_hash: record.token_hash,
            expires_at: record.expires_at,
            consumed_at: record.consumed_at,
            revoked_at: record.revoked_at,
            created_at: record.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct MailOutboxRecord {
    pub(crate) id: String,
    pub(crate) idempotency_key: String,
    pub(crate) recipient_email: String,
    pub(crate) template_kind: String,
    pub(crate) reference_id: String,
    pub(crate) status: String,
    pub(crate) attempt_count: i64,
    pub(crate) available_at: i64,
    pub(crate) lease_expires_at: Option<i64>,
    pub(crate) last_error_code: Option<String>,
    pub(crate) sent_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct UserInvitationRecord {
    pub(crate) id: String,
    pub(crate) recipient_email: String,
    pub(crate) created_by_user_id: Option<String>,
    pub(crate) accepted_user_id: Option<String>,
    pub(crate) status: String,
    pub(crate) preset_id: String,
    pub(crate) preset_name: String,
    pub(crate) preset_version: i64,
    pub(crate) permission_snapshot_json: String,
    pub(crate) expires_at: i64,
    pub(crate) accepted_at: Option<i64>,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct UserRegistrationRequestRecord {
    pub(crate) recipient_email: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) password_hash: Option<String>,
    pub(crate) email_verified_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct UserRegistrationRequestSummaryRecord {
    pub(crate) id: String,
    pub(crate) recipient_email: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) permission_snapshot_json: String,
    pub(crate) status: String,
    pub(crate) expires_at: i64,
    pub(crate) email_verified_at: Option<i64>,
    pub(crate) reviewed_at: Option<i64>,
    pub(crate) reviewed_by_user_id: Option<String>,
    pub(crate) approved_user_id: Option<String>,
    pub(crate) last_error_code: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) const USER_REGISTRATION_MAIL_RATE_LIMIT_PER_HOUR: i64 = 5;
pub(crate) const USER_REGISTRATION_MAIL_RATE_WINDOW_SECONDS: i64 = 60 * 60;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UserInvitationPermissionSnapshot {
    pub(crate) is_admin: bool,
    pub(crate) can_manage_server: bool,
    pub(crate) permissions: UserInvitationPermissionSnapshotFields,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UserInvitationPermissionSnapshotFields {
    pub(crate) library_access_mode: String,
    pub(crate) library_ids: Vec<String>,
    pub(crate) can_download: bool,
    pub(crate) can_play: bool,
    pub(crate) max_simultaneous_playbacks: i64,
    pub(crate) allow_remux: bool,
    pub(crate) allow_audio_transcode: bool,
    pub(crate) allow_video_transcode: bool,
}

impl TryFrom<MailOutboxRecord> for StoredMailOutboxMessage {
    type Error = StorageError;

    fn try_from(record: MailOutboxRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: record.id,
            idempotency_key: record.idempotency_key,
            recipient_email: record.recipient_email,
            template_kind: MailOutboxTemplateKind::parse(&record.template_kind)?,
            reference_id: record.reference_id,
            status: MailOutboxStatus::parse(&record.status)?,
            attempt_count: record.attempt_count,
            available_at: record.available_at,
            lease_expires_at: record.lease_expires_at,
            last_error_code: record
                .last_error_code
                .as_deref()
                .map(MailDeliveryErrorCode::parse)
                .transpose()?,
            sent_at: record.sent_at,
            created_at: record.created_at,
            updated_at: record.updated_at,
        })
    }
}

impl TryFrom<UserInvitationRecord> for StoredUserInvitation {
    type Error = StorageError;

    fn try_from(record: UserInvitationRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: record.id,
            recipient_email: record.recipient_email,
            created_by_user_id: record.created_by_user_id,
            accepted_user_id: record.accepted_user_id,
            status: UserInvitationStatus::parse(&record.status)?,
            preset_id: record.preset_id,
            preset_name: record.preset_name,
            preset_version: record.preset_version,
            permission_snapshot_json: record.permission_snapshot_json,
            expires_at: record.expires_at,
            accepted_at: record.accepted_at,
            revoked_at: record.revoked_at,
            created_at: record.created_at,
            updated_at: record.updated_at,
        })
    }
}

/// Row of the persistent recommendation rating-median cache read.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct RecommendationRatingMedianRow {
    pub(crate) median_rating: f64,
    pub(crate) calculated_at: i64,
}

/// Row of the `_sqlx_migrations` schema version projection.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct SchemaVersionRow {
    pub(crate) version: i64,
}

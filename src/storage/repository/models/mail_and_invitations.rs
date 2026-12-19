use super::super::*;

// LUX-783 constructs these templates in the delivery worker.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailOutboxTemplateKind {
    Invitation,
    EmailVerification,
}

#[allow(dead_code)]
impl MailOutboxTemplateKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Invitation => "INVITATION",
            Self::EmailVerification => "EMAIL_VERIFICATION",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "INVITATION" => Ok(Self::Invitation),
            "EMAIL_VERIFICATION" => Ok(Self::EmailVerification),
            _ => Err(StorageError::Serialization(
                "unknown mail template kind".to_owned(),
            )),
        }
    }
}

// LUX-783 and LUX-784 consume these states in delivery and queue administration.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailOutboxStatus {
    Pending,
    Sending,
    RetryWait,
    Sent,
    Failed,
}

#[allow(dead_code)]
impl MailOutboxStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Sending => "SENDING",
            Self::RetryWait => "RETRY_WAIT",
            Self::Sent => "SENT",
            Self::Failed => "FAILED",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "PENDING" => Ok(Self::Pending),
            "SENDING" => Ok(Self::Sending),
            "RETRY_WAIT" => Ok(Self::RetryWait),
            "SENT" => Ok(Self::Sent),
            "FAILED" => Ok(Self::Failed),
            _ => Err(StorageError::Serialization(
                "unknown mail outbox status".to_owned(),
            )),
        }
    }
}

// LUX-783 maps transport failures to these fixed, non-sensitive values.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailDeliveryErrorCode {
    SmtpUnavailable,
    SettingsMissing,
    TemplateMissing,
    ReferenceMissing,
}

#[allow(dead_code)]
impl MailDeliveryErrorCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SmtpUnavailable => "SMTP_UNAVAILABLE",
            Self::SettingsMissing => "SETTINGS_UNAVAILABLE",
            Self::TemplateMissing => "TEMPLATE_UNAVAILABLE",
            Self::ReferenceMissing => "REFERENCE_UNAVAILABLE",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "SMTP_UNAVAILABLE" => Ok(Self::SmtpUnavailable),
            "SETTINGS_UNAVAILABLE" => Ok(Self::SettingsMissing),
            "TEMPLATE_UNAVAILABLE" => Ok(Self::TemplateMissing),
            "REFERENCE_UNAVAILABLE" => Ok(Self::ReferenceMissing),
            _ => Err(StorageError::Serialization(
                "unknown mail delivery error code".to_owned(),
            )),
        }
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

// LUX-784 maps this bounded page to the admin queue API.
#[allow(dead_code)]
pub(crate) struct MailOutboxPage {
    pub(crate) messages: Vec<StoredMailOutboxMessage>,
    pub(crate) total_count: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)] // LUX-789 consumes these states in the invitation API.
pub(crate) enum UserInvitationStatus {
    Pending,
    Accepted,
    Revoked,
    Expired,
}

impl UserInvitationStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Accepted => "ACCEPTED",
            Self::Revoked => "REVOKED",
            Self::Expired => "EXPIRED",
        }
    }

    #[allow(dead_code)] // LUX-789 parses persisted states in the invitation API.
    pub(crate) fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "PENDING" => Ok(Self::Pending),
            "ACCEPTED" => Ok(Self::Accepted),
            "REVOKED" => Ok(Self::Revoked),
            "EXPIRED" => Ok(Self::Expired),
            _ => Err(StorageError::Serialization(
                "unknown user invitation status".to_owned(),
            )),
        }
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

#[allow(dead_code)] // LUX-789 returns this page from the invitation API.
pub(crate) struct UserInvitationPage {
    pub(crate) entries: Vec<StoredUserInvitation>,
    pub(crate) page_size: i64,
    pub(crate) total_count: i64,
}

// LUX-784 uses this type to rebuild a stable, non-persisted mail link token.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MailChallengeKind {
    Invitation,
    EmailVerification,
}

#[allow(dead_code)]
impl MailChallengeKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Invitation => "INVITATION",
            Self::EmailVerification => "EMAIL_VERIFICATION",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "INVITATION" => Ok(Self::Invitation),
            "EMAIL_VERIFICATION" => Ok(Self::EmailVerification),
            _ => Err(StorageError::Serialization(
                "unknown mail challenge kind".to_owned(),
            )),
        }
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
#[allow(dead_code)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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
#[allow(dead_code)] // LUX-789 consumes this record in the invitation API.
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

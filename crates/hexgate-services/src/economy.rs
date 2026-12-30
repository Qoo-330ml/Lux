//! User Economy & Portal Service (Go 1:1 parity):
//! - `economy_settings_v2` JSON settings (defaults: `points_per_yuan=10`, `max_points_discount_pct=25`, `unban_buffer_days=3`)
//! - Local-timezone transactional daily check-in with VIP/group multiplier, 7/14/30-day milestones, and 7-day calendar
//! - Non-destructive shop seeding, ban/permanent checks, temporary perks (`ip_boost_temp`, `group_trial`) with revert payload
//! - `GraceWorker` hourly grace deduction -> day-25 warning -> day-30/exhausted Emby auto-disable + ban state + temp perk reversion
//! - Self-unban with `unban_buffer_days` (3 days) & Emby sync rollback
//! - Case-insensitive coupons / user red packets with 5% fee, ban block, and arbitrary `total_granules`
//! - `/my` portal PBKDF2 fallback authentication (`hexgate_core::crypto_util::{hash_portal_password, verify_portal_password}`)
//! - Go `wallet_transactions.type` enum compatibility & complete inflation statistics

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use dashmap::DashMap;
use hexgate_core::crypto_util::{hash_portal_password, verify_portal_password};
use hexgate_core::host_bridges::{HostClearDisabledOutcome, HostUserProvisioningBridge};
use hexgate_core::{EmbyConfig, HexError, Result};
use hexgate_db::{EmbyUserAccountRow, Store};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::FromRow;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::emby_client::EmbyHttpClient;

pub const ECONOMY_SETTINGS_KEY: &str = "economy_settings_v2";
pub const DEFAULT_POINTS_PER_YUAN: i64 = 10;
pub const DEFAULT_MAX_POINTS_DISCOUNT_PCT: i64 = 25;
pub const BAN_REASON_EXPIRED_GRACE: &str = "expired_grace_exhausted";
pub const BAN_REASON_REFUND_REVOKED: &str = "refund_revoked";
pub const ERR_ALREADY_CHECKED_IN: &str = "今日已签到，明天再来吧";

// Shop item types (Go parity)
pub const ITEM_TYPE_RENEW_DAYS: &str = "renew_days";
pub const ITEM_TYPE_IP_BOOST_TEMP: &str = "ip_boost_temp";
pub const ITEM_TYPE_IP_BOOST_PERM: &str = "ip_boost_perm";
pub const ITEM_TYPE_GROUP_TRIAL: &str = "group_trial";
pub const ITEM_TYPE_UNBAN_PACK: &str = "unban_pack";
pub const ITEM_TYPE_SELF_UNBAN: &str = "self_unban";
pub const ITEM_TYPE_INVITE_CODE: &str = "invite_code";

// Redeem statuses
pub const REDEEM_STATUS_DONE: &str = "done";
pub const REDEEM_STATUS_ACTIVE: &str = "active";
pub const REDEEM_STATUS_REVERTED: &str = "reverted";
pub const REDEEM_STATUS_PENDING: &str = "pending";
pub const REDEEM_STATUS_FAILED: &str = "failed";
pub const DEFAULT_STALE_PENDING_REDEEM_SECS: i64 = 300;

// Go wallet_transactions.type canonical enum
pub const TX_TYPE_CHECKIN: &str = "checkin";
pub const TX_TYPE_CASHBACK: &str = "cashback";
pub const TX_TYPE_INVITE_REBATE: &str = "invite_rebate";
pub const TX_TYPE_AIRDROP: &str = "airdrop";
pub const TX_TYPE_COUPON_CLAIM: &str = "coupon_claim";
pub const TX_TYPE_ORDER_POINTS_UNHOLD: &str = "order_points_unhold";
pub const TX_TYPE_ORDER_POINTS_REFUND: &str = "order_points_refund";
pub const TX_TYPE_SHOP_REDEEM: &str = "shop_redeem";
pub const TX_TYPE_GRACE_DEDUCT: &str = "grace_deduct";
pub const TX_TYPE_SELF_UNBAN: &str = "self_unban";
pub const TX_TYPE_ORDER_POINTS_HOLD: &str = "order_points_hold";
pub const TX_TYPE_COUPON_CREATE: &str = "coupon_create";
pub const TX_TYPE_COUPON_FEE: &str = "coupon_fee";
pub const TX_TYPE_COUPON_REFUND: &str = "coupon_refund";
pub const TX_TYPE_CASHBACK_CLAWBACK: &str = "cashback_clawback";
pub const TX_TYPE_INVITE_REBATE_CLAWBACK: &str = "invite_rebate_clawback";
pub const TX_TYPE_ADMIN_ADJUST: &str = "admin_adjust";

/// Go `economy_settings_v2` JSON structure stored in `economy_settings(key='economy_settings_v2')`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomySettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_points_per_yuan")]
    pub points_per_yuan: i64,
    #[serde(default = "default_checkin_min")]
    pub checkin_base_min: i64,
    #[serde(default = "default_checkin_max")]
    pub checkin_base_max: i64,
    #[serde(default = "default_streak_7")]
    pub checkin_streak_7_bonus: i64,
    #[serde(default = "default_streak_14")]
    pub checkin_streak_14_bonus: i64,
    #[serde(default = "default_streak_30")]
    pub checkin_streak_30_bonus: i64,
    #[serde(default = "default_vip_mult")]
    pub checkin_vip_multiplier: f64,
    /// Optional per-group check-in multipliers (`group_id` or `group_name` -> multiplier).
    #[serde(default)]
    pub group_checkin_multipliers: BTreeMap<String, f64>,
    #[serde(default = "default_cashback_pct")]
    pub cashback_rate_pct: i64,
    #[serde(default = "default_invite_first_pay_pct")]
    pub invite_first_pay_pct: i64,
    #[serde(default = "default_daily_grace_cost")]
    pub daily_grace_cost: i64,
    #[serde(default = "default_max_grace_days")]
    pub max_grace_days: i64,
    #[serde(default = "default_grace_warn_day")]
    pub grace_warn_day: i64,
    #[serde(default = "default_unban_cost")]
    pub unban_cost: i64,
    #[serde(default = "default_unban_buffer_days")]
    pub unban_buffer_days: i64,
    #[serde(default = "default_max_discount_pct")]
    pub max_points_discount_pct: i64,
    #[serde(default = "default_true")]
    pub user_redpacket_enabled: bool,
    #[serde(default = "default_redpacket_fee_pct")]
    pub user_redpacket_fee_pct: i64,
    #[serde(default = "default_invite_code_cost")]
    pub invite_code_cost: i64,
    #[serde(default = "default_invite_code_days")]
    pub invite_code_account_days: i64,
    #[serde(default = "default_invite_code_hours")]
    pub invite_code_expire_hours: i64,
}

fn default_true() -> bool {
    true
}
fn default_points_per_yuan() -> i64 {
    DEFAULT_POINTS_PER_YUAN
}
fn default_checkin_min() -> i64 {
    5
}
fn default_checkin_max() -> i64 {
    10
}
fn default_streak_7() -> i64 {
    20
}
fn default_streak_14() -> i64 {
    45
}
fn default_streak_30() -> i64 {
    100
}
fn default_vip_mult() -> f64 {
    1.2
}
fn default_cashback_pct() -> i64 {
    5
}
fn default_invite_first_pay_pct() -> i64 {
    10
}
fn default_daily_grace_cost() -> i64 {
    15
}
fn default_max_grace_days() -> i64 {
    30
}
fn default_grace_warn_day() -> i64 {
    25
}
fn default_unban_cost() -> i64 {
    150
}
fn default_unban_buffer_days() -> i64 {
    3
}
fn default_max_discount_pct() -> i64 {
    DEFAULT_MAX_POINTS_DISCOUNT_PCT
}
fn default_redpacket_fee_pct() -> i64 {
    5
}
fn default_invite_code_cost() -> i64 {
    200
}
fn default_invite_code_days() -> i64 {
    7
}
fn default_invite_code_hours() -> i64 {
    72
}

impl Default for EconomySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            points_per_yuan: DEFAULT_POINTS_PER_YUAN,
            checkin_base_min: 5,
            checkin_base_max: 10,
            checkin_streak_7_bonus: 20,
            checkin_streak_14_bonus: 45,
            checkin_streak_30_bonus: 100,
            checkin_vip_multiplier: 1.2,
            group_checkin_multipliers: BTreeMap::new(),
            cashback_rate_pct: 5,
            invite_first_pay_pct: 10,
            daily_grace_cost: 15,
            max_grace_days: 30,
            grace_warn_day: 25,
            unban_cost: 150,
            unban_buffer_days: 3,
            max_points_discount_pct: DEFAULT_MAX_POINTS_DISCOUNT_PCT,
            user_redpacket_enabled: true,
            user_redpacket_fee_pct: 5,
            invite_code_cost: 200,
            invite_code_account_days: 7,
            invite_code_expire_hours: 72,
        }
    }
}

impl EconomySettings {
    pub fn normalize(&mut self) {
        if self.points_per_yuan < 1 {
            self.points_per_yuan = DEFAULT_POINTS_PER_YUAN;
        }
        self.points_per_yuan = self.points_per_yuan.min(1000);
        self.checkin_base_min = self.checkin_base_min.max(0);
        if self.checkin_base_max < self.checkin_base_min {
            self.checkin_base_max = self.checkin_base_min;
        }
        self.checkin_streak_7_bonus = self.checkin_streak_7_bonus.max(0);
        self.checkin_streak_14_bonus = self.checkin_streak_14_bonus.max(0);
        self.checkin_streak_30_bonus = self.checkin_streak_30_bonus.max(0);
        self.checkin_vip_multiplier = self.checkin_vip_multiplier.clamp(1.0, 5.0);
        self.cashback_rate_pct = self.cashback_rate_pct.clamp(0, 50);
        self.invite_first_pay_pct = self.invite_first_pay_pct.clamp(0, 50);
        self.daily_grace_cost = self.daily_grace_cost.max(0);
        if self.max_grace_days < 1 {
            self.max_grace_days = 30;
        }
        self.max_grace_days = self.max_grace_days.min(90);
        self.grace_warn_day = self.grace_warn_day.clamp(1, self.max_grace_days);
        self.unban_cost = self.unban_cost.max(0);
        self.unban_buffer_days = self.unban_buffer_days.clamp(0, 30);
        // Hard safety cap matching Go: points discount can never exceed 50%.
        self.max_points_discount_pct = self.max_points_discount_pct.clamp(0, 50);
        self.user_redpacket_fee_pct = self.user_redpacket_fee_pct.clamp(0, 30);
        self.invite_code_cost = self.invite_code_cost.max(0);
        if self.invite_code_account_days < 1 {
            self.invite_code_account_days = 7;
        }
        if self.invite_code_expire_hours < 1 {
            self.invite_code_expire_hours = 72;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinResult {
    pub already_checked_in: bool,
    pub reward_granules: i64,
    pub streak_days: i64,
    pub balance_after: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedCheckinResult {
    pub already_checked_in: bool,
    pub date: String,
    pub streak: i64,
    pub base_reward: i64,
    pub vip_bonus: i64,
    pub milestone_bonus: i64,
    pub total_reward: i64,
    pub balance_after: i64,
    pub is_vip: bool,
}

/// Distinct check-in error allowing HTTP routes to map duplicate check-ins directly to `409 Conflict`.
#[derive(Debug, thiserror::Error)]
pub enum CheckinError {
    #[error("今日已签到，明天再来吧")]
    AlreadyCheckedIn(DetailedCheckinResult),
    #[error(transparent)]
    Other(#[from] HexError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonalInviteResult {
    pub code: String,
    pub token: String,
    pub invite_path: String,
    pub cost_granules: i64,
    pub expires_at: String,
    pub account_valid_days: i64,
    pub balance_after: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInviteSummary {
    pub code: String,
    pub token_prefix: String,
    pub status: String,
    pub expires_at: String,
    pub account_valid_days: i64,
    pub cost_granules: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub invitee_emby_user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub invitee_emby_user_name: String,
    pub rebate_granules: i64,
    pub rebate_paid: bool,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinDayStatus {
    pub date: String,
    pub checked_in: bool,
    pub reward_granules: i64,
    pub is_today: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinCalendar {
    pub checked_in_today: bool,
    pub streak: i64,
    pub next_milestone: i64,
    pub next_bonus: i64,
    pub days: Vec<CheckinDayStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouponClaimResult {
    pub code: String,
    pub reward_granules: i64,
    pub balance_after: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PointsShopItemRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub item_type: String,
    pub cost_granules: i64,
    pub duration_days: i64,
    pub ip_delta: i64,
    pub group_id: String,
    pub valid_days: i64,
    pub stock: i64,
    pub sold: i64,
    pub per_user_limit: i64,
    pub badge: String,
    pub features_json: String,
    pub enabled: bool,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PointsRedeemOrderRow {
    pub id: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub item_id: String,
    pub item_name: String,
    pub item_type: String,
    pub cost_granules: i64,
    pub status: String,
    pub result_summary: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PointsCouponRow {
    pub id: String,
    pub code: String,
    pub title: String,
    pub creator_type: String,
    pub creator_emby_user_id: String,
    pub creator_name: String,
    pub split_mode: String,
    pub total_granules: i64,
    pub remaining_granules: i64,
    pub per_claim_granules: i64,
    pub max_claims: i64,
    pub claimed_count: i64,
    pub expires_at: Option<String>,
    pub enabled: bool,
    pub note: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct WalletTransactionRow {
    pub id: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub amount_granules: i64,
    pub balance_after: i64,
    #[sqlx(rename = "type")]
    pub tx_type: String,
    pub note: String,
    pub operator: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomyStats {
    pub total_users: i64,
    pub total_granules_circulating: i64,
    pub total_checkins: i64,
    pub total_redeems: i64,
    pub active_coupons: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct WalletTypeBreakdown {
    #[sqlx(rename = "type")]
    pub tx_type: String,
    pub count: i64,
    pub total_granules: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InflationStats {
    pub total_supply: i64,
    pub total_earned: i64,
    pub total_burned: i64,
    pub earned_7d: i64,
    pub burned_7d: i64,
    pub today_checkin_count: i64,
    pub grace_deduct_users: i64,
    pub grace_banned_users: i64,
    pub active_temp_perks: i64,
    pub by_type: Vec<WalletTypeBreakdown>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointsDiscountQuote {
    pub enabled: bool,
    pub user_balance: i64,
    pub points_per_yuan: i64,
    pub max_discount_pct: i64,
    pub max_usable_points: i64,
    pub max_discount_cents: i64,
    pub applied_points: i64,
    pub discount_cents: i64,
    pub original_amount_cents: i64,
    pub final_amount_cents: i64,
    pub estimated_cashback: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfUnbanResult {
    pub cost_granules: i64,
    pub buffer_days: i64,
    pub new_expires_at: String,
    pub balance_after: i64,
    pub emby_synced: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraceAlertUser {
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub grace_days: i64,
    pub max_grace_days: i64,
    pub remaining_granules: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GracePassSummary {
    pub date: String,
    pub expired_scanned: usize,
    pub grace_deducted: usize,
    pub grace_warned: usize,
    pub auto_banned: usize,
    pub temp_perks_reverted: usize,
    pub errors: usize,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub day25_warnings: Vec<GraceAlertUser>,
    #[serde(default)]
    pub day30_banned: Vec<GraceAlertUser>,
}

pub type GraceRunReport = GracePassSummary;
pub type GraceAlertHook = Arc<dyn Fn(&GraceRunReport) + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateUserRedPacketRequest {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_fixed_split")]
    pub split_mode: String,
    pub total_granules: i64,
    pub max_claims: i64,
    #[serde(default)]
    pub expire_hours: i64,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateAdminCouponRequest {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_fixed_split")]
    pub split_mode: String,
    #[serde(default)]
    pub total_granules: i64,
    #[serde(default)]
    pub per_claim_granules: i64,
    pub max_claims: i64,
    #[serde(default)]
    pub expires_in_hours: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub operator: String,
}

fn default_fixed_split() -> String {
    "fixed".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalAuthResult {
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub via_fallback: bool,
    pub is_grace_banned: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrderFulfilledPointsResult {
    pub cashback_granules: i64,
    pub invite_rebate_granules: i64,
    pub inviter_emby_user_id: String,
    pub auto_unbanned: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrderRefundedPointsEvent {
    pub refund_id: String,
    pub order_id: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub order_amount_cents: i64,
    pub refund_amount_cents: i64,
    pub full_refund: bool,
    pub points_used: i64,
    pub points_held: bool,
    pub cashback_granules: i64,
}

#[derive(Debug, Clone, Default)]
pub struct AdjustGranulesRequest {
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub delta: i64,
    pub tx_type: String,
    pub related_type: String,
    pub related_id: String,
    pub related_order_id: String,
    pub idempotency_key: String,
    pub note: String,
    pub operator: String,
    pub allow_clamp_to_zero: bool,
}

#[derive(Clone)]
pub struct EconomyService {
    store: Store,
    emby_cfg: Arc<RwLock<Option<EmbyConfig>>>,
    host_users: Arc<RwLock<Option<Arc<dyn HostUserProvisioningBridge>>>>,
    unban_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl EconomyService {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            emby_cfg: Arc::new(RwLock::new(None)),
            host_users: Arc::new(RwLock::new(None)),
            unban_locks: Arc::new(DashMap::new()),
        }
    }

    pub fn with_emby(store: Store, emby_cfg: EmbyConfig) -> Self {
        Self {
            store,
            emby_cfg: Arc::new(RwLock::new(Some(emby_cfg))),
            host_users: Arc::new(RwLock::new(None)),
            unban_locks: Arc::new(DashMap::new()),
        }
    }

    pub fn set_host_users(&self, bridge: Option<Arc<dyn HostUserProvisioningBridge>>) {
        if let Ok(mut g) = self.host_users.write() {
            *g = bridge;
        }
    }

    fn host_users(&self) -> Option<Arc<dyn HostUserProvisioningBridge>> {
        self.host_users.read().ok().and_then(|g| g.clone())
    }

    async fn enable_remote_user_with_retry(&self, uid: &str, reason: &str) -> Option<Result<()>> {
        if let Some(host) = self.host_users() {
            let first = host.set_user_enabled(uid, true, reason).await;
            if first.is_ok() {
                return Some(Ok(()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            return Some(host.set_user_enabled(uid, true, reason).await);
        }
        if let Some(client) = self.emby_client() {
            return Some(enable_emby_user_with_retry(&client, uid).await);
        }
        None
    }

    async fn set_remote_user_disabled(
        &self,
        uid: &str,
        disabled: bool,
        reason: &str,
    ) -> Option<Result<()>> {
        if let Some(host) = self.host_users() {
            return Some(host.set_user_enabled(uid, !disabled, reason).await);
        }
        if let Some(client) = self.emby_client() {
            return Some(client.set_user_disabled(uid, disabled).await);
        }
        None
    }

    fn user_unban_lock(&self, emby_user_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.unban_locks
            .entry(emby_user_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn configure_emby(&self, emby_cfg: EmbyConfig) {
        if let Ok(mut g) = self.emby_cfg.write() {
            *g = Some(emby_cfg);
        }
    }

    fn emby_client(&self) -> Option<EmbyHttpClient> {
        self.emby_cfg
            .read()
            .ok()
            .and_then(|g| g.as_ref().and_then(EmbyHttpClient::from_config))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    // -------------------------------------------------------------------------
    // Go economy_settings_v2 JSON Settings & Legacy KV Settings
    // -------------------------------------------------------------------------

    pub async fn has_economy_settings_v2(&self) -> bool {
        sqlx::query_scalar::<_, String>("SELECT value FROM economy_settings WHERE key = ? LIMIT 1")
            .bind(ECONOMY_SETTINGS_KEY)
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub async fn get_economy_settings(&self) -> Result<EconomySettings> {
        let mut settings = EconomySettings::default();
        let raw: Option<String> =
            sqlx::query_scalar("SELECT value FROM economy_settings WHERE key = ? LIMIT 1")
                .bind(ECONOMY_SETTINGS_KEY)
                .fetch_optional(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

        if let Some(json_str) = raw.filter(|s| !s.trim().is_empty()) {
            if let Ok(parsed) = serde_json::from_str::<EconomySettings>(&json_str) {
                settings = parsed;
            }
        } else {
            // Merge legacy flat keys when v2 JSON row has not yet been saved.
            let legacy = self.get_settings().await.unwrap_or_default();
            if let Some(v) = legacy.get("points_per_yuan").and_then(|s| s.parse().ok()) {
                settings.points_per_yuan = v;
            }
            if let Some(v) = legacy
                .get("unban_cost_granules")
                .and_then(|s| s.parse().ok())
            {
                settings.unban_cost = v;
            }
            if let Some(v) = legacy
                .get("unban_fee_granules")
                .and_then(|s| s.parse().ok())
            {
                settings.unban_cost = v;
            }
            if let Some(v) = legacy.get("unban_buffer_days").and_then(|s| s.parse().ok()) {
                settings.unban_buffer_days = v;
            }
            if let Some(v) = legacy.get("invite_code_cost").and_then(|s| s.parse().ok()) {
                settings.invite_code_cost = v;
            }
            if let Some(v) = legacy.get("daily_grace_cost").and_then(|s| s.parse().ok()) {
                settings.daily_grace_cost = v;
            }
            if let Some(v) = legacy
                .get("max_points_discount_pct")
                .and_then(|s| s.parse().ok())
            {
                settings.max_points_discount_pct = v;
            }
        }
        settings.normalize();
        Ok(settings)
    }

    pub async fn save_economy_settings(
        &self,
        settings: &EconomySettings,
    ) -> Result<EconomySettings> {
        let mut norm = settings.clone();
        norm.normalize();
        let encoded =
            serde_json::to_string(&norm).map_err(|e| HexError::Serialization(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO economy_settings (key, value, updated_at) VALUES (?, ?, ?)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at"#,
        )
        .bind(ECONOMY_SETTINGS_KEY)
        .bind(&encoded)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(norm)
    }

    pub async fn ensure_user_account(
        &self,
        emby_user_id: &str,
        emby_user_name: &str,
    ) -> Result<EmbyUserAccountRow> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT OR IGNORE INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?)"#,
        )
        .bind(emby_user_id)
        .bind(emby_user_name)
        .bind(emby_user_name)
        .bind(&now)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        sqlx::query_as("SELECT * FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(emby_user_id)
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    /// Atomic, idempotent balance adjustment supporting `allow_clamp_to_zero` for clawbacks.
    /// Returns `(balance_after, applied, effective_delta)`.
    pub async fn adjust_granules(&self, req: &AdjustGranulesRequest) -> Result<(i64, bool, i64)> {
        let uid = req.emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }
        let now_iso = Utc::now().to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;
        let res = adjust_granules_tx(&mut tx, req, &now_iso).await?;
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res)
    }

    pub async fn get_user_balance(&self, emby_user_id: &str) -> Result<i64> {
        let bal: Option<i64> =
            sqlx::query_scalar("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
                .bind(emby_user_id.trim())
                .fetch_optional(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(bal.unwrap_or(0))
    }

    /// Compute exact points discount quote matching Go `economy.QuotePointsDiscount`.
    pub async fn quote_points_discount(
        &self,
        user_id: &str,
        original_amount_cents: i64,
        requested_points: i64,
    ) -> Result<PointsDiscountQuote> {
        let cfg = self.get_economy_settings().await?;
        let bal = self.get_user_balance(user_id).await?;
        Ok(calculate_points_discount(
            &cfg,
            original_amount_cents,
            requested_points,
            Some(bal),
        ))
    }

    // -------------------------------------------------------------------------
    // Local-Timezone Transactional Daily Check-in & 7-Day Calendar
    // -------------------------------------------------------------------------

    /// Perform idempotent daily check-in (local timezone, transactional).
    pub async fn daily_checkin(&self, emby_user_id: &str) -> Result<CheckinResult> {
        let detailed = self.daily_checkin_detailed(emby_user_id, "").await?;
        Ok(CheckinResult {
            already_checked_in: detailed.already_checked_in,
            reward_granules: detailed.total_reward,
            streak_days: detailed.streak,
            balance_after: detailed.balance_after,
        })
    }

    /// Detailed Go-compatible local-timezone transactional check-in with VIP/group multiplier
    /// and 7/14/30-day streak milestones. Returns `Err(CheckinError::AlreadyCheckedIn(_))` when
    /// the user has already checked in today so HTTP routes can respond with `409 Conflict`.
    pub async fn daily_checkin_strict(
        &self,
        emby_user_id: &str,
        fallback_user_name: &str,
    ) -> std::result::Result<DetailedCheckinResult, CheckinError> {
        let res = self
            .daily_checkin_detailed(emby_user_id, fallback_user_name)
            .await?;
        if res.already_checked_in {
            return Err(CheckinError::AlreadyCheckedIn(res));
        }
        Ok(res)
    }

    /// Detailed Go-compatible local-timezone transactional check-in with VIP/group multiplier
    /// and 7/14/30-day streak milestones.
    pub async fn daily_checkin_detailed(
        &self,
        emby_user_id: &str,
        fallback_user_name: &str,
    ) -> Result<DetailedCheckinResult> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }
        let cfg = self.get_economy_settings().await?;
        if !cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }

        let now_local = Local::now();
        let now_utc = Utc::now();
        let now_iso = now_utc.to_rfc3339();
        let today_date = now_local.date_naive();
        let today = today_date.format("%Y-%m-%d").to_string();
        let yesterday = (today_date - ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string();

        // Check active ban: non-grace bans cannot check in.
        if let Some(host) = self.host_users()
            && let Some(user) = host.get_user(uid).await?
            && user.is_disabled
            && user.disabled_reason.trim() != BAN_REASON_EXPIRED_GRACE
        {
            return Err(HexError::InvalidInput(
                "账号当前处于封禁状态，暂不可执行签到".into(),
            ));
        }

        let mut tx = self.store.begin_immediate().await?;

        if self.host_users().is_none() {
            let active_ban: Option<(String,)> = sqlx::query_as(
                "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if let Some((reason,)) = active_ban
                && reason != BAN_REASON_EXPIRED_GRACE
            {
                return Err(HexError::InvalidInput(
                    "账号当前处于封禁状态，暂不可执行签到".into(),
                ));
            }
        }

        let initial_name = if !fallback_user_name.trim().is_empty() {
            fallback_user_name.trim()
        } else {
            uid
        };
        sqlx::query(
            r#"INSERT OR IGNORE INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, granules, created_at, updated_at)
               VALUES (?, ?, ?, 0, ?, ?)"#,
        )
        .bind(uid)
        .bind(initial_name)
        .bind(initial_name)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let user: EmbyUserAccountRow =
            sqlx::query_as("SELECT * FROM emby_user_accounts WHERE emby_user_id = ?")
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
                .ok_or_else(|| HexError::NotFound(format!("user not found: {uid}")))?;

        let user_name = if !user.emby_user_name.trim().is_empty() {
            user.emby_user_name.clone()
        } else if !fallback_user_name.trim().is_empty() {
            fallback_user_name.trim().to_owned()
        } else {
            uid.to_owned()
        };

        // Idempotency check against both checkin_records and user.last_checkin_date.
        let existing_rec: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM checkin_records WHERE emby_user_id = ? AND checkin_date = ? LIMIT 1",
        )
        .bind(uid)
        .bind(&today)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        // Wave 27 D5-P2-4 / D1-P2-1: Align check-in VIP status with the shared local-timezone
        // expiry helper so accounts expiring today remain VIP for the full calendar day.
        let has_expiry = user
            .expires_at
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let is_vip = user.never_expires
            || (has_expiry
                && !hexgate_db::is_emby_account_expired(
                    user.expires_at.as_deref(),
                    false,
                    now_local,
                ));

        if existing_rec.is_some() || user.last_checkin_date == today {
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            return Ok(DetailedCheckinResult {
                already_checked_in: true,
                date: today,
                streak: user.checkin_streak,
                base_reward: 0,
                vip_bonus: 0,
                milestone_bonus: 0,
                total_reward: 0,
                balance_after: user.granules,
                is_vip,
            });
        }

        let next_streak = if user.last_checkin_date == yesterday {
            user.checkin_streak + 1
        } else {
            1
        };

        // Base reward: honor `checkin_base_min..=checkin_base_max` (defaults to [5, 10] matching Go).
        let base_reward = if cfg.checkin_base_max > cfg.checkin_base_min {
            rand::rngs::OsRng.gen_range(cfg.checkin_base_min..=cfg.checkin_base_max)
        } else {
            cfg.checkin_base_min
        };

        // Compute highest applicable multiplier: VIP multiplier or user-group multiplier.
        let mut effective_mult = if is_vip {
            cfg.checkin_vip_multiplier
        } else {
            1.0
        };
        if !cfg.group_checkin_multipliers.is_empty() {
            let user_groups: Vec<(String, String)> = sqlx::query_as(
                r#"SELECT g.id, g.name
                   FROM emby_user_groups g
                   INNER JOIN emby_user_group_members m ON m.group_id = g.id
                   WHERE m.user_id = ?"#,
            )
            .bind(uid)
            .fetch_all(&mut *tx)
            .await
            .unwrap_or_default();
            for (gid, gname) in user_groups {
                if let Some(&m) = cfg
                    .group_checkin_multipliers
                    .get(&gid)
                    .or_else(|| cfg.group_checkin_multipliers.get(&gname))
                {
                    effective_mult = effective_mult.max(m.clamp(1.0, 5.0));
                }
            }
        }

        let vip_bonus = if effective_mult > 1.0 && base_reward > 0 {
            let boosted = ((base_reward as f64) * effective_mult).round() as i64;
            (boosted - base_reward).max(0)
        } else {
            0
        };

        let milestone_bonus = if next_streak == 7 {
            cfg.checkin_streak_7_bonus
        } else if next_streak == 14 {
            cfg.checkin_streak_14_bonus
        } else if next_streak > 0 && next_streak % 30 == 0 {
            cfg.checkin_streak_30_bonus
        } else {
            0
        };

        let total_reward = base_reward + vip_bonus + milestone_bonus;

        sqlx::query(
            "INSERT INTO checkin_records (emby_user_id, emby_user_name, checkin_date, reward_granules, streak, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(uid)
        .bind(&user_name)
        .bind(&today)
        .bind(total_reward)
        .bind(next_streak)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        sqlx::query(
            "UPDATE emby_user_accounts SET checkin_streak = ?, last_checkin_date = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(next_streak)
        .bind(&today)
        .bind(&now_iso)
        .bind(uid)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let mut note = format!("每日签到第 {next_streak} 天（基础 +{base_reward}");
        if vip_bonus > 0 {
            note.push_str(&format!("，会员加成 +{vip_bonus}"));
        }
        if milestone_bonus > 0 {
            note.push_str(&format!("，连签里程碑 +{milestone_bonus}"));
        }
        note.push('）');

        let (balance_after, _, _) = adjust_granules_tx(
            &mut tx,
            &AdjustGranulesRequest {
                emby_user_id: uid.to_owned(),
                emby_user_name: user_name,
                delta: total_reward,
                tx_type: TX_TYPE_CHECKIN.into(),
                related_type: "checkin".into(),
                related_id: today.clone(),
                related_order_id: String::new(),
                idempotency_key: format!("checkin:{uid}:{today}"),
                note,
                operator: "system".into(),
                allow_clamp_to_zero: false,
            },
            &now_iso,
        )
        .await?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        Ok(DetailedCheckinResult {
            already_checked_in: false,
            date: today,
            streak: next_streak,
            base_reward,
            vip_bonus,
            milestone_bonus,
            total_reward,
            balance_after,
            is_vip,
        })
    }

    /// Return the N-day (default 7) check-in calendar strip and next streak milestone.
    pub async fn get_checkin_calendar(
        &self,
        emby_user_id: &str,
        days: i64,
    ) -> Result<CheckinCalendar> {
        let days = if !(1..=31).contains(&days) { 7 } else { days };
        let cfg = self.get_economy_settings().await?;
        let now_local = Local::now();
        let today_date = now_local.date_naive();
        let today = today_date.format("%Y-%m-%d").to_string();
        let yesterday = (today_date - ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let start = (today_date - ChronoDuration::days(days - 1))
            .format("%Y-%m-%d")
            .to_string();
        let uid = emby_user_id.trim();

        let records: Vec<(String, i64)> = sqlx::query_as(
            "SELECT checkin_date, reward_granules FROM checkin_records WHERE emby_user_id = ? AND checkin_date >= ?",
        )
        .bind(uid)
        .bind(&start)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let rec_map: BTreeMap<String, i64> = records.into_iter().collect();

        let acct: Option<(String, i64)> = sqlx::query_as(
            "SELECT last_checkin_date, checkin_streak FROM emby_user_accounts WHERE emby_user_id = ?",
        )
        .bind(uid)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let (last_date, streak_val) = acct.unwrap_or_default();
        let checked_in_today = last_date == today || rec_map.contains_key(&today);
        let effective_streak = if last_date == today || last_date == yesterday {
            streak_val
        } else {
            0
        };

        let (next_milestone, next_bonus) = if effective_streak < 7 {
            (7, cfg.checkin_streak_7_bonus)
        } else if effective_streak < 14 {
            (14, cfg.checkin_streak_14_bonus)
        } else {
            (
                ((effective_streak / 30) + 1) * 30,
                cfg.checkin_streak_30_bonus,
            )
        };

        let mut day_list = Vec::with_capacity(days as usize);
        for offset in (0..days).rev() {
            let d = (today_date - ChronoDuration::days(offset))
                .format("%Y-%m-%d")
                .to_string();
            let reward = rec_map.get(&d).copied();
            day_list.push(CheckinDayStatus {
                is_today: d == today,
                checked_in: reward.is_some(),
                reward_granules: reward.unwrap_or(0),
                date: d,
            });
        }

        Ok(CheckinCalendar {
            checked_in_today,
            streak: effective_streak,
            next_milestone,
            next_bonus,
            days: day_list,
        })
    }

    // -------------------------------------------------------------------------
    // Points Shop CRUD, Non-Destructive Seeding & Redemption
    // -------------------------------------------------------------------------

    pub async fn list_shop_items(&self, include_disabled: bool) -> Result<Vec<PointsShopItemRow>> {
        let sql = if include_disabled {
            "SELECT id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id, valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order, created_at, updated_at FROM points_shop_items WHERE deleted_at IS NULL ORDER BY sort_order ASC, id ASC"
        } else {
            "SELECT id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id, valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order, created_at, updated_at FROM points_shop_items WHERE deleted_at IS NULL AND enabled = 1 ORDER BY sort_order ASC, id ASC"
        };
        sqlx::query_as(sql)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn save_shop_item(&self, item: &PointsShopItemRow) -> Result<String> {
        let (clean_name, clean_type) = validate_shop_item_fields(item)?;
        let clean_features = if item.features_json.trim().is_empty() {
            "[]"
        } else {
            item.features_json.trim()
        };
        let clean_group_id = item.group_id.trim();
        let clean_badge = item.badge.trim();
        let now = Utc::now().to_rfc3339();
        let trimmed_id = item.id.trim();

        let mut tx = self.store.begin_immediate().await?;
        let id = if !trimmed_id.is_empty() {
            let existing: Option<(Option<String>,)> =
                sqlx::query_as("SELECT deleted_at FROM points_shop_items WHERE id = ?")
                    .bind(trimmed_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            match existing {
                Some((Some(_),)) => {
                    return Err(HexError::NotFound(format!(
                        "shop item not found: {trimmed_id}"
                    )));
                }
                Some((None,)) => {
                    sqlx::query(
                        r#"UPDATE points_shop_items SET
                             name = ?,
                             description = ?,
                             item_type = ?,
                             cost_granules = ?,
                             duration_days = ?,
                             ip_delta = ?,
                             group_id = ?,
                             valid_days = ?,
                             stock = ?,
                             per_user_limit = ?,
                             badge = ?,
                             features_json = ?,
                             enabled = ?,
                             sort_order = ?,
                             updated_at = ?
                           WHERE id = ? AND deleted_at IS NULL"#,
                    )
                    .bind(&clean_name)
                    .bind(&item.description)
                    .bind(clean_type)
                    .bind(item.cost_granules)
                    .bind(item.duration_days)
                    .bind(item.ip_delta)
                    .bind(clean_group_id)
                    .bind(item.valid_days)
                    .bind(item.stock)
                    .bind(item.per_user_limit)
                    .bind(clean_badge)
                    .bind(clean_features)
                    .bind(item.enabled)
                    .bind(item.sort_order)
                    .bind(&now)
                    .bind(trimmed_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                    tx.commit()
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                    return Ok(trimmed_id.to_owned());
                }
                None => trimmed_id.to_owned(),
            }
        } else {
            format!("item_{}", Uuid::now_v7().simple())
        };

        sqlx::query(
            r#"INSERT INTO points_shop_items
               (id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id,
                valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order,
                created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&id)
        .bind(&clean_name)
        .bind(&item.description)
        .bind(clean_type)
        .bind(item.cost_granules)
        .bind(item.duration_days)
        .bind(item.ip_delta)
        .bind(clean_group_id)
        .bind(item.valid_days)
        .bind(item.stock)
        .bind(item.sold)
        .bind(item.per_user_limit)
        .bind(clean_badge)
        .bind(clean_features)
        .bind(item.enabled)
        .bind(item.sort_order)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(id)
    }

    /// Strict update for an existing, non-deleted shop item (used by `PUT /api/admin/points/items/{id}`).
    pub async fn update_shop_item(&self, item: &PointsShopItemRow) -> Result<String> {
        let (clean_name, clean_type) = validate_shop_item_fields(item)?;
        let id = item.id.trim();
        if id.is_empty() {
            return Err(HexError::InvalidInput("shop item id is required".into()));
        }
        let clean_features = if item.features_json.trim().is_empty() {
            "[]"
        } else {
            item.features_json.trim()
        };
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            r#"UPDATE points_shop_items SET
                 name = ?,
                 description = ?,
                 item_type = ?,
                 cost_granules = ?,
                 duration_days = ?,
                 ip_delta = ?,
                 group_id = ?,
                 valid_days = ?,
                 stock = ?,
                 per_user_limit = ?,
                 badge = ?,
                 features_json = ?,
                 enabled = ?,
                 sort_order = ?,
                 updated_at = ?
               WHERE id = ? AND deleted_at IS NULL"#,
        )
        .bind(&clean_name)
        .bind(&item.description)
        .bind(clean_type)
        .bind(item.cost_granules)
        .bind(item.duration_days)
        .bind(item.ip_delta)
        .bind(item.group_id.trim())
        .bind(item.valid_days)
        .bind(item.stock)
        .bind(item.per_user_limit)
        .bind(item.badge.trim())
        .bind(clean_features)
        .bind(item.enabled)
        .bind(item.sort_order)
        .bind(&now)
        .bind(id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(HexError::NotFound(format!("shop item not found: {id}")));
        }
        Ok(id.to_owned())
    }

    pub async fn delete_shop_item(&self, id: &str) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE points_shop_items SET deleted_at = ?, enabled = 0, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    /// Non-destructive starter item seeding: skips seeding when any non-deleted shop item
    /// already exists so admin-deleted defaults are never resurrected on restart.
    pub async fn seed_default_shop_items(&self) -> Result<usize> {
        let (existing_active,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM points_shop_items WHERE deleted_at IS NULL")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        if existing_active > 0 {
            return Ok(0);
        }
        struct SeedItem {
            id: &'static str,
            name: &'static str,
            desc: &'static str,
            kind: &'static str,
            cost: i64,
            duration_days: i64,
            ip_delta: i64,
            valid_days: i64,
            per_user_limit: i64,
            badge: &'static str,
            features_json: &'static str,
            sort_order: i64,
        }
        let defaults = [
            SeedItem {
                id: "shop_renew_7d",
                name: "7天续期卡",
                desc: "延长观影有效期 7 天，并清零宽限扣分天数",
                kind: ITEM_TYPE_RENEW_DAYS,
                cost: 100,
                duration_days: 7,
                ip_delta: 0,
                valid_days: 7,
                per_user_limit: 0,
                badge: "入门热门",
                features_json: r#"["立即到账，有效期顺延 7 天","清零到期宽限扣分计数"]"#,
                sort_order: 10,
            },
            SeedItem {
                id: "shop_renew_30d",
                name: "30天月卡",
                desc: "延长观影有效期 30 天，适合长期活跃用户",
                kind: ITEM_TYPE_RENEW_DAYS,
                cost: 350,
                duration_days: 30,
                ip_delta: 0,
                valid_days: 30,
                per_user_limit: 0,
                badge: "超值推荐",
                features_json: r#"["有效期顺延 30 天","清零到期宽限扣分计数"]"#,
                sort_order: 20,
            },
            SeedItem {
                id: "shop_ip_boost",
                name: "并发IP+1卡",
                desc: "临时提升 1 个并发播放 IP 额度，到期自动恢复",
                kind: ITEM_TYPE_IP_BOOST_TEMP,
                cost: 150,
                duration_days: 30,
                ip_delta: 1,
                valid_days: 30,
                per_user_limit: 0,
                badge: "限时扩容",
                features_json: r#"["并发 IP 上限 +1","到期自动恢复原上限"]"#,
                sort_order: 30,
            },
            SeedItem {
                id: "shop_ip_boost_perm",
                name: "永久并发上限 +1",
                desc: "永久为账号增加 1 个同时在线 IP 并发名额",
                kind: ITEM_TYPE_IP_BOOST_PERM,
                cost: 600,
                duration_days: 0,
                ip_delta: 1,
                valid_days: 0,
                per_user_limit: 3,
                badge: "永久特权",
                features_json: r#"["并发 IP 上限永久 +1","单账号最多兑换 3 次"]"#,
                sort_order: 40,
            },
            SeedItem {
                id: "shop_unban_pack",
                name: "到期封禁自助解封包",
                desc: "仅适用于因到期宽限耗尽触发的自动封禁，解封并赠送 3 天缓冲期",
                kind: ITEM_TYPE_UNBAN_PACK,
                cost: 150,
                duration_days: 3,
                ip_delta: 0,
                valid_days: 3,
                per_user_limit: 0,
                badge: "自助救急",
                features_json: r#"["立即恢复 Emby 登录","赠送 3 天缓冲期，清零宽限天数"]"#,
                sort_order: 50,
            },
            SeedItem {
                id: "shop_invite_1",
                name: "好友邀请码",
                desc: "兑换 1 枚好友注册邀请码，好友首次现金付费可享返利",
                kind: ITEM_TYPE_INVITE_CODE,
                cost: 500,
                duration_days: 0,
                ip_delta: 0,
                valid_days: 7,
                per_user_limit: 0,
                badge: "邀新返利",
                features_json: r#"["生成专属注册链接","好友首次现金付费返 10% 等值积分"]"#,
                sort_order: 60,
            },
        ];
        let now = Utc::now().to_rfc3339();
        let mut inserted = 0usize;
        for item in &defaults {
            let res = sqlx::query(
                r#"INSERT OR IGNORE INTO points_shop_items
                   (id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id,
                    valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order,
                    created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, '', ?, 0, 0, ?, ?, ?, 1, ?, ?, ?)"#,
            )
            .bind(item.id)
            .bind(item.name)
            .bind(item.desc)
            .bind(item.kind)
            .bind(item.cost)
            .bind(item.duration_days)
            .bind(item.ip_delta)
            .bind(item.valid_days)
            .bind(item.per_user_limit)
            .bind(item.badge)
            .bind(item.features_json)
            .bind(item.sort_order)
            .bind(&now)
            .bind(&now)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if res.rows_affected() > 0 {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    pub async fn redeem_shop_item(&self, emby_user_id: &str, item_id: &str) -> Result<i64> {
        let (_order, balance) = self.redeem_shop_item_by_id(emby_user_id, item_id).await?;
        Ok(balance)
    }

    /// Atomically redeem a points shop item inside a single SQLite transaction:
    /// - Checks active ban status (non-grace bans blocked; grace bans only allow renew/unban_pack).
    /// - Blocks permanent (`never_expires`) users from redeeming renewal days.
    /// - Supports temporary perks (`ip_boost_temp`, `group_trial`) with `status='active'`,
    ///   `expires_at`, and `revert_payload_json` for automatic expiration by `GraceWorker`.
    pub async fn redeem_shop_item_by_id(
        &self,
        emby_user_id: &str,
        item_id: &str,
    ) -> Result<(PointsRedeemOrderRow, i64)> {
        let emby_user_id = emby_user_id.trim();
        if emby_user_id.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }
        let eco_cfg = self.get_economy_settings().await?;
        if !eco_cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }

        let now = Utc::now();
        let now_iso = now.to_rfc3339();

        let pre_item: PointsShopItemRow = sqlx::query_as(
            "SELECT id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id, valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order, created_at, updated_at FROM points_shop_items WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(item_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?
        .ok_or_else(|| HexError::NotFound(format!("shop item not found: {item_id}")))?;

        if pre_item.cost_granules < 0 {
            return Err(HexError::InvalidInput("invalid item cost_granules".into()));
        }

        // Unban pack delegates to the atomic 3-phase flow so Emby failures
        // atomically refund deducted points, release stock, and keep the active ban intact (D5-P1-7).
        if pre_item.item_type == ITEM_TYPE_UNBAN_PACK {
            return self
                .redeem_unban_pack(emby_user_id, &pre_item, &eco_cfg)
                .await;
        }

        // D5-P1-1: Serialize renewal redemptions per user with the same lock used by
        // `redeem_unban_pack` / `self_unban` so grace-banned renewals use an atomic 3-phase
        // reservation + external Emby re-enable + finalize/rollback flow (never pre-enabling
        // Emby locklessly before `BEGIN IMMEDIATE`).
        let pre_is_renew = matches!(pre_item.item_type.as_str(), "renew" | ITEM_TYPE_RENEW_DAYS);
        let _renew_lock_arc = pre_is_renew.then(|| self.user_unban_lock(emby_user_id.trim()));
        let _renew_guard = match _renew_lock_arc.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };

        let host_user_snapshot = if let Some(host) = self.host_users() {
            Some(host.get_user(emby_user_id).await?)
        } else {
            None
        };

        let mut tx = self.store.begin_immediate().await?;

        let item: PointsShopItemRow = sqlx::query_as(
            "SELECT id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id, valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order, created_at, updated_at FROM points_shop_items WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?
        .ok_or_else(|| HexError::NotFound(format!("shop item not found: {item_id}")))?;

        if item.cost_granules < 0 {
            return Err(HexError::InvalidInput("invalid item cost_granules".into()));
        }

        // Check active ban status
        let is_renew = matches!(item.item_type.as_str(), "renew" | ITEM_TYPE_RENEW_DAYS);
        let active_ban: Option<String> = if let Some(ref maybe_user) = host_user_snapshot {
            maybe_user
                .as_ref()
                .filter(|u| u.is_disabled)
                .map(|u| u.disabled_reason.clone())
        } else {
            sqlx::query_scalar(
                "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
        };

        let has_grace_ban = if let Some(ref reason) = active_ban {
            if reason.trim() != BAN_REASON_EXPIRED_GRACE {
                return Err(HexError::InvalidInput(
                    "账号当前处于封禁状态，暂不可兑换商城商品".into(),
                ));
            }
            if !is_renew {
                return Err(HexError::InvalidInput(
                    "到期封禁账号仅可兑换续费或自助解封包".into(),
                ));
            }
            true
        } else {
            false
        };

        let acct_row: Option<(String, i64, Option<String>, bool, i64, bool)> = sqlx::query_as(
            "SELECT emby_user_name, granules, expires_at, never_expires, ip_threshold, enabled FROM emby_user_accounts WHERE emby_user_id = ?",
        )
        .bind(emby_user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let (
            emby_user_name,
            bal_before,
            current_expires_at,
            never_expires,
            current_ip_threshold,
            local_enabled,
        ) = acct_row.ok_or_else(|| HexError::InvalidInput("insufficient granules".into()))?;
        let account_enabled = if let Some(ref maybe_user) = host_user_snapshot {
            maybe_user.as_ref().map(|u| !u.is_disabled).unwrap_or(false)
        } else {
            local_enabled
        };

        if is_renew && !has_grace_ban && !account_enabled {
            return Err(HexError::InvalidInput(
                "账号当前处于停用状态，暂不可兑换续费天数，请联系管理员".into(),
            ));
        }

        if is_renew && never_expires {
            return Err(HexError::InvalidInput(
                "您的账号已是永久有效，无需兑换续费天数".into(),
            ));
        }

        // Exhaustively validate shop item_type and parameters BEFORE stock or points mutation
        // so misconfigured or unknown item types never silently consume stock/granules.
        match item.item_type.as_str() {
            "renew" | ITEM_TYPE_RENEW_DAYS => {
                if item.duration_days <= 0 {
                    return Err(HexError::InvalidInput(
                        "续费商品的有效天数必须大于 0".into(),
                    ));
                }
            }
            ITEM_TYPE_IP_BOOST_TEMP => {
                if item.ip_delta <= 0 || item.duration_days <= 0 {
                    return Err(HexError::InvalidInput(
                        "临时并发提升商品的额度与有效天数必须大于 0".into(),
                    ));
                }
            }
            "ip_boost" | ITEM_TYPE_IP_BOOST_PERM => {
                if item.ip_delta <= 0 {
                    return Err(HexError::InvalidInput(
                        "永久并发提升商品的额度必须大于 0".into(),
                    ));
                }
            }
            ITEM_TYPE_GROUP_TRIAL => {
                let gid = item.group_id.trim();
                if gid.is_empty() || item.duration_days <= 0 {
                    return Err(HexError::InvalidInput("分组或体验天数未配置".into()));
                }
                let group_exists: Option<(i64,)> =
                    sqlx::query_as("SELECT 1 FROM emby_user_groups WHERE id = ? LIMIT 1")
                        .bind(gid)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                if group_exists.is_none() {
                    return Err(HexError::InvalidInput("目标用户分组不存在".into()));
                }
            }
            "invite" | ITEM_TYPE_INVITE_CODE => {}
            other => {
                return Err(HexError::InvalidInput(format!(
                    "不支持的积分商品类型: {other}"
                )));
            }
        }

        if item.per_user_limit > 0 {
            let (used_count,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM points_redeem_orders WHERE emby_user_id = ? AND item_id = ? AND status IN ('done', 'active', 'reverted', 'pending')",
            )
            .bind(emby_user_id)
            .bind(&item.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if used_count >= item.per_user_limit {
                return Err(HexError::InvalidInput(
                    "per-user redemption limit reached".into(),
                ));
            }
        }

        // Atomic conditional stock update prevents concurrent oversell
        let stock_res = sqlx::query(
            "UPDATE points_shop_items SET sold = sold + 1, updated_at = ? WHERE id = ? AND deleted_at IS NULL AND enabled = 1 AND (stock <= 0 OR sold < stock)",
        )
        .bind(&now_iso)
        .bind(&item.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if stock_res.rows_affected() == 0 {
            return Err(HexError::InvalidInput("shop item out of stock".into()));
        }

        let order_id = format!("rdm_{}", Uuid::now_v7().simple());
        let balance = if item.cost_granules > 0 {
            let (bal, _, _) = adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: emby_user_id.to_owned(),
                    emby_user_name: emby_user_name.clone(),
                    delta: -item.cost_granules,
                    tx_type: TX_TYPE_SHOP_REDEEM.into(),
                    related_type: "points_shop_item".into(),
                    related_id: item.id.clone(),
                    related_order_id: order_id.clone(),
                    idempotency_key: format!("redeem:{order_id}"),
                    note: format!("兑换商品 {}", item.name),
                    operator: emby_user_id.to_owned(),
                    allow_clamp_to_zero: false,
                },
                &now_iso,
            )
            .await?;
            bal
        } else {
            bal_before
        };

        // D5-P1-1: Three-phase atomic reservation + external Emby enable + finalize/rollback
        // when `renew_days` auto-unbans an `expired_grace_exhausted` account.
        if is_renew && has_grace_ban {
            // Phase 1: Insert pending order (ban stays active, expires_at not yet extended) and commit.
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(&order_id)
            .bind(emby_user_id)
            .bind(&emby_user_name)
            .bind(&item.id)
            .bind(&item.name)
            .bind(&item.item_type)
            .bind(item.cost_granules)
            .bind(REDEEM_STATUS_PENDING)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

            // Phase 2: Re-enable user on Lux host or Emby outside DB transaction.
            if let Some(host) = self.host_users() {
                match host
                    .clear_user_disabled_if_reason(emby_user_id, BAN_REASON_EXPIRED_GRACE)
                    .await
                {
                    Ok(HostClearDisabledOutcome::Cleared) => {}
                    Ok(_) => {
                        let rb_note = "账号封禁状态已变更，原路退回续费积分";
                        self.rollback_renew_unban_reservation(
                            &order_id,
                            &item.id,
                            emby_user_id,
                            &emby_user_name,
                            item.cost_granules,
                            rb_note,
                        )
                        .await;
                        return Err(HexError::InvalidInput(
                            "账号封禁状态已变更，仅到期宽限封禁支持续费自动解封，积分已退回".into(),
                        ));
                    }
                    Err(e) => {
                        let err_msg = format!("恢复 Lux 账号失败，积分已退回: {e}");
                        self.rollback_renew_unban_reservation(
                            &order_id,
                            &item.id,
                            emby_user_id,
                            &emby_user_name,
                            item.cost_granules,
                            &err_msg,
                        )
                        .await;
                        return Err(HexError::Other(err_msg));
                    }
                }
            } else {
                let enable_res = match self
                    .enable_remote_user_with_retry(emby_user_id, "economy_renew_unban")
                    .await
                {
                    Some(Ok(())) => Ok(()),
                    Some(Err(e)) => Err(format!("恢复 Emby 账号失败，积分已退回: {e}")),
                    None => Err("恢复 Emby 账号失败：未配置 Emby 客户端，积分已退回".to_owned()),
                };
                if let Err(err_msg) = enable_res {
                    self.rollback_renew_unban_reservation(
                        &order_id,
                        &item.id,
                        emby_user_id,
                        &emby_user_name,
                        item.cost_granules,
                        &err_msg,
                    )
                    .await;
                    return Err(HexError::Other(err_msg));
                }
            }

            // Phase 3: Atomically verify & clear grace ban (standalone) BEFORE enabling local
            // account, extend expiry, reset grace days, and mark order done.
            let done_now = Utc::now();
            let done_iso = done_now.to_rfc3339();
            let days = item.duration_days.max(1);
            let mut done_tx = match self.store.begin_immediate().await {
                Ok(tx) => tx,
                Err(e) => {
                    tracing::error!(
                        order_id = %order_id,
                        emby_user_id = %emby_user_id,
                        error = %e,
                        "renew_days Phase 3 failed to begin immediate transaction"
                    );
                    return Err(e);
                }
            };

            if self.host_users().is_none() {
                let ban_cleared = match sqlx::query(
                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
                )
                .bind(&done_iso)
                .bind(&done_iso)
                .bind(emby_user_id)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .execute(&mut *done_tx)
                .await
                {
                    Ok(res) => res,
                    Err(e) => {
                        tracing::error!(
                            order_id = %order_id,
                            emby_user_id = %emby_user_id,
                            error = %e,
                            "renew_days Phase 3 failed to clear expired_grace_exhausted ban state"
                        );
                        return Err(HexError::Other(e.to_string()));
                    }
                };
                if ban_cleared.rows_affected() == 0 {
                    let active_other_ban: Option<String> = sqlx::query_scalar(
                        "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                    )
                    .bind(emby_user_id)
                    .fetch_optional(&mut *done_tx)
                    .await
                    .unwrap_or(None);
                    drop(done_tx);

                    tracing::warn!(
                        order_id = %order_id,
                        emby_user_id = %emby_user_id,
                        active_ban_reason = ?active_other_ban,
                        "renew_days Phase 3 aborted: grace ban state changed concurrently; rolling back reservation"
                    );
                    if let Some(ref other_reason) = active_other_ban
                        && let Some(Err(e)) = self
                            .set_remote_user_disabled(
                                emby_user_id,
                                true,
                                "concurrent_non_grace_ban_renew_days",
                            )
                            .await
                    {
                        tracing::warn!(
                            order_id = %order_id,
                            emby_user_id = %emby_user_id,
                            active_ban_reason = %other_reason,
                            error = %e,
                            "renew_days Phase 3 failed to re-disable user after concurrent non-grace ban change"
                        );
                    }
                    let rb_note = "账号封禁状态已变更，原路退回续费积分";
                    self.rollback_renew_unban_reservation(
                        &order_id,
                        &item.id,
                        emby_user_id,
                        &emby_user_name,
                        item.cost_granules,
                        rb_note,
                    )
                    .await;
                    return Err(HexError::InvalidInput(
                        "账号封禁状态已变更，仅到期宽限封禁支持续费自动解封，积分已退回".into(),
                    ));
                }
            }

            let fresh_exp: Option<String> = match sqlx::query_scalar(
                "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *done_tx)
            .await
            {
                Ok(v) => v.flatten(),
                Err(e) => {
                    tracing::error!(
                        order_id = %order_id,
                        emby_user_id = %emby_user_id,
                        error = %e,
                        "renew_days Phase 3 failed to read current expires_at"
                    );
                    return Err(HexError::Other(e.to_string()));
                }
            };
            let base = fresh_exp
                .as_deref()
                .and_then(hexgate_db::parse_emby_account_expiry_end)
                .filter(|dt| *dt > done_now)
                .unwrap_or(done_now);
            let new_exp = (base + ChronoDuration::days(days)).to_rfc3339();

            if let Err(e) = sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(&new_exp)
            .bind(&done_iso)
            .bind(emby_user_id)
            .execute(&mut *done_tx)
            .await
            {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %emby_user_id,
                    error = %e,
                    "renew_days Phase 3 failed to update emby_user_accounts"
                );
                return Err(HexError::Other(e.to_string()));
            }

            if !item.group_id.trim().is_empty()
                && let Err(e) = sqlx::query(
                    "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                )
                .bind(item.group_id.trim())
                .bind(emby_user_id)
                .bind(&done_iso)
                .execute(&mut *done_tx)
                .await
            {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %emby_user_id,
                    group_id = %item.group_id.trim(),
                    error = %e,
                    "renew_days Phase 3 failed to add user to item group"
                );
                return Err(HexError::Other(e.to_string()));
            }

            let result_summary = format!("已续期 +{days} 天至 {new_exp}");
            let result_json =
                json!({ "days": days, "expires_at": new_exp, "auto_unbanned": true }).to_string();

            if let Err(e) = sqlx::query(
                "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
            )
            .bind(REDEEM_STATUS_DONE)
            .bind(&result_summary)
            .bind(&result_json)
            .bind(&done_iso)
            .bind(&order_id)
            .bind(REDEEM_STATUS_PENDING)
            .execute(&mut *done_tx)
            .await
            {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %emby_user_id,
                    error = %e,
                    "renew_days Phase 3 failed to finalize pending redeem order"
                );
                return Err(HexError::Other(e.to_string()));
            }

            if let Err(e) = done_tx.commit().await {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %emby_user_id,
                    error = %e,
                    "renew_days Phase 3 failed to commit transaction"
                );
                return Err(HexError::Other(e.to_string()));
            }

            return Ok((
                PointsRedeemOrderRow {
                    id: order_id,
                    emby_user_id: emby_user_id.to_owned(),
                    emby_user_name,
                    item_id: item.id,
                    item_name: item.name,
                    item_type: item.item_type,
                    cost_granules: item.cost_granules,
                    status: REDEEM_STATUS_DONE.to_owned(),
                    result_summary,
                    created_at: done_iso,
                },
                balance,
            ));
        }

        let mut order_status = REDEEM_STATUS_DONE.to_owned();
        let mut order_expires_at: Option<String> = None;
        let mut revert_payload_json = String::new();

        let (result_summary, result_json) = match item.item_type.as_str() {
            "renew" | ITEM_TYPE_RENEW_DAYS => {
                let days = item.duration_days.max(1);
                let base = current_expires_at
                    .as_deref()
                    .and_then(hexgate_db::parse_emby_account_expiry_end)
                    .filter(|dt| *dt > now)
                    .unwrap_or(now);
                let new_exp = (base + ChronoDuration::days(days)).to_rfc3339();
                if self.host_users().is_some() {
                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&new_exp)
                    .bind(&now_iso)
                    .bind(emby_user_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                } else {
                    sqlx::query(
                        "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ? AND enabled = 1",
                    )
                    .bind(&new_exp)
                    .bind(&now_iso)
                    .bind(emby_user_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }
                if !item.group_id.trim().is_empty() {
                    sqlx::query(
                        "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                    )
                    .bind(&item.group_id)
                    .bind(emby_user_id)
                    .bind(&now_iso)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }
                (
                    format!("已续期 +{days} 天至 {new_exp}"),
                    json!({ "days": days, "expires_at": new_exp, "auto_unbanned": false })
                        .to_string(),
                )
            }
            ITEM_TYPE_IP_BOOST_TEMP => {
                let delta = item.ip_delta.max(1);
                let duration_days = item.duration_days.max(1);
                let new_threshold = current_ip_threshold + delta;
                sqlx::query(
                    "UPDATE emby_user_accounts SET ip_threshold = ?, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(new_threshold)
                .bind(&now_iso)
                .bind(emby_user_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let exp = (now + ChronoDuration::days(duration_days)).to_rfc3339();
                order_status = REDEEM_STATUS_ACTIVE.into();
                order_expires_at = Some(exp.clone());
                revert_payload_json = json!({ "ip_delta": delta }).to_string();
                (
                    format!(
                        "并发IP额度 +{delta}（当前 {new_threshold}，{duration_days}天自动回退）"
                    ),
                    json!({ "ip_delta": delta, "ip_threshold": new_threshold, "expires_at": exp })
                        .to_string(),
                )
            }
            "ip_boost" | ITEM_TYPE_IP_BOOST_PERM => {
                let delta = item.ip_delta.max(1);
                let new_threshold = current_ip_threshold + delta;
                sqlx::query(
                    "UPDATE emby_user_accounts SET ip_threshold = ?, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(new_threshold)
                .bind(&now_iso)
                .bind(emby_user_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                (
                    format!("并发IP额度 +{delta}（当前 {new_threshold}）"),
                    json!({ "ip_delta": delta, "ip_threshold": new_threshold }).to_string(),
                )
            }
            ITEM_TYPE_GROUP_TRIAL => {
                let gid = item.group_id.trim();
                let duration_days = item.duration_days.max(1);
                let already_member: bool = if !gid.is_empty() {
                    let exists: Option<(i64,)> = sqlx::query_as(
                        "SELECT 1 FROM emby_user_group_members WHERE group_id = ? AND user_id = ? LIMIT 1",
                    )
                    .bind(gid)
                    .bind(emby_user_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                    if exists.is_none() {
                        sqlx::query(
                            "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                        )
                        .bind(gid)
                        .bind(emby_user_id)
                        .bind(&now_iso)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                    }
                    exists.is_some()
                } else {
                    false
                };
                let exp = (now + ChronoDuration::days(duration_days)).to_rfc3339();
                order_status = REDEEM_STATUS_ACTIVE.into();
                order_expires_at = Some(exp.clone());
                revert_payload_json = json!({
                    "group_id": gid,
                    "already_member": already_member,
                })
                .to_string();
                (
                    format!("已加入体验分组 {gid}（{duration_days}天自动退出）"),
                    json!({ "group_id": gid, "duration_days": duration_days, "expires_at": exp })
                        .to_string(),
                )
            }
            "invite" | ITEM_TYPE_INVITE_CODE => {
                let raw_token = generate_invite_raw_token();
                let invite_code = format!(
                    "INV{}",
                    Uuid::now_v7().simple().to_string()[..10].to_ascii_uppercase()
                );
                let token_hash = hex::encode(Sha256::digest(raw_token.as_bytes()));
                let token_prefix: String = raw_token.chars().take(8).collect();
                let expire_hours = eco_cfg.invite_code_expire_hours.max(1);
                let invite_exp = (now + ChronoDuration::hours(expire_hours)).to_rfc3339();
                let valid_days = if item.valid_days > 0 {
                    item.valid_days
                } else {
                    eco_cfg.invite_code_account_days.max(1)
                };
                let invite_path = format!("/invite/{raw_token}");
                sqlx::query(
                    r#"INSERT INTO emby_invites
                       (code, token_hash, token_prefix, expires_at, max_uses, used_count,
                        group_id, account_valid_days, inviter_emby_user_id, cost_granules,
                        note, is_active, created_by, created_at, updated_at)
                       VALUES (?, ?, ?, ?, 1, 0, ?, ?, ?, ?, ?, 1, ?, ?, ?)"#,
                )
                .bind(&invite_code)
                .bind(&token_hash)
                .bind(&token_prefix)
                .bind(&invite_exp)
                .bind(&item.group_id)
                .bind(valid_days)
                .bind(emby_user_id)
                .bind(item.cost_granules)
                .bind(format!("积分兑换: {}", item.name))
                .bind(emby_user_id)
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                (
                    format!("邀请码: {invite_code}"),
                    json!({
                        "invite_code": invite_code,
                        "invite_token": raw_token,
                        "invite_path": invite_path,
                        "expires_at": invite_exp,
                        "account_valid_days": valid_days,
                    })
                    .to_string(),
                )
            }
            other => {
                return Err(HexError::InvalidInput(format!(
                    "不支持的积分商品类型: {other}"
                )));
            }
        };

        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&order_id)
        .bind(emby_user_id)
        .bind(&emby_user_name)
        .bind(&item.id)
        .bind(&item.name)
        .bind(&item.item_type)
        .bind(item.cost_granules)
        .bind(&order_status)
        .bind(&result_summary)
        .bind(&result_json)
        .bind(&order_expires_at)
        .bind(&revert_payload_json)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        let order = PointsRedeemOrderRow {
            id: order_id,
            emby_user_id: emby_user_id.to_owned(),
            emby_user_name,
            item_id: item.id,
            item_name: item.name,
            item_type: item.item_type,
            cost_granules: item.cost_granules,
            status: order_status,
            result_summary,
            created_at: now_iso,
        };
        Ok((order, balance))
    }

    #[allow(clippy::too_many_arguments)]
    async fn rollback_renew_unban_reservation(
        &self,
        order_id: &str,
        item_id: &str,
        uid: &str,
        user_name: &str,
        cost: i64,
        refund_note: &str,
    ) {
        let rb_iso = Utc::now().to_rfc3339();
        let mut rb_tx = match self.store.begin_immediate().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    error = %e,
                    "rollback_renew_unban_reservation failed to begin immediate transaction"
                );
                return;
            }
        };

        let fail_json = json!({
            "error": refund_note,
            "refunded": cost > 0,
        })
        .to_string();
        let order_cas = match sqlx::query(
            "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(REDEEM_STATUS_FAILED)
        .bind(refund_note)
        .bind(&fail_json)
        .bind(&rb_iso)
        .bind(order_id)
        .bind(REDEEM_STATUS_PENDING)
        .execute(&mut *rb_tx)
        .await
        {
            Ok(res) => res,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    error = %e,
                    "rollback_renew_unban_reservation failed to mark pending order failed"
                );
                return;
            }
        };
        if order_cas.rows_affected() == 0 {
            tracing::warn!(
                order_id = %order_id,
                emby_user_id = %uid,
                "rollback_renew_unban_reservation skipped: order is no longer pending"
            );
            return;
        }

        if cost > 0
            && let Err(e) = adjust_granules_tx(
                &mut rb_tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: user_name.to_owned(),
                    delta: cost,
                    tx_type: TX_TYPE_ADMIN_ADJUST.into(),
                    related_type: "shop_redeem_rollback".into(),
                    related_id: item_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("redeem_pending_refund:{order_id}"),
                    note: refund_note.to_owned(),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                },
                &rb_iso,
            )
            .await
        {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                cost_granules = cost,
                error = %e,
                "rollback_renew_unban_reservation failed to refund granules"
            );
            return;
        }

        if let Err(e) = sqlx::query(
            "UPDATE points_shop_items SET sold = MAX(sold - 1, 0), updated_at = ? WHERE id = ?",
        )
        .bind(&rb_iso)
        .bind(item_id)
        .execute(&mut *rb_tx)
        .await
        {
            tracing::error!(
                order_id = %order_id,
                item_id = %item_id,
                error = %e,
                "rollback_renew_unban_reservation failed to restore shop item stock"
            );
            return;
        }

        if let Err(e) = rb_tx.commit().await {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                error = %e,
                "rollback_renew_unban_reservation failed to commit rollback transaction"
            );
        }
    }

    /// Startup and periodic recovery for stale `'pending'` points redemption orders
    /// left behind by a mid-flight crash or Phase 3 DB error (D5-P1-1 / D5-P1-1b):
    /// - Scans `points_redeem_orders WHERE status = 'pending'` older than `stale_after_secs`
    ///   using Go/SQLite-compatible timestamp parsing.
    /// - Acquires the per-user lock and re-verifies `'pending'` status before acting.
    /// - Explicitly distinguishes Emby probe states (`Unconfigured`, `Enabled`, `Disabled`,
    ///   `NotFound`, `TransientError`). On `TransientError` (e.g. Emby 502/timeout/restarting),
    ///   defers recovery to the next pass without irreversible refund or state mutation.
    /// - If Emby confirms `IsDisabled == false` (`Enabled`) and local ban is still
    ///   exclusively `expired_grace_exhausted`, idempotently finalizes the order (`done`).
    /// - Otherwise, idempotently refunds points (`redeem_pending_refund:{order_id}`),
    ///   decrements `sold = MAX(sold - 1, 0)`, marks the order `'failed'`, and if remote Emby
    ///   was unexpectedly enabled while a local active ban exists, attempts to re-disable it.
    pub async fn recover_stale_pending_redeem_orders(
        &self,
        emby: Option<&EmbyHttpClient>,
        stale_after_secs: i64,
    ) -> Result<usize> {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum RemoteUserProbe {
            Unconfigured,
            Enabled,
            Disabled,
            NotFound,
            TransientError,
        }

        type PendingOrderRow = (String, String, String, String, String, i64, String, String);

        let now = Utc::now();
        let cutoff = now - ChronoDuration::seconds(stale_after_secs.max(0));
        let pending_rows: Vec<PendingOrderRow> = sqlx::query_as(
            r#"SELECT id, emby_user_id, emby_user_name, item_id, item_type, cost_granules, result_json, created_at
               FROM points_redeem_orders
               WHERE status = ?
               ORDER BY created_at ASC, id ASC
               LIMIT 200"#,
        )
        .bind(REDEEM_STATUS_PENDING)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if pending_rows.is_empty() {
            return Ok(0);
        }

        let host_users = self.host_users();
        let effective_emby = if host_users.is_none() {
            emby.cloned().or_else(|| self.emby_client())
        } else {
            None
        };
        let eco_cfg = self.get_economy_settings().await.unwrap_or_default();
        let mut recovered = 0usize;

        for (
            order_id,
            uid,
            uname,
            item_id,
            item_type,
            cost_granules,
            pending_result_json,
            created_at,
        ) in pending_rows
        {
            let Some(created_dt) = hexgate_db::parse_compat_timestamp(&created_at) else {
                tracing::warn!(
                    order_id = %order_id,
                    created_at = %created_at,
                    "recover_stale_pending_redeem_orders skipped row with unparseable created_at"
                );
                continue;
            };
            if created_dt > cutoff {
                continue;
            }

            let user_lock = self.user_unban_lock(uid.trim());
            let _user_guard = user_lock.lock().await;

            // Re-verify order is still pending under the per-user lock.
            let current_status: Option<String> =
                sqlx::query_scalar("SELECT status FROM points_redeem_orders WHERE id = ?")
                    .bind(&order_id)
                    .fetch_optional(self.store.pool())
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            if current_status.as_deref() != Some(REDEEM_STATUS_PENDING) {
                continue;
            }

            let (mut has_exclusive_grace_ban, mut has_non_grace_ban, remote_probe) = if let Some(
                ref host,
            ) =
                host_users
            {
                match host.get_user(&uid).await {
                    Ok(Some(user)) => {
                        if user.is_disabled {
                            let is_grace = user.disabled_reason.trim() == BAN_REASON_EXPIRED_GRACE;
                            (is_grace, !is_grace, RemoteUserProbe::Disabled)
                        } else {
                            (false, false, RemoteUserProbe::Enabled)
                        }
                    }
                    Ok(None) => (false, false, RemoteUserProbe::NotFound),
                    Err(e) => {
                        tracing::warn!(
                            order_id = %order_id,
                            emby_user_id = %uid,
                            error = %e,
                            "recover_stale_pending_redeem_orders hit transient host bridge error; deferring order recovery to next pass"
                        );
                        (false, false, RemoteUserProbe::TransientError)
                    }
                }
            } else {
                let active_ban_reasons: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(&uid)
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let exclusive_grace = !active_ban_reasons.is_empty()
                    && active_ban_reasons
                        .iter()
                        .all(|(r,)| r.trim() == BAN_REASON_EXPIRED_GRACE);
                let non_grace = active_ban_reasons
                    .iter()
                    .any(|(r,)| r.trim() != BAN_REASON_EXPIRED_GRACE);
                let probe = match effective_emby.as_ref() {
                    Some(client) => match client.get_user(&uid).await {
                        Ok(user) => {
                            if user.is_disabled {
                                RemoteUserProbe::Disabled
                            } else {
                                RemoteUserProbe::Enabled
                            }
                        }
                        Err(HexError::NotFound(_)) | Err(HexError::Upstream { code: 404, .. }) => {
                            RemoteUserProbe::NotFound
                        }
                        Err(e) => {
                            tracing::warn!(
                                order_id = %order_id,
                                emby_user_id = %uid,
                                error = %e,
                                "recover_stale_pending_redeem_orders hit transient Emby error; deferring order recovery to next pass"
                            );
                            RemoteUserProbe::TransientError
                        }
                    },
                    None => RemoteUserProbe::Unconfigured,
                };
                (exclusive_grace, non_grace, probe)
            };

            if remote_probe == RemoteUserProbe::TransientError {
                continue;
            }

            let is_renew = matches!(item_type.as_str(), "renew" | ITEM_TYPE_RENEW_DAYS);
            let is_self_unban = item_type == ITEM_TYPE_SELF_UNBAN;
            let is_unban_pack = item_type == ITEM_TYPE_UNBAN_PACK || is_self_unban;

            // Safe finalize path:
            // - In Lux single-source mode, Phase 2 already cleared Lux `users.is_disabled`, so
            //   `remote_probe == Enabled` means the unban already committed in Lux.
            // - In standalone mode, Emby confirms user is enabled AND local ban is still
            //   exclusively `expired_grace_exhausted`.
            let can_finalize = remote_probe == RemoteUserProbe::Enabled
                && (is_renew || is_unban_pack)
                && (host_users.is_some() || has_exclusive_grace_ban);
            if can_finalize {
                let (duration_days, group_id) = if is_self_unban {
                    let parsed_days =
                        serde_json::from_str::<serde_json::Value>(&pending_result_json)
                            .ok()
                            .and_then(|v| v.get("buffer_days").and_then(|d| d.as_i64()))
                            .unwrap_or(eco_cfg.unban_buffer_days);
                    (parsed_days.max(0), String::new())
                } else {
                    let shop_meta: Option<(i64, String)> = sqlx::query_as(
                        "SELECT duration_days, group_id FROM points_shop_items WHERE id = ?",
                    )
                    .bind(&item_id)
                    .fetch_optional(self.store.pool())
                    .await
                    .unwrap_or(None);
                    shop_meta.unwrap_or((0, String::new()))
                };
                let days = if is_self_unban {
                    duration_days.max(0)
                } else if is_unban_pack {
                    if duration_days > 0 {
                        duration_days
                    } else {
                        eco_cfg.unban_buffer_days.max(1)
                    }
                } else {
                    duration_days.max(1)
                };

                let fin_now = Utc::now();
                let fin_iso = fin_now.to_rfc3339();
                let mut fin_tx = self.store.begin_immediate().await?;
                let ban_cleared_ok = if host_users.is_some() {
                    true
                } else {
                    let ban_cleared = sqlx::query(
                        "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
                    )
                    .bind(&fin_iso)
                    .bind(&fin_iso)
                    .bind(&uid)
                    .bind(BAN_REASON_EXPIRED_GRACE)
                    .execute(&mut *fin_tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                    ban_cleared.rows_affected() > 0
                };

                if ban_cleared_ok {
                    let fresh_exp: Option<String> = sqlx::query_scalar(
                        "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?",
                    )
                    .bind(&uid)
                    .fetch_optional(&mut *fin_tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?
                    .flatten();
                    let base = fresh_exp
                        .as_deref()
                        .and_then(hexgate_db::parse_emby_account_expiry_end)
                        .filter(|dt| *dt > fin_now)
                        .unwrap_or(fin_now);
                    let new_exp = (base + ChronoDuration::days(days)).to_rfc3339();

                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&new_exp)
                    .bind(&fin_iso)
                    .bind(&uid)
                    .execute(&mut *fin_tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;

                    if is_renew && !group_id.trim().is_empty() {
                        sqlx::query(
                            "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                        )
                        .bind(group_id.trim())
                        .bind(&uid)
                        .bind(&fin_iso)
                        .execute(&mut *fin_tx)
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                    }

                    let (result_summary, result_json) = if is_unban_pack {
                        (
                            format!("已解除到期宽限封禁并赠送 {days} 天缓冲期（超时恢复收口）"),
                            json!({
                                "unbanned": true,
                                "buffer_days": days,
                                "new_expires_at": new_exp,
                                "emby_synced": true,
                                "recovered_from_pending": true,
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            format!("已续期 +{days} 天至 {new_exp}（超时恢复收口）"),
                            json!({
                                "days": days,
                                "expires_at": new_exp,
                                "auto_unbanned": true,
                                "recovered_from_pending": true,
                            })
                            .to_string(),
                        )
                    };

                    let cas = sqlx::query(
                        "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
                    )
                    .bind(REDEEM_STATUS_DONE)
                    .bind(&result_summary)
                    .bind(&result_json)
                    .bind(&fin_iso)
                    .bind(&order_id)
                    .bind(REDEEM_STATUS_PENDING)
                    .execute(&mut *fin_tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;

                    if cas.rows_affected() > 0 {
                        fin_tx
                            .commit()
                            .await
                            .map_err(|e| HexError::Other(e.to_string()))?;
                        tracing::info!(
                            order_id = %order_id,
                            emby_user_id = %uid,
                            item_type = %item_type,
                            "recovered stale pending redeem order via idempotent finalize"
                        );
                        recovered += 1;
                        continue;
                    }
                }
                // Drop transaction if ban state changed concurrently; fall through to unified refresh & rollback.
                drop(fin_tx);
            }

            // Consistency guard before rollback (standalone mode only; in Lux single-source mode
            // Lux `users` already holds the authoritative disabled state).
            if host_users.is_none()
                && remote_probe == RemoteUserProbe::Enabled
                && (has_non_grace_ban || has_exclusive_grace_ban)
            {
                let fresh_ban_reasons: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(&uid)
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                has_exclusive_grace_ban = !fresh_ban_reasons.is_empty()
                    && fresh_ban_reasons
                        .iter()
                        .all(|(r,)| r.trim() == BAN_REASON_EXPIRED_GRACE);
                has_non_grace_ban = fresh_ban_reasons
                    .iter()
                    .any(|(r,)| r.trim() != BAN_REASON_EXPIRED_GRACE);

                if has_non_grace_ban || has_exclusive_grace_ban {
                    let disable_res = if let Some(ref client) = effective_emby {
                        Some(client.set_user_disabled(&uid, true).await)
                    } else {
                        None
                    };
                    if let Some(Err(e)) = disable_res {
                        tracing::warn!(
                            order_id = %order_id,
                            emby_user_id = %uid,
                            has_non_grace_ban,
                            error = %e,
                            "recover_stale_pending_redeem_orders failed to re-disable user during rollback"
                        );
                        if has_non_grace_ban {
                            continue;
                        }
                    }
                }
            }

            // Idempotent compensating rollback: mark order failed, refund granules, release stock.
            let rb_iso = Utc::now().to_rfc3339();
            let recovery_reason = if has_non_grace_ban {
                "预留订单超时且账号处于非宽限封禁，已自动回滚并退回积分"
            } else {
                "预留订单超时未完成，已自动回滚并退回积分"
            };
            let fail_json = json!({
                "error": recovery_reason,
                "recovered_stale_pending": true,
                "refunded": cost_granules > 0,
            })
            .to_string();

            let mut rb_tx = self.store.begin_immediate().await?;
            let cas = sqlx::query(
                "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
            )
            .bind(REDEEM_STATUS_FAILED)
            .bind(recovery_reason)
            .bind(&fail_json)
            .bind(&rb_iso)
            .bind(&order_id)
            .bind(REDEEM_STATUS_PENDING)
            .execute(&mut *rb_tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            if cas.rows_affected() == 0 {
                continue;
            }

            if cost_granules > 0 {
                let resolved_name = if uname.trim().is_empty() {
                    uid.clone()
                } else {
                    uname.clone()
                };
                adjust_granules_tx(
                    &mut rb_tx,
                    &AdjustGranulesRequest {
                        emby_user_id: uid.clone(),
                        emby_user_name: resolved_name,
                        delta: cost_granules,
                        tx_type: TX_TYPE_ADMIN_ADJUST.into(),
                        related_type: "pending_redeem_recovery".into(),
                        related_id: item_id.clone(),
                        related_order_id: order_id.clone(),
                        idempotency_key: format!("redeem_pending_refund:{order_id}"),
                        note: recovery_reason.to_owned(),
                        operator: "system".into(),
                        allow_clamp_to_zero: false,
                    },
                    &rb_iso,
                )
                .await?;
            }

            if !is_self_unban && !item_id.trim().is_empty() {
                sqlx::query(
                    "UPDATE points_shop_items SET sold = MAX(sold - 1, 0), updated_at = ? WHERE id = ?",
                )
                .bind(&rb_iso)
                .bind(&item_id)
                .execute(&mut *rb_tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            }

            rb_tx
                .commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

            tracing::warn!(
                order_id = %order_id,
                emby_user_id = %uid,
                item_id = %item_id,
                cost_granules,
                reason = recovery_reason,
                "recovered stale pending redeem order via compensating rollback"
            );
            recovered += 1;
        }

        Ok(recovered)
    }

    /// Strict Go-parity `unban_pack` shop redemption (D5-P1-7):
    /// 1. Acquires per-user async lock and opens a SQLite `BEGIN IMMEDIATE` reservation tx that
    ///    atomically checks active grace ban, enforces `per_user_limit`, reserves `stock` via
    ///    conditional `UPDATE ... WHERE stock <= 0 OR sold < stock`, deducts `cost_granules`, and
    ///    inserts a `'pending'` order row.
    /// 2. Calls remote Emby `set_user_disabled(uid, false)` outside the DB transaction.
    /// 3. On Emby failure (or concurrent ban change), runs a CAS-guarded compensating immediate
    ///    tx that marks the `'pending'` order `'failed'`, refunds points idempotently, releases
    ///    reserved `sold`, re-disables Emby if a non-grace ban is active, and keeps the audit row.
    /// 4. On success, atomically clears the ban, extends `expires_at`, and marks order `'done'`.
    async fn redeem_unban_pack(
        &self,
        emby_user_id: &str,
        item: &PointsShopItemRow,
        eco_cfg: &EconomySettings,
    ) -> Result<(PointsRedeemOrderRow, i64)> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }

        let user_lock = self.user_unban_lock(uid);
        let _user_guard = user_lock.lock().await;

        let now_reserve = Utc::now().to_rfc3339();
        let op_id = format!("unban_{}", Uuid::now_v7().simple());
        let order_id = format!("rdm_{}", Uuid::now_v7().simple());

        let host_grace_user_name: Option<String> = if let Some(host) = self.host_users() {
            let user = host.get_user(uid).await?;
            match user {
                Some(u)
                    if u.is_disabled && u.disabled_reason.trim() == BAN_REASON_EXPIRED_GRACE =>
                {
                    Some(u.username)
                }
                _ => {
                    return Err(HexError::InvalidInput(
                        "self-unban is only permitted for accounts banned due to expired grace period"
                            .into(),
                    ));
                }
            }
        } else {
            None
        };

        // Phase 1: Atomic reservation transaction (ban check + per_user_limit + stock + points + pending order)
        let mut tx = self.store.begin_immediate().await?;

        let fresh_item: PointsShopItemRow = sqlx::query_as(
            "SELECT id, name, description, item_type, cost_granules, duration_days, ip_delta, group_id, valid_days, stock, sold, per_user_limit, badge, features_json, enabled, sort_order, created_at, updated_at FROM points_shop_items WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(&item.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?
        .ok_or_else(|| HexError::NotFound(format!("shop item not found: {}", item.id)))?;

        let ban_user_name = if let Some(name) = host_grace_user_name {
            name
        } else {
            let active_grace_ban: Option<(String,)> = sqlx::query_as(
                "SELECT emby_user_name FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 AND reason = ? LIMIT 1",
            )
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            let Some((ban_user_name,)) = active_grace_ban else {
                return Err(HexError::InvalidInput(
                    "self-unban is only permitted for accounts banned due to expired grace period"
                        .into(),
                ));
            };
            ban_user_name
        };

        if fresh_item.per_user_limit > 0 {
            let (used_count,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM points_redeem_orders WHERE emby_user_id = ? AND item_id = ? AND status IN ('done', 'active', 'reverted', 'pending')",
            )
            .bind(uid)
            .bind(&fresh_item.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if used_count >= fresh_item.per_user_limit {
                return Err(HexError::InvalidInput(
                    "per-user redemption limit reached".into(),
                ));
            }
        }

        let stock_res = sqlx::query(
            "UPDATE points_shop_items SET sold = sold + 1, updated_at = ? WHERE id = ? AND deleted_at IS NULL AND enabled = 1 AND (stock <= 0 OR sold < stock)",
        )
        .bind(&now_reserve)
        .bind(&fresh_item.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if stock_res.rows_affected() == 0 {
            return Err(HexError::InvalidInput("shop item out of stock".into()));
        }

        let acct_name: Option<String> = sqlx::query_scalar(
            "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
        )
        .bind(uid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let resolved_name = acct_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let b = ban_user_name.trim();
                (!b.is_empty()).then(|| b.to_owned())
            })
            .unwrap_or_else(|| uid.to_owned());

        let buffer_days = if fresh_item.duration_days > 0 {
            fresh_item.duration_days
        } else {
            eco_cfg.unban_buffer_days.max(1)
        };
        let cost = fresh_item.cost_granules.max(0);

        let balance_after = if cost > 0 {
            let (bal, _, _) = adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: resolved_name.clone(),
                    delta: -cost,
                    tx_type: TX_TYPE_SELF_UNBAN.into(),
                    related_type: "unban".into(),
                    related_id: op_id.clone(),
                    related_order_id: order_id.clone(),
                    idempotency_key: format!("self_unban:{op_id}"),
                    note: format!("积分解封到期封禁账号（赠送 {buffer_days} 天缓冲期）"),
                    operator: resolved_name.clone(),
                    allow_clamp_to_zero: false,
                },
                &now_reserve,
            )
            .await?;
            bal
        } else {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(granules, 0) FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .unwrap_or(0)
        };

        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', '', '{}', NULL, '', ?, ?)"#,
        )
        .bind(&order_id)
        .bind(uid)
        .bind(&resolved_name)
        .bind(&fresh_item.id)
        .bind(&fresh_item.name)
        .bind(&fresh_item.item_type)
        .bind(cost)
        .bind(&now_reserve)
        .bind(&now_reserve)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        // Phase 2: Re-enable user on Lux host or Emby outside DB transaction; compensate cleanly on failure.
        let mut emby_synced = false;
        if let Some(host) = self.host_users() {
            match host
                .clear_user_disabled_if_reason(uid, BAN_REASON_EXPIRED_GRACE)
                .await
            {
                Ok(HostClearDisabledOutcome::Cleared) => {
                    emby_synced = true;
                }
                Ok(_) => {
                    self.rollback_unban_pack_reservation(
                        &order_id,
                        &fresh_item.id,
                        uid,
                        &resolved_name,
                        cost,
                        &op_id,
                        "账号封禁状态已变更，原路退回解封积分",
                    )
                    .await;
                    return Err(HexError::InvalidInput(
                        "self-unban is only permitted for accounts banned due to expired grace period"
                            .into(),
                    ));
                }
                Err(e) => {
                    self.rollback_unban_pack_reservation(
                        &order_id,
                        &fresh_item.id,
                        uid,
                        &resolved_name,
                        cost,
                        &op_id,
                        "恢复账号失败，原路退回解封积分",
                    )
                    .await;
                    return Err(HexError::Other(format!(
                        "恢复 Lux 账号失败，积分已退回: {e}"
                    )));
                }
            }
        } else if let Some(res) = self
            .set_remote_user_disabled(uid, false, "economy_unban_pack")
            .await
        {
            if let Err(e) = res {
                self.rollback_unban_pack_reservation(
                    &order_id,
                    &fresh_item.id,
                    uid,
                    &resolved_name,
                    cost,
                    &op_id,
                    "恢复账号失败，原路退回解封积分",
                )
                .await;
                return Err(HexError::Other(format!(
                    "恢复 Emby 账号失败，积分已退回: {e}"
                )));
            }
            emby_synced = true;
        }

        // Phase 3: Atomically clear active grace ban (standalone), extend expiry, and finalize order as 'done'.
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let mut done_tx = self.store.begin_immediate().await?;
        if self.host_users().is_none() {
            let ban_cleared = sqlx::query(
                "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
            )
            .bind(&now_iso)
            .bind(&now_iso)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .execute(&mut *done_tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if ban_cleared.rows_affected() == 0 {
                let active_other_ban: Option<String> = sqlx::query_scalar(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                )
                .bind(uid)
                .fetch_optional(&mut *done_tx)
                .await
                .unwrap_or(None);
                drop(done_tx);

                tracing::warn!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    active_ban_reason = ?active_other_ban,
                    "redeem_unban_pack Phase 3 aborted: grace ban state changed concurrently; rolling back reservation"
                );
                if let Some(ref other_reason) = active_other_ban
                    && let Some(Err(e)) = self
                        .set_remote_user_disabled(uid, true, "concurrent_non_grace_ban_unban_pack")
                        .await
                {
                    tracing::warn!(
                        order_id = %order_id,
                        emby_user_id = %uid,
                        active_ban_reason = %other_reason,
                        error = %e,
                        "redeem_unban_pack Phase 3 failed to re-disable user after concurrent non-grace ban change"
                    );
                }
                self.rollback_unban_pack_reservation(
                    &order_id,
                    &fresh_item.id,
                    uid,
                    &resolved_name,
                    cost,
                    &op_id,
                    "账号封禁状态已变更，原路退回解封积分",
                )
                .await;
                return Err(HexError::InvalidInput(
                    "self-unban is only permitted for accounts banned due to expired grace period"
                        .into(),
                ));
            }
        }

        let current_exp: Option<String> =
            sqlx::query_scalar("SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?")
                .bind(uid)
                .fetch_optional(&mut *done_tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
                .flatten();
        let base = current_exp
            .as_deref()
            .and_then(hexgate_db::parse_emby_account_expiry_end)
            .filter(|dt| *dt > now)
            .unwrap_or(now);
        let new_exp = (base + ChronoDuration::days(buffer_days.max(0))).to_rfc3339();

        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&new_exp)
        .bind(&now_iso)
        .bind(uid)
        .execute(&mut *done_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let result_summary = format!("已解除到期宽限封禁并赠送 {buffer_days} 天缓冲期");
        let result_json = json!({
            "unbanned": true,
            "buffer_days": buffer_days,
            "new_expires_at": new_exp,
            "emby_synced": emby_synced,
        })
        .to_string();

        sqlx::query(
            "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = 'pending'",
        )
        .bind(REDEEM_STATUS_DONE)
        .bind(&result_summary)
        .bind(&result_json)
        .bind(&now_iso)
        .bind(&order_id)
        .execute(&mut *done_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        done_tx
            .commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        Ok((
            PointsRedeemOrderRow {
                id: order_id,
                emby_user_id: uid.to_owned(),
                emby_user_name: resolved_name,
                item_id: fresh_item.id,
                item_name: fresh_item.name,
                item_type: fresh_item.item_type,
                cost_granules: cost,
                status: REDEEM_STATUS_DONE.to_owned(),
                result_summary,
                created_at: now_iso,
            },
            balance_after,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn rollback_unban_pack_reservation(
        &self,
        order_id: &str,
        item_id: &str,
        uid: &str,
        user_name: &str,
        cost: i64,
        op_id: &str,
        refund_note: &str,
    ) {
        let rb_iso = Utc::now().to_rfc3339();
        let mut rb_tx = match self.store.begin_immediate().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    op_id = %op_id,
                    error = %e,
                    "rollback_unban_pack_reservation failed to begin immediate transaction"
                );
                return;
            }
        };

        let fail_json = json!({
            "error": refund_note,
            "op_id": op_id,
            "refunded": cost > 0,
        })
        .to_string();
        let order_cas = match sqlx::query(
            "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(REDEEM_STATUS_FAILED)
        .bind(refund_note)
        .bind(&fail_json)
        .bind(&rb_iso)
        .bind(order_id)
        .bind(REDEEM_STATUS_PENDING)
        .execute(&mut *rb_tx)
        .await
        {
            Ok(res) => res,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    op_id = %op_id,
                    error = %e,
                    "rollback_unban_pack_reservation failed to mark pending order failed"
                );
                return;
            }
        };
        if order_cas.rows_affected() == 0 {
            tracing::warn!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                "rollback_unban_pack_reservation skipped: order is no longer pending"
            );
            return;
        }

        if cost > 0
            && let Err(e) = adjust_granules_tx(
                &mut rb_tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: user_name.to_owned(),
                    delta: cost,
                    tx_type: TX_TYPE_ADMIN_ADJUST.into(),
                    related_type: "unban_rollback".into(),
                    related_id: op_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("redeem_pending_refund:{order_id}"),
                    note: refund_note.to_owned(),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                },
                &rb_iso,
            )
            .await
        {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                cost_granules = cost,
                error = %e,
                "rollback_unban_pack_reservation failed to refund granules"
            );
            return;
        }

        if let Err(e) = sqlx::query(
            "UPDATE points_shop_items SET sold = MAX(sold - 1, 0), updated_at = ? WHERE id = ?",
        )
        .bind(&rb_iso)
        .bind(item_id)
        .execute(&mut *rb_tx)
        .await
        {
            tracing::error!(
                order_id = %order_id,
                item_id = %item_id,
                op_id = %op_id,
                error = %e,
                "rollback_unban_pack_reservation failed to restore shop item stock"
            );
            return;
        }

        if let Err(e) = rb_tx.commit().await {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                error = %e,
                "rollback_unban_pack_reservation failed to commit rollback transaction"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Self-Unban with `unban_buffer_days` (default 3 days)
    // -------------------------------------------------------------------------

    pub async fn self_unban(&self, emby_user_id: &str, default_cost_granules: i64) -> Result<i64> {
        let cfg = self.get_economy_settings().await?;
        let configured_cost: Option<i64> = if self.has_economy_settings_v2().await {
            Some(cfg.unban_cost)
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT value FROM economy_settings WHERE key = 'unban_cost_granules'",
            )
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
        };
        let cost = configured_cost.unwrap_or(default_cost_granules).max(0);
        let res = self
            .self_unban_with_params(emby_user_id, "", cost, cfg.unban_buffer_days)
            .await?;
        Ok(res.balance_after)
    }

    pub async fn self_unban_detailed(
        &self,
        emby_user_id: &str,
        user_name: &str,
    ) -> Result<SelfUnbanResult> {
        let cfg = self.get_economy_settings().await?;
        if !cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }
        self.self_unban_with_params(
            emby_user_id,
            user_name,
            cfg.unban_cost,
            cfg.unban_buffer_days,
        )
        .await
    }

    async fn self_unban_with_params(
        &self,
        emby_user_id: &str,
        user_name: &str,
        cost: i64,
        buffer_days: i64,
    ) -> Result<SelfUnbanResult> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }

        // D5-P1-7 / D5-P2-3: Per-user async lock + 3-phase `points_redeem_orders(status='pending')`
        // protocol matching `redeem_unban_pack` so mid-flight crashes or Phase 3 failures are
        // uniformly recovered by `recover_stale_pending_redeem_orders`.
        let user_lock = self.user_unban_lock(uid);
        let _user_guard = user_lock.lock().await;

        let now_reserve = Utc::now().to_rfc3339();
        let op_id = format!("unban_{}", Uuid::now_v7().simple());
        let order_id = format!("rdm_{}", Uuid::now_v7().simple());
        let effective_cost = cost.max(0);
        let effective_buffer_days = buffer_days.max(0);

        let host_grace_user_name: Option<String> = if let Some(host) = self.host_users() {
            let user = host.get_user(uid).await?;
            match user {
                Some(u)
                    if u.is_disabled && u.disabled_reason.trim() == BAN_REASON_EXPIRED_GRACE =>
                {
                    Some(u.username)
                }
                _ => {
                    return Err(HexError::InvalidInput(
                        "self-unban is only permitted for accounts banned due to expired grace period"
                            .into(),
                    ));
                }
            }
        } else {
            None
        };

        // Phase 1: Atomic reservation tx (verify exclusive grace ban, deduct points, insert 'pending' order)
        let mut reserve_tx = self.store.begin_immediate().await?;
        let ban_user_name = if let Some(name) = host_grace_user_name {
            name
        } else {
            let active_grace_ban: Option<(String,)> = sqlx::query_as(
                "SELECT emby_user_name FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 AND reason = ? LIMIT 1",
            )
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .fetch_optional(&mut *reserve_tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            let Some((ban_user_name,)) = active_grace_ban else {
                return Err(HexError::InvalidInput(
                    "self-unban is only permitted for accounts banned due to expired grace period"
                        .into(),
                ));
            };
            ban_user_name
        };

        let acct_name: Option<String> = sqlx::query_scalar(
            "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
        )
        .bind(uid)
        .fetch_optional(&mut *reserve_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let uname = if !user_name.trim().is_empty() {
            user_name.trim().to_owned()
        } else if let Some(n) = acct_name.filter(|s| !s.trim().is_empty()) {
            n
        } else if !ban_user_name.trim().is_empty() {
            ban_user_name
        } else {
            uid.to_owned()
        };

        let balance_after = if effective_cost > 0 {
            let (bal, _, _) = adjust_granules_tx(
                &mut reserve_tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: uname.clone(),
                    delta: -effective_cost,
                    tx_type: TX_TYPE_SELF_UNBAN.into(),
                    related_type: "unban".into(),
                    related_id: op_id.clone(),
                    related_order_id: order_id.clone(),
                    idempotency_key: format!("self_unban:{op_id}"),
                    note: format!("积分解封到期封禁账号（赠送 {effective_buffer_days} 天缓冲期）"),
                    operator: uname.clone(),
                    allow_clamp_to_zero: false,
                },
                &now_reserve,
            )
            .await?;
            bal
        } else {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(granules, 0) FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_optional(&mut *reserve_tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .unwrap_or(0)
        };

        let pending_meta = json!({
            "op_id": op_id,
            "buffer_days": effective_buffer_days,
        })
        .to_string();
        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, '', ?, NULL, '', ?, ?)"#,
        )
        .bind(&order_id)
        .bind(uid)
        .bind(&uname)
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind("自助积分解封")
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind(effective_cost)
        .bind(REDEEM_STATUS_PENDING)
        .bind(&pending_meta)
        .bind(&now_reserve)
        .bind(&now_reserve)
        .execute(&mut *reserve_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        reserve_tx
            .commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        // Phase 2: Re-enable user on Lux host or Emby outside DB transaction; CAS-guarded rollback on failure.
        let mut emby_synced = false;
        if let Some(host) = self.host_users() {
            match host
                .clear_user_disabled_if_reason(uid, BAN_REASON_EXPIRED_GRACE)
                .await
            {
                Ok(HostClearDisabledOutcome::Cleared) => {
                    emby_synced = true;
                }
                Ok(outcome) => {
                    let refund_note = match outcome {
                        HostClearDisabledOutcome::DifferentReason(_) => {
                            "账号封禁状态已变更，原路退回解封积分"
                        }
                        _ => "账号已解封，原路退回重复扣除的解封积分",
                    };
                    self.rollback_self_unban_reservation(
                        &order_id,
                        uid,
                        &uname,
                        effective_cost,
                        &op_id,
                        refund_note,
                    )
                    .await;
                    return Err(HexError::InvalidInput(
                        "self-unban is only permitted for accounts banned due to expired grace period"
                            .into(),
                    ));
                }
                Err(e) => {
                    self.rollback_self_unban_reservation(
                        &order_id,
                        uid,
                        &uname,
                        effective_cost,
                        &op_id,
                        "恢复账号失败，原路退回解封积分",
                    )
                    .await;
                    return Err(HexError::Other(format!(
                        "恢复 Lux 账号失败，积分已退回: {e}"
                    )));
                }
            }
        } else if let Some(res) = self
            .set_remote_user_disabled(uid, false, "economy_self_unban")
            .await
        {
            if let Err(e) = res {
                self.rollback_self_unban_reservation(
                    &order_id,
                    uid,
                    &uname,
                    effective_cost,
                    &op_id,
                    "恢复账号失败，原路退回解封积分",
                )
                .await;
                return Err(HexError::Other(format!(
                    "恢复 Emby 账号失败，积分已退回: {e}"
                )));
            }
            emby_synced = true;
        }

        // Phase 3: Atomically clear active grace ban (standalone), extend expiry, and finalize order as 'done'.
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;

        if self.host_users().is_none() {
            // Atomic conditional state transition protects even against separate EconomyService handles.
            let ban_cleared = sqlx::query(
                "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
            )
            .bind(&now_iso)
            .bind(&now_iso)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if ban_cleared.rows_affected() == 0 {
                let active_other_ban: Option<String> = sqlx::query_scalar(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                )
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
                .unwrap_or(None);
                drop(tx);

                tracing::warn!(
                    order_id = %order_id,
                    op_id = %op_id,
                    emby_user_id = %uid,
                    active_ban_reason = ?active_other_ban,
                    "self_unban_with_params Phase 3 aborted: grace ban state changed concurrently; rolling back reservation"
                );
                if let Some(ref other_reason) = active_other_ban
                    && let Some(Err(e)) = self
                        .set_remote_user_disabled(uid, true, "concurrent_non_grace_ban_self_unban")
                        .await
                {
                    tracing::warn!(
                        order_id = %order_id,
                        op_id = %op_id,
                        emby_user_id = %uid,
                        active_ban_reason = %other_reason,
                        error = %e,
                        "self_unban_with_params failed to re-disable user after concurrent non-grace ban change"
                    );
                }
                let refund_note = if active_other_ban.is_some() {
                    "账号封禁状态已变更，原路退回解封积分"
                } else {
                    "账号已解封，原路退回重复扣除的解封积分"
                };
                self.rollback_self_unban_reservation(
                    &order_id,
                    uid,
                    &uname,
                    effective_cost,
                    &op_id,
                    refund_note,
                )
                .await;
                return Err(HexError::InvalidInput(
                    "self-unban is only permitted for accounts banned due to expired grace period"
                        .into(),
                ));
            }
        }

        let current_exp: Option<String> =
            sqlx::query_scalar("SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?")
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
                .flatten();
        let base = current_exp
            .as_deref()
            .and_then(hexgate_db::parse_emby_account_expiry_end)
            .filter(|dt| *dt > now)
            .unwrap_or(now);
        let new_exp = (base + ChronoDuration::days(effective_buffer_days)).to_rfc3339();

        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&new_exp)
        .bind(&now_iso)
        .bind(uid)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let result_summary = format!("已解除到期宽限封禁并赠送 {effective_buffer_days} 天缓冲期");
        let result_json = json!({
            "unbanned": true,
            "buffer_days": effective_buffer_days,
            "new_expires_at": new_exp,
            "emby_synced": emby_synced,
            "op_id": op_id,
        })
        .to_string();

        sqlx::query(
            "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(REDEEM_STATUS_DONE)
        .bind(&result_summary)
        .bind(&result_json)
        .bind(&now_iso)
        .bind(&order_id)
        .bind(REDEEM_STATUS_PENDING)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        Ok(SelfUnbanResult {
            cost_granules: effective_cost,
            buffer_days: effective_buffer_days,
            new_expires_at: new_exp,
            balance_after,
            emby_synced,
        })
    }

    async fn rollback_self_unban_reservation(
        &self,
        order_id: &str,
        uid: &str,
        user_name: &str,
        cost: i64,
        op_id: &str,
        refund_note: &str,
    ) {
        let rb_iso = Utc::now().to_rfc3339();
        let mut rb_tx = match self.store.begin_immediate().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    op_id = %op_id,
                    error = %e,
                    "rollback_self_unban_reservation failed to begin immediate transaction"
                );
                return;
            }
        };

        let fail_json = json!({
            "error": refund_note,
            "op_id": op_id,
            "refunded": cost > 0,
        })
        .to_string();
        let order_cas = match sqlx::query(
            "UPDATE points_redeem_orders SET status = ?, result_summary = ?, result_json = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(REDEEM_STATUS_FAILED)
        .bind(refund_note)
        .bind(&fail_json)
        .bind(&rb_iso)
        .bind(order_id)
        .bind(REDEEM_STATUS_PENDING)
        .execute(&mut *rb_tx)
        .await
        {
            Ok(res) => res,
            Err(e) => {
                tracing::error!(
                    order_id = %order_id,
                    emby_user_id = %uid,
                    op_id = %op_id,
                    error = %e,
                    "rollback_self_unban_reservation failed to mark pending order failed"
                );
                return;
            }
        };
        if order_cas.rows_affected() == 0 {
            tracing::warn!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                "rollback_self_unban_reservation skipped: order is no longer pending"
            );
            return;
        }

        if cost > 0
            && let Err(e) = adjust_granules_tx(
                &mut rb_tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: user_name.to_owned(),
                    delta: cost,
                    tx_type: TX_TYPE_ADMIN_ADJUST.into(),
                    related_type: "unban_rollback".into(),
                    related_id: op_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("redeem_pending_refund:{order_id}"),
                    note: refund_note.to_owned(),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                },
                &rb_iso,
            )
            .await
        {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                cost_granules = cost,
                error = %e,
                "rollback_self_unban_reservation failed to refund granules"
            );
            return;
        }

        if let Err(e) = rb_tx.commit().await {
            tracing::error!(
                order_id = %order_id,
                emby_user_id = %uid,
                op_id = %op_id,
                error = %e,
                "rollback_self_unban_reservation failed to commit rollback transaction"
            );
        }
    }

    /// Compensating refund when external Emby policy sync fails after `self_unban`.
    pub async fn revert_self_unban(
        &self,
        emby_user_id: &str,
        default_cost_granules: i64,
    ) -> Result<i64> {
        let configured_cost: Option<i64> = if self.has_economy_settings_v2().await {
            self.get_economy_settings().await.ok().map(|s| s.unban_cost)
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT value FROM economy_settings WHERE key = 'unban_cost_granules'",
            )
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
        };
        let cost = configured_cost.unwrap_or(default_cost_granules).max(0);
        let now = Utc::now().to_rfc3339();
        let _ = sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 0, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&now)
        .bind(emby_user_id)
        .execute(self.store.pool())
        .await;
        if let Some(host) = self.host_users() {
            let _ = host
                .set_user_disabled_if_not_other_reason(
                    emby_user_id,
                    BAN_REASON_EXPIRED_GRACE,
                    "积分解封同步失败，恢复到期宽限封禁",
                )
                .await;
        } else {
            let _ = sqlx::query(
                "UPDATE emby_user_ban_states SET active = 1, cleared_at = NULL, updated_at = ? WHERE emby_user_id = ? AND reason = ?",
            )
            .bind(&now)
            .bind(emby_user_id)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .execute(self.store.pool())
            .await;
        }
        if cost > 0 {
            self.store
                .apply_wallet_delta(
                    emby_user_id,
                    cost,
                    TX_TYPE_ADMIN_ADJUST,
                    "Emby 解封同步失败退回积分",
                    "system",
                    &format!("unban-refund:{emby_user_id}:{}", Uuid::now_v7()),
                )
                .await
        } else {
            Ok(self
                .ensure_user_account(emby_user_id, emby_user_id)
                .await?
                .granules)
        }
    }

    pub async fn charge_for_user_invite(
        &self,
        emby_user_id: &str,
        default_cost_granules: i64,
    ) -> Result<(i64, i64)> {
        let is_banned = if let Some(host) = self.host_users() {
            host.get_user(emby_user_id)
                .await?
                .map(|u| u.is_disabled)
                .unwrap_or(false)
        } else {
            let active_ban: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(emby_user_id)
            .fetch_optional(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            active_ban.is_some()
        };
        if is_banned {
            return Err(HexError::InvalidInput(
                "banned accounts cannot generate invite codes".into(),
            ));
        }
        let configured_cost: Option<i64> = if self.has_economy_settings_v2().await {
            Some(self.get_economy_settings().await?.invite_code_cost)
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT value FROM economy_settings WHERE key = 'invite_code_cost'",
            )
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
        };
        let cost = configured_cost.unwrap_or(default_cost_granules).max(1);
        let balance = self
            .store
            .apply_wallet_delta(
                emby_user_id,
                -cost,
                TX_TYPE_SHOP_REDEEM,
                "兑换邀请码扣除积分",
                emby_user_id,
                &format!("invite-create:{emby_user_id}:{}", Uuid::now_v7()),
            )
            .await?;
        Ok((cost, balance))
    }

    /// Mint a personal invite atomically in a single transaction, charging `settings.invite_code_cost`
    /// and emitting `/invite/{rawToken}` matching Go `economy.CreatePersonalInvite`.
    pub async fn create_personal_invite(
        &self,
        emby_user_id: &str,
        emby_user_name: &str,
    ) -> Result<PersonalInviteResult> {
        let cfg = self.get_economy_settings().await?;
        if !cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }
        let uname = if emby_user_name.trim().is_empty() {
            uid
        } else {
            emby_user_name.trim()
        };

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let expire_hours = cfg.invite_code_expire_hours.max(1);
        let account_days = cfg.invite_code_account_days.max(1);
        let expires_at = (now + ChronoDuration::hours(expire_hours)).to_rfc3339();
        let raw_token = generate_invite_raw_token();
        let token_hash = hex::encode(Sha256::digest(raw_token.as_bytes()));
        let token_prefix: String = raw_token.chars().take(8).collect();
        let code = format!("inv_{}", &Uuid::now_v7().simple().to_string()[..12]);
        let invite_path = format!("/invite/{raw_token}");

        if let Some(host) = self.host_users()
            && host
                .get_user(uid)
                .await?
                .map(|u| u.is_disabled)
                .unwrap_or(false)
        {
            return Err(HexError::InvalidInput(
                "banned accounts cannot generate invite codes".into(),
            ));
        }

        let mut tx = self.store.begin_immediate().await?;
        if self.host_users().is_none() {
            let active_ban: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if active_ban.is_some() {
                return Err(HexError::InvalidInput(
                    "banned accounts cannot generate invite codes".into(),
                ));
            }
        }

        let balance_after = if cfg.invite_code_cost > 0 {
            let (bal, _, _) = adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: uname.to_owned(),
                    delta: -cfg.invite_code_cost,
                    tx_type: TX_TYPE_SHOP_REDEEM.into(),
                    related_type: "emby_invite".into(),
                    related_id: code.clone(),
                    related_order_id: String::new(),
                    idempotency_key: format!("invite_mint:{code}"),
                    note: format!("积分生成个人邀请码 {code}"),
                    operator: uname.to_owned(),
                    allow_clamp_to_zero: false,
                },
                &now_iso,
            )
            .await?;
            bal
        } else {
            sqlx::query_scalar::<_, i64>(
                "SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .unwrap_or(0)
        };

        sqlx::query(
            r#"INSERT INTO emby_invites
               (code, token_hash, token_prefix, expires_at, max_uses, used_count, group_id,
                library_scope, account_valid_days, inviter_emby_user_id, cost_granules,
                note, is_active, created_by, created_at, updated_at)
               VALUES (?, ?, ?, ?, 1, 0, '', 'all', ?, ?, ?, ?, 1, ?, ?, ?)"#,
        )
        .bind(&code)
        .bind(&token_hash)
        .bind(&token_prefix)
        .bind(&expires_at)
        .bind(account_days)
        .bind(uid)
        .bind(cfg.invite_code_cost)
        .bind(format!("用户 {uname} 个人中心生成"))
        .bind(uname)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        Ok(PersonalInviteResult {
            code,
            token: raw_token,
            invite_path,
            cost_granules: cfg.invite_code_cost,
            expires_at,
            account_valid_days: account_days,
            balance_after,
        })
    }

    /// List a user's personal invites with real per-invitee rebate totals and overall total rebate
    /// computed from `wallet_transactions(type='invite_rebate')`, matching Go `economy.ListUserInvites`.
    pub async fn list_user_invites(
        &self,
        emby_user_id: &str,
    ) -> Result<(Vec<UserInviteSummary>, i64)> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Ok((Vec::new(), 0));
        }

        #[derive(FromRow)]
        struct RawInvite {
            code: String,
            token_prefix: String,
            expires_at: String,
            max_uses: i64,
            used_count: i64,
            account_valid_days: i64,
            cost_granules: i64,
            invitee_emby_user_id: String,
            invitee_emby_user_name: String,
            is_active: bool,
            created_at: String,
            used_at: Option<String>,
        }

        let invites: Vec<RawInvite> = sqlx::query_as(
            r#"SELECT code, token_prefix, expires_at, max_uses, used_count,
                      account_valid_days, cost_granules, invitee_emby_user_id,
                      invitee_emby_user_name, is_active, created_at, used_at
               FROM emby_invites
               WHERE inviter_emby_user_id = ?
               ORDER BY created_at DESC
               LIMIT 100"#,
        )
        .bind(uid)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let rebate_rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT related_id, amount_granules FROM wallet_transactions WHERE emby_user_id = ? AND type = ?",
        )
        .bind(uid)
        .bind(TX_TYPE_INVITE_REBATE)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let mut rebate_by_invitee: HashMap<String, i64> = HashMap::new();
        let mut total_rebate: i64 = 0;
        for (related_id, amt) in rebate_rows {
            if !related_id.trim().is_empty() {
                *rebate_by_invitee.entry(related_id).or_insert(0) += amt;
            }
            total_rebate += amt;
        }

        let now = Utc::now();
        let out = invites
            .into_iter()
            .map(|inv| {
                let expired = !inv.expires_at.trim().is_empty()
                    && hexgate_db::is_timestamp_due(&inv.expires_at, now);
                let status = if inv.max_uses > 0 && inv.used_count >= inv.max_uses {
                    "used"
                } else if !inv.is_active {
                    "revoked"
                } else if expired {
                    "expired"
                } else {
                    "active"
                };
                let rebate = if inv.invitee_emby_user_id.trim().is_empty() {
                    0
                } else {
                    rebate_by_invitee
                        .get(inv.invitee_emby_user_id.trim())
                        .copied()
                        .unwrap_or(0)
                };
                UserInviteSummary {
                    code: inv.code,
                    token_prefix: inv.token_prefix,
                    status: status.to_owned(),
                    expires_at: inv.expires_at,
                    account_valid_days: inv.account_valid_days,
                    cost_granules: inv.cost_granules,
                    invitee_emby_user_id: inv.invitee_emby_user_id,
                    invitee_emby_user_name: inv.invitee_emby_user_name,
                    rebate_granules: rebate,
                    rebate_paid: rebate > 0,
                    created_at: inv.created_at,
                    used_at: inv.used_at,
                }
            })
            .collect();

        Ok((out, total_rebate))
    }

    // -------------------------------------------------------------------------
    // `/my` Portal PBKDF2 Fallback Authentication
    // -------------------------------------------------------------------------

    /// Store a PBKDF2-HMAC-SHA256 hash (`pbkdf2_sha256$100000$<salt>$<dk>`) for `/my` portal
    /// fallback authentication when Emby disables an account on grace expiry.
    pub async fn set_portal_password(&self, emby_user_id: &str, password: &str) -> Result<()> {
        let uid = emby_user_id.trim();
        if uid.is_empty() || password.is_empty() {
            return Err(HexError::InvalidInput(
                "emby_user_id and password are required".into(),
            ));
        }
        let hash = hash_portal_password(password);
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET portal_pass_hash = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&hash)
        .bind(&now)
        .bind(uid)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    /// Verify a `/my` portal login against local PBKDF2 `portal_pass_hash` fallback.
    ///
    /// **SECURITY REDLINE**: Strictly permits fallback login ONLY when the user has an active ban
    /// whose reason equals `BAN_REASON_EXPIRED_GRACE` (`"expired_grace_exhausted"`) and NO other
    /// active ban reason. Manually banned users, risk-banned users, and active users whose Emby
    /// password changed MUST NEVER authenticate via cached local PBKDF2 hash!
    pub async fn verify_portal_fallback_login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<PortalAuthResult>> {
        let uname = username.trim();
        if uname.is_empty() || password.is_empty() {
            return Ok(None);
        }
        let row: Option<(String, String, String, bool)> = sqlx::query_as(
            "SELECT emby_user_id, emby_user_name, portal_pass_hash, enabled FROM emby_user_accounts WHERE LOWER(TRIM(emby_user_name)) = LOWER(?) LIMIT 1",
        )
        .bind(uname)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let Some((uid, emby_name, pass_hash, enabled)) = row else {
            return Ok(None);
        };
        if pass_hash.trim().is_empty() {
            return Ok(None);
        }

        // Security redline: verify user is actively banned SOLELY due to `expired_grace_exhausted`.
        let (is_exclusively_grace_banned, resolved_enabled) = if let Some(host) = self.host_users()
        {
            match host.get_user(&uid).await? {
                Some(user) => (
                    user.is_disabled && user.disabled_reason.trim() == BAN_REASON_EXPIRED_GRACE,
                    !user.is_disabled,
                ),
                None => (false, false),
            }
        } else {
            let active_ban_reasons: Vec<(String,)> = sqlx::query_as(
                "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
            )
            .bind(&uid)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            let grace_only = !active_ban_reasons.is_empty()
                && active_ban_reasons
                    .iter()
                    .all(|(r,)| r.trim() == BAN_REASON_EXPIRED_GRACE);
            (grace_only, enabled)
        };
        if !is_exclusively_grace_banned {
            return Ok(None);
        }

        if !verify_portal_password(password, &pass_hash) {
            return Ok(None);
        }

        let now = Utc::now().to_rfc3339();
        let _ = sqlx::query(
            "UPDATE emby_user_accounts SET last_login_at = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(&uid)
        .execute(self.store.pool())
        .await;

        Ok(Some(PortalAuthResult {
            emby_user_id: uid,
            emby_user_name: emby_name,
            via_fallback: true,
            is_grace_banned: true,
            enabled: resolved_enabled,
        }))
    }

    /// Full `/my` portal login: tries Emby `AuthenticateByName` first (refreshing local PBKDF2 hash
    /// on success), and automatically falls back to local PBKDF2 verification when Emby rejects
    /// disabled/expired accounts so users can still enter `/my` to self-unban or renew.
    pub async fn authenticate_portal_user(
        &self,
        username: &str,
        password: &str,
    ) -> Result<PortalAuthResult> {
        let uname = username.trim();
        if uname.is_empty() || password.is_empty() {
            return Err(HexError::InvalidInput(
                "username and password are required".into(),
            ));
        }

        if let Some(client) = self.emby_client()
            && let Ok(auth) = client.authenticate_by_name(uname, password).await
        {
            let acct = self.ensure_user_account(&auth.id, &auth.name).await?;
            let _ = self.set_portal_password(&auth.id, password).await;
            let now = Utc::now().to_rfc3339();
            let _ = sqlx::query(
                "UPDATE emby_user_accounts SET last_login_at = ?, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(&now)
            .bind(&now)
            .bind(&auth.id)
            .execute(self.store.pool())
            .await;
            return Ok(PortalAuthResult {
                emby_user_id: auth.id,
                emby_user_name: auth.name,
                via_fallback: false,
                is_grace_banned: false,
                enabled: acct.enabled,
            });
        }

        if let Some(fallback) = self.verify_portal_fallback_login(uname, password).await? {
            return Ok(fallback);
        }

        Err(HexError::Auth("invalid emby username or password".into()))
    }

    // -------------------------------------------------------------------------
    // Payment Fulfillment & Refund Economy Hooks
    // -------------------------------------------------------------------------

    /// Triggered after cash order fulfillment:
    /// 1. Resets `grace_deducted_days = 0`, `grace_started_at = NULL`, and auto-unbans `expired_grace_exhausted`.
    /// 2. Credits cashback strictly on actual cash paid (`amount_cents`).
    /// 3. Credits inviter first-pay rebate (default 10%, idempotent per invitee, blocks self-invite).
    pub async fn on_order_fulfilled(
        &self,
        order_id: &str,
        emby_user_id: &str,
        emby_user_name: &str,
        amount_cents: i64,
    ) -> Result<OrderFulfilledPointsResult> {
        let mut res = OrderFulfilledPointsResult::default();
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Ok(res);
        }
        let now = Utc::now().to_rfc3339();

        let _ = sqlx::query(
            "UPDATE emby_user_accounts SET grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(&now)
        .bind(uid)
        .execute(self.store.pool())
        .await;

        if let Some(host) = self.host_users() {
            match host
                .clear_user_disabled_if_reason(uid, BAN_REASON_EXPIRED_GRACE)
                .await
            {
                Ok(HostClearDisabledOutcome::Cleared) => {
                    let _ = sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now)
                    .bind(uid)
                    .execute(self.store.pool())
                    .await;
                    res.auto_unbanned = true;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        order_id = %order_id,
                        emby_user_id = %uid,
                        error = %e,
                        "on_order_fulfilled failed to clear residual grace ban on Lux host; continuing cashback/invite settlement"
                    );
                }
            }
        } else {
            let grace_ban: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 AND reason = ? LIMIT 1",
            )
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten();
            if grace_ban.is_some() {
                // D5-P2-2: Normal payment fulfillment clears `expired_grace_exhausted` in the same tx
                // as expiry extension so this branch is skipped without a redundant Emby call. If a
                // residual grace ban still exists and Emby hiccups, log warning and keep the ban active
                // without blocking idempotent cashback and inviter first-pay rebate settlement.
                let emby_ok = match self
                    .enable_remote_user_with_retry(uid, "payment_order_fulfilled_residual_grace")
                    .await
                {
                    Some(Ok(())) | None => true,
                    Some(Err(e)) => {
                        tracing::warn!(
                            order_id = %order_id,
                            emby_user_id = %uid,
                            error = %e,
                            "on_order_fulfilled failed to re-enable user for residual grace ban; keeping ban active and continuing cashback/invite settlement"
                        );
                        false
                    }
                };
                if emby_ok {
                    let mut concurrent_non_grace_ban: Option<String> = None;
                    match self.store.begin_immediate().await {
                        Ok(mut unban_tx) => {
                            let cleared = sqlx::query(
                                "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
                            )
                            .bind(&now)
                            .bind(&now)
                            .bind(uid)
                            .bind(BAN_REASON_EXPIRED_GRACE)
                            .execute(&mut *unban_tx)
                            .await;
                            match cleared {
                                Ok(r) if r.rows_affected() > 0 => {
                                    let enable_res = sqlx::query(
                                        "UPDATE emby_user_accounts SET enabled = 1, updated_at = ? WHERE emby_user_id = ?",
                                    )
                                    .bind(&now)
                                    .bind(uid)
                                    .execute(&mut *unban_tx)
                                    .await;
                                    match enable_res {
                                        Ok(_) => match unban_tx.commit().await {
                                            Ok(()) => {
                                                res.auto_unbanned = true;
                                            }
                                            Err(e) => {
                                                tracing::warn!(
                                                    order_id = %order_id,
                                                    emby_user_id = %uid,
                                                    error = %e,
                                                    "on_order_fulfilled failed to commit residual grace unban transaction; continuing cashback/invite settlement"
                                                );
                                            }
                                        },
                                        Err(e) => {
                                            tracing::warn!(
                                                order_id = %order_id,
                                                emby_user_id = %uid,
                                                error = %e,
                                                "on_order_fulfilled failed to sync emby_user_accounts.enabled=1 for residual grace unban; continuing cashback/invite settlement"
                                            );
                                        }
                                    }
                                }
                                Ok(_) => {
                                    // D5-P2-1: If a concurrent non-grace ban (e.g. admin_manual /
                                    // risk_* / refund_revoked) replaced the grace ban during Emby I/O,
                                    // detect it inside the transaction and re-disable Emby immediately.
                                    let active_other: Option<String> = sqlx::query_scalar(
                                        "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 AND reason != ? LIMIT 1",
                                    )
                                    .bind(uid)
                                    .bind(BAN_REASON_EXPIRED_GRACE)
                                    .fetch_optional(&mut *unban_tx)
                                    .await
                                    .ok()
                                    .flatten();
                                    concurrent_non_grace_ban = active_other;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        order_id = %order_id,
                                        emby_user_id = %uid,
                                        error = %e,
                                        "on_order_fulfilled failed to clear residual grace ban state; continuing cashback/invite settlement"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                order_id = %order_id,
                                emby_user_id = %uid,
                                error = %e,
                                "on_order_fulfilled failed to begin immediate transaction for residual grace unban; continuing cashback/invite settlement"
                            );
                        }
                    }
                    if let Some(other_reason) = concurrent_non_grace_ban
                        && let Some(Err(e)) = self
                            .set_remote_user_disabled(
                                uid,
                                true,
                                "concurrent_non_grace_ban_order_fulfilled",
                            )
                            .await
                    {
                        tracing::warn!(
                            order_id = %order_id,
                            emby_user_id = %uid,
                            active_ban_reason = %other_reason,
                            error = %e,
                            "on_order_fulfilled failed to re-disable user after concurrent non-grace ban escalation"
                        );
                    }
                }
            }
        }

        let cfg = self.get_economy_settings().await?;
        if !cfg.enabled || amount_cents <= 0 {
            return Ok(res);
        }

        if cfg.cashback_rate_pct > 0 {
            let cashback = (i128::from(amount_cents)
                * i128::from(cfg.points_per_yuan)
                * i128::from(cfg.cashback_rate_pct))
                / 10_000;
            let cashback = cashback.min(i128::from(i64::MAX)) as i64;
            if cashback > 0
                && let Ok(mut tx) = self.store.begin_immediate().await
            {
                let cashback_req = AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: emby_user_name.to_owned(),
                    delta: cashback,
                    tx_type: TX_TYPE_CASHBACK.into(),
                    related_type: "payment_order".into(),
                    related_id: order_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("cashback:{order_id}"),
                    note: format!(
                        "订单 {order_id} 消费返积分（实付 ¥{:.2} × {}%）",
                        (amount_cents as f64) / 100.0,
                        cfg.cashback_rate_pct
                    ),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                };
                if let Ok((_, applied, eff)) =
                    adjust_granules_tx(&mut tx, &cashback_req, &now).await
                {
                    if eff > 0 {
                        let _ = sqlx::query(
                            "UPDATE payment_orders SET cashback_granules = ?, updated_at = ? WHERE order_id = ? AND cashback_granules = 0",
                        )
                        .bind(eff)
                        .bind(&now)
                        .bind(order_id)
                        .execute(&mut *tx)
                        .await;
                    }
                    if tx.commit().await.is_ok() && applied {
                        res.cashback_granules = eff;
                    }
                }
            }
        }

        if cfg.invite_first_pay_pct > 0 {
            let inviter_id: Option<String> = sqlx::query_scalar(
                "SELECT inviter_emby_user_id FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_optional(self.store.pool())
            .await
            .ok()
            .flatten();
            if let Some(inv_id) = inviter_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s != uid)
            {
                let rebate = (i128::from(amount_cents)
                    * i128::from(cfg.points_per_yuan)
                    * i128::from(cfg.invite_first_pay_pct))
                    / 10_000;
                let rebate = rebate.min(i128::from(i64::MAX)) as i64;
                if rebate > 0 {
                    let inviter_name: String = sqlx::query_scalar(
                        "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
                    )
                    .bind(&inv_id)
                    .fetch_optional(self.store.pool())
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| inv_id.clone());
                    if let Ok((_, applied, eff)) = self
                        .adjust_granules(&AdjustGranulesRequest {
                            emby_user_id: inv_id.clone(),
                            emby_user_name: inviter_name,
                            delta: rebate,
                            tx_type: TX_TYPE_INVITE_REBATE.into(),
                            related_type: "invite_first_pay".into(),
                            related_id: uid.to_owned(),
                            related_order_id: order_id.to_owned(),
                            idempotency_key: format!("invite_first_pay:{uid}"),
                            note: format!(
                                "邀请好友 {} 首次现金付费返利（实付 ¥{:.2} × {}%）",
                                emby_user_name,
                                (amount_cents as f64) / 100.0,
                                cfg.invite_first_pay_pct
                            ),
                            operator: "system".into(),
                            allow_clamp_to_zero: false,
                        })
                        .await
                        && applied
                    {
                        res.invite_rebate_granules = eff;
                        res.inviter_emby_user_id = inv_id;
                    }
                }
            }
        }

        Ok(res)
    }

    /// Triggered after order refund: returns proportional held discount points and claws back
    /// proportional cashback and inviter first-pay rebate (clamped to zero).
    /// Accumulates prior refund/clawback transactions for `ev.order_id` so multi-batch partial
    /// refunds culminating in a full refund settle the exact remaining balance (never > 100%).
    pub async fn on_order_refunded(&self, ev: &OrderRefundedPointsEvent) -> Result<()> {
        let uid = ev.emby_user_id.trim();
        if uid.is_empty() || ev.order_amount_cents <= 0 {
            return Ok(());
        }
        let order_id = ev.order_id.trim();
        let compute_capped_delta = |total: i64, already_applied: i64| -> i64 {
            let remaining = (total - already_applied.max(0)).max(0);
            if remaining == 0 {
                return 0;
            }
            if ev.full_refund || ev.refund_amount_cents >= ev.order_amount_cents {
                remaining
            } else if ev.refund_amount_cents > 0 {
                let proportional = ((i128::from(total) * i128::from(ev.refund_amount_cents))
                    / i128::from(ev.order_amount_cents))
                .min(i128::from(i64::MAX)) as i64;
                proportional.clamp(0, remaining)
            } else {
                0
            }
        };

        // 1. Return held discount points (atomic cumulative cap <= ev.points_used)
        if ev.points_used > 0 && ev.points_held {
            let mut tx = self.store.begin_immediate().await?;
            let already_refunded_pts: i64 = if !order_id.is_empty() {
                sqlx::query_scalar(
                    "SELECT COALESCE(SUM(CASE WHEN amount_granules > 0 THEN amount_granules ELSE 0 END), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = ?",
                )
                .bind(TX_TYPE_ORDER_POINTS_REFUND)
                .bind(order_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
            } else {
                0
            };
            let return_pts = compute_capped_delta(ev.points_used, already_refunded_pts);
            if return_pts > 0 {
                let now_iso = Utc::now().to_rfc3339();
                let req = AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: ev.emby_user_name.clone(),
                    delta: return_pts,
                    tx_type: TX_TYPE_ORDER_POINTS_REFUND.into(),
                    related_type: "payment_refund".into(),
                    related_id: ev.refund_id.clone(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("refund_pts:{}", ev.refund_id),
                    note: format!("订单 {} 退款退回抵扣积分", ev.order_id),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                };
                if adjust_granules_tx(&mut tx, &req, &now_iso).await.is_ok() {
                    tx.commit()
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                }
            } else {
                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            }
        }

        // 2. Claw back cashback (clamped to 0, atomic cumulative cap <= ev.cashback_granules)
        if ev.cashback_granules > 0 {
            let mut tx = self.store.begin_immediate().await?;
            let already_clawed_cashback: i64 = if !order_id.is_empty() {
                sqlx::query_scalar(
                    "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = ?",
                )
                .bind(TX_TYPE_CASHBACK_CLAWBACK)
                .bind(order_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
            } else {
                0
            };
            let clawback = compute_capped_delta(ev.cashback_granules, already_clawed_cashback);
            if clawback > 0 {
                let now_iso = Utc::now().to_rfc3339();
                let req = AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: ev.emby_user_name.clone(),
                    delta: -clawback,
                    tx_type: TX_TYPE_CASHBACK_CLAWBACK.into(),
                    related_type: "payment_refund".into(),
                    related_id: ev.refund_id.clone(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("clawback_cashback:{}", ev.refund_id),
                    note: format!("订单 {} 退款扣回消费返积分", ev.order_id),
                    operator: "system".into(),
                    allow_clamp_to_zero: true,
                };
                if adjust_granules_tx(&mut tx, &req, &now_iso).await.is_ok() {
                    tx.commit()
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                }
            } else {
                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            }
        }

        // 3. Claw back inviter first-pay rebate if this exact order triggered it
        //    (clamped to 0, atomic cumulative cap <= inv_amt)
        if !order_id.is_empty() {
            let mut tx = self.store.begin_immediate().await?;
            let inv_tx: Option<(String, String, i64)> = sqlx::query_as(
                "SELECT emby_user_id, emby_user_name, amount_granules FROM wallet_transactions WHERE type = ? AND related_order_id = ? LIMIT 1",
            )
            .bind(TX_TYPE_INVITE_REBATE)
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if let Some((inv_uid, inv_uname, inv_amt)) = inv_tx
                && inv_amt > 0
            {
                let already_clawed_invite: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = ?",
                )
                .bind(TX_TYPE_INVITE_REBATE_CLAWBACK)
                .bind(order_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let clawback = compute_capped_delta(inv_amt, already_clawed_invite);
                if clawback > 0 {
                    let now_iso = Utc::now().to_rfc3339();
                    let req = AdjustGranulesRequest {
                        emby_user_id: inv_uid,
                        emby_user_name: inv_uname,
                        delta: -clawback,
                        tx_type: TX_TYPE_INVITE_REBATE_CLAWBACK.into(),
                        related_type: "payment_refund".into(),
                        related_id: ev.refund_id.clone(),
                        related_order_id: order_id.to_owned(),
                        idempotency_key: format!("clawback_invite:{}", ev.refund_id),
                        note: format!("被邀好友订单 {} 退款扣回首单返利积分", ev.order_id),
                        operator: "system".into(),
                        allow_clamp_to_zero: true,
                    };
                    if adjust_granules_tx(&mut tx, &req, &now_iso).await.is_ok() {
                        tx.commit()
                            .await
                            .map_err(|e| HexError::Other(e.to_string()))?;
                    }
                } else {
                    tx.commit()
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                }
            } else {
                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Red-Packet Coupons (Case-Insensitive, 5% Fee, Ban Guard, Arbitrary Total)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_coupon(
        &self,
        code: &str,
        title: &str,
        creator_type: &str,
        creator_user_id: &str,
        per_claim_granules: i64,
        max_claims: i64,
        note: &str,
    ) -> Result<PointsCouponRow> {
        self.create_coupon_with_options(
            code,
            title,
            creator_type,
            creator_user_id,
            per_claim_granules,
            max_claims,
            "fixed",
            None,
            note,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_coupon_with_options(
        &self,
        code: &str,
        title: &str,
        creator_type: &str,
        creator_user_id: &str,
        per_claim_granules: i64,
        max_claims: i64,
        split_mode: &str,
        expires_in_hours: Option<i64>,
        note: &str,
    ) -> Result<PointsCouponRow> {
        if per_claim_granules <= 0 || max_claims <= 0 {
            return Err(HexError::InvalidInput(
                "per_claim_granules and max_claims must be positive".into(),
            ));
        }
        if max_claims > 1_000 {
            return Err(HexError::InvalidInput(
                "max_claims cannot exceed 1000".into(),
            ));
        }
        let split_mode_norm = match split_mode.trim().to_ascii_lowercase().as_str() {
            "" | "fixed" => "fixed",
            "random" | "lucky" => "random",
            other => {
                return Err(HexError::InvalidInput(format!(
                    "unsupported red-packet split_mode: {other}"
                )));
            }
        };
        let total = per_claim_granules
            .checked_mul(max_claims)
            .ok_or_else(|| HexError::InvalidInput("red-packet total overflows i64".into()))?;
        if total > 10_000_000 {
            return Err(HexError::InvalidInput(
                "red-packet total exceeds maximum allowed granules".into(),
            ));
        }
        if split_mode_norm == "random" && total < max_claims {
            return Err(HexError::InvalidInput(
                "random red-packet total must be at least max_claims".into(),
            ));
        }
        let code_norm = normalize_coupon_code(code);
        let has_v2 = self.has_economy_settings_v2().await;
        let fee = if creator_type == "user" && has_v2 {
            let cfg = self.get_economy_settings().await?;
            if !cfg.user_redpacket_enabled {
                return Err(HexError::InvalidInput("管理员未开启用户发红包功能".into()));
            }
            if cfg.user_redpacket_fee_pct > 0 {
                ((total as f64) * (cfg.user_redpacket_fee_pct as f64) / 100.0).ceil() as i64
            } else {
                0
            }
        } else {
            0
        };

        let (row, _) = self
            .insert_coupon_tx(
                &code_norm,
                title,
                creator_type,
                creator_user_id,
                creator_user_id,
                split_mode_norm,
                total,
                per_claim_granules,
                max_claims,
                fee,
                expires_in_hours,
                None,
                note,
            )
            .await?;
        Ok(row)
    }

    /// Go-parity user red packet creation: supports arbitrary `total_granules`, enforces
    /// `user_redpacket_enabled`, blocks banned accounts, charges `user_redpacket_fee_pct` (default 5%),
    /// and returns `(coupon, balance_after)`.
    pub async fn create_user_red_packet(
        &self,
        user_id: &str,
        user_name: &str,
        req: &CreateUserRedPacketRequest,
    ) -> Result<(PointsCouponRow, i64)> {
        let cfg = self.get_economy_settings().await?;
        if !cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }
        if !cfg.user_redpacket_enabled {
            return Err(HexError::InvalidInput("管理员未开启用户发红包功能".into()));
        }
        if req.max_claims <= 0 || req.max_claims > 100 {
            return Err(HexError::InvalidInput("红包份数需在 1~100 之间".into()));
        }
        if req.total_granules < req.max_claims {
            return Err(HexError::InvalidInput("红包总积分不能小于份数".into()));
        }
        let split_mode = match req.split_mode.trim().to_ascii_lowercase().as_str() {
            "random" | "lucky" => "random",
            _ => "fixed",
        };
        let (total, per_claim) = if split_mode == "fixed" {
            let per = req.total_granules / req.max_claims;
            if per <= 0 {
                return Err(HexError::InvalidInput("固定红包每份至少 1 积分".into()));
            }
            (per * req.max_claims, per)
        } else {
            (req.total_granules, 0)
        };
        let fee = if cfg.user_redpacket_fee_pct > 0 {
            ((total as f64) * (cfg.user_redpacket_fee_pct as f64) / 100.0).ceil() as i64
        } else {
            0
        };
        let expire_hours = if req.expire_hours <= 0 || req.expire_hours > 168 {
            72
        } else {
            req.expire_hours
        };
        let code = normalize_coupon_code(&req.code);
        let uname = if user_name.trim().is_empty() {
            user_id.trim()
        } else {
            user_name.trim()
        };
        let title = if req.title.trim().is_empty() {
            format!("{uname} 的积分红包")
        } else {
            req.title.trim().to_owned()
        };

        self.insert_coupon_tx(
            &code,
            &title,
            "user",
            user_id.trim(),
            uname,
            split_mode,
            total,
            per_claim,
            req.max_claims,
            fee,
            Some(expire_hours),
            None,
            &req.note,
        )
        .await
    }

    /// Go-parity admin coupon creation supporting arbitrary `total_granules` or `per_claim_granules`.
    pub async fn create_admin_coupon(
        &self,
        req: &CreateAdminCouponRequest,
    ) -> Result<PointsCouponRow> {
        if req.max_claims <= 0 {
            return Err(HexError::InvalidInput("领取份数必须大于 0".into()));
        }
        if req.max_claims > 100_000 {
            return Err(HexError::InvalidInput("领取份数不能超过 100000".into()));
        }
        let split_mode = match req.split_mode.trim().to_ascii_lowercase().as_str() {
            "random" | "lucky" => "random",
            _ => "fixed",
        };
        let (total, per_claim) = if split_mode == "fixed" {
            let per = if req.per_claim_granules > 0 {
                req.per_claim_granules
            } else {
                req.total_granules / req.max_claims
            };
            if per <= 0 {
                return Err(HexError::InvalidInput("每份积分必须大于 0".into()));
            }
            let total = per
                .checked_mul(req.max_claims)
                .ok_or_else(|| HexError::InvalidInput("红包总积分溢出".into()))?;
            (total, per)
        } else {
            let tot = if req.total_granules > 0 {
                req.total_granules
            } else {
                req.per_claim_granules
                    .checked_mul(req.max_claims)
                    .ok_or_else(|| HexError::InvalidInput("红包总积分溢出".into()))?
            };
            if tot < req.max_claims {
                return Err(HexError::InvalidInput(
                    "拼手气红包总积分不能小于份数".into(),
                ));
            }
            (tot, 0)
        };
        if total > 100_000_000 {
            return Err(HexError::InvalidInput("红包总积分超过安全上限".into()));
        }
        let code = normalize_coupon_code(&req.code);
        let title = if req.title.trim().is_empty() {
            "活动口令红包"
        } else {
            req.title.trim()
        };
        let op = if req.operator.trim().is_empty() {
            "admin"
        } else {
            req.operator.trim()
        };
        let (row, _) = self
            .insert_coupon_tx(
                &code,
                title,
                "admin",
                "",
                op,
                split_mode,
                total,
                per_claim,
                req.max_claims,
                0,
                req.expires_in_hours,
                req.expires_at,
                &req.note,
            )
            .await?;
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_coupon_tx(
        &self,
        code: &str,
        title: &str,
        creator_type: &str,
        creator_user_id: &str,
        creator_name: &str,
        split_mode: &str,
        total: i64,
        per_claim: i64,
        max_claims: i64,
        fee: i64,
        expires_in_hours: Option<i64>,
        expires_at_override: Option<DateTime<Utc>>,
        note: &str,
    ) -> Result<(PointsCouponRow, i64)> {
        let id = format!("cpn_{}", &Uuid::now_v7().simple().to_string()[..12]);
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let expires_at: Option<String> = if let Some(exp_dt) = expires_at_override {
            if exp_dt <= now_dt {
                return Err(HexError::InvalidInput("过期时间必须晚于当前时间".into()));
            }
            Some(exp_dt.to_rfc3339())
        } else {
            expires_in_hours
                .filter(|&h| h > 0)
                .map(|h| (now_dt + ChronoDuration::hours(h.min(24 * 365))).to_rfc3339())
        };

        if creator_type == "user"
            && !creator_user_id.is_empty()
            && let Some(host) = self.host_users()
            && host
                .get_user(creator_user_id)
                .await?
                .map(|u| u.is_disabled)
                .unwrap_or(false)
        {
            return Err(HexError::InvalidInput(
                "账号当前处于封禁状态，暂不可发送红包".into(),
            ));
        }

        let mut tx = self.store.begin_immediate().await?;
        let mut balance_after = 0i64;

        if creator_type == "user" && !creator_user_id.is_empty() {
            // Ban guard for user-created red packets (standalone)
            if self.host_users().is_none() {
                let banned: Option<(i64,)> = sqlx::query_as(
                    "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                )
                .bind(creator_user_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                if banned.is_some() {
                    return Err(HexError::InvalidInput(
                        "账号当前处于封禁状态，暂不可发送红包".into(),
                    ));
                }
            }

            let (bal, _, _) = adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: creator_user_id.to_owned(),
                    emby_user_name: creator_name.to_owned(),
                    delta: -total,
                    tx_type: TX_TYPE_COUPON_CREATE.into(),
                    related_type: "points_coupon".into(),
                    related_id: id.clone(),
                    related_order_id: String::new(),
                    idempotency_key: format!("coupon_create:{id}"),
                    note: format!("发红包 {code}（{max_claims} 份，共 {total} 积分）"),
                    operator: creator_name.to_owned(),
                    allow_clamp_to_zero: false,
                },
                &now,
            )
            .await?;
            balance_after = bal;

            if fee > 0 {
                let (bal_after_fee, _, _) = adjust_granules_tx(
                    &mut tx,
                    &AdjustGranulesRequest {
                        emby_user_id: creator_user_id.to_owned(),
                        emby_user_name: creator_name.to_owned(),
                        delta: -fee,
                        tx_type: TX_TYPE_COUPON_FEE.into(),
                        related_type: "points_coupon".into(),
                        related_id: id.clone(),
                        related_order_id: String::new(),
                        idempotency_key: format!("coupon_fee:{id}"),
                        note: format!("口令红包 {code} 手续费"),
                        operator: creator_name.to_owned(),
                        allow_clamp_to_zero: false,
                    },
                    &now,
                )
                .await?;
                balance_after = bal_after_fee;
            }
        }

        sqlx::query(
            r#"INSERT INTO points_coupons
               (id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode,
                total_granules, remaining_granules, fee_granules, per_claim_granules, max_claims,
                claimed_count, expires_at, enabled, note, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, 1, ?, ?, ?)"#,
        )
        .bind(&id)
        .bind(code)
        .bind(if title.trim().is_empty() { code } else { title })
        .bind(creator_type)
        .bind(creator_user_id)
        .bind(creator_name)
        .bind(split_mode)
        .bind(total)
        .bind(total)
        .bind(fee)
        .bind(per_claim)
        .bind(max_claims)
        .bind(&expires_at)
        .bind(note)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::InvalidInput(format!("failed to create red packet: {e}")))?;

        let row = sqlx::query_as(
            "SELECT id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode, total_granules, remaining_granules, per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at FROM points_coupons WHERE id = ?",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok((row, balance_after))
    }

    pub async fn list_coupons(&self, creator_filter: Option<&str>) -> Result<Vec<PointsCouponRow>> {
        if let Some(creator) = creator_filter {
            sqlx::query_as(
                "SELECT id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode, total_granules, remaining_granules, per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at FROM points_coupons WHERE creator_emby_user_id = ? ORDER BY created_at DESC",
            )
            .bind(creator)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        } else {
            sqlx::query_as(
                "SELECT id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode, total_granules, remaining_granules, per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at FROM points_coupons ORDER BY created_at DESC LIMIT 200",
            )
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        }
    }

    pub async fn set_coupon_enabled(&self, id: &str, enabled: bool) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query("UPDATE points_coupons SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(&now)
            .bind(id)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    /// Atomically refund remaining granules of expired user-created red packets back to creators.
    pub async fn refund_expired_coupons(&self, limit: i64) -> Result<usize> {
        const PAGE_SIZE: i64 = 200;
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let target = limit.clamp(1, 500) as usize;
        type Candidate = (String, String, String, i64, String);

        let mut refunded = 0usize;
        let mut last_id = String::new();
        while refunded < target {
            let candidates: Vec<Candidate> = sqlx::query_as(
                r#"SELECT id, code, creator_emby_user_id, remaining_granules, expires_at
                   FROM points_coupons
                   WHERE creator_type = 'user'
                     AND remaining_granules > 0
                     AND expires_at IS NOT NULL
                     AND expires_at != ''
                     AND id > ?
                   ORDER BY id ASC
                   LIMIT ?"#,
            )
            .bind(&last_id)
            .bind(PAGE_SIZE)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            if candidates.is_empty() {
                break;
            }
            let batch_len = candidates.len();
            for (coupon_id, code, creator_id, remaining, expires_at) in candidates {
                last_id = coupon_id.clone();
                if refunded >= target {
                    break;
                }
                if !hexgate_db::is_timestamp_due(&expires_at, now) || creator_id.trim().is_empty() {
                    continue;
                }
                let mut tx = self.store.begin_immediate().await?;
                let cas = sqlx::query(
                    "UPDATE points_coupons SET remaining_granules = 0, enabled = 0, updated_at = ? WHERE id = ? AND remaining_granules = ?",
                )
                .bind(&now_iso)
                .bind(&coupon_id)
                .bind(remaining)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                if cas.rows_affected() == 0 {
                    continue;
                }

                let _ = adjust_granules_tx(
                    &mut tx,
                    &AdjustGranulesRequest {
                        emby_user_id: creator_id,
                        emby_user_name: String::new(),
                        delta: remaining,
                        tx_type: TX_TYPE_COUPON_REFUND.into(),
                        related_type: "points_coupon".into(),
                        related_id: coupon_id.clone(),
                        related_order_id: String::new(),
                        idempotency_key: format!("rp-refund:{coupon_id}"),
                        note: format!("红包 {code} 过期退回余额"),
                        operator: "system".into(),
                        allow_clamp_to_zero: false,
                    },
                    &now_iso,
                )
                .await?;

                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                refunded += 1;
            }
            if (batch_len as i64) < PAGE_SIZE {
                break;
            }
        }
        Ok(refunded)
    }

    /// Atomically claim a red-packet coupon (case-insensitive code, ban guard, 1 claim per user).
    pub async fn claim_coupon(&self, emby_user_id: &str, code: &str) -> Result<CouponClaimResult> {
        let emby_user_id = emby_user_id.trim();
        if emby_user_id.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }
        let eco_cfg = self.get_economy_settings().await?;
        if !eco_cfg.enabled {
            return Err(HexError::InvalidInput("积分系统暂未开启".into()));
        }
        let code_upper = code.trim().to_ascii_uppercase();
        if code_upper.is_empty() {
            return Err(HexError::InvalidInput("coupon code is required".into()));
        }
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        // Ban check: non-grace banned accounts cannot claim coupons.
        if let Some(host) = self.host_users()
            && let Some(user) = host.get_user(emby_user_id).await?
            && user.is_disabled
            && user.disabled_reason.trim() != BAN_REASON_EXPIRED_GRACE
        {
            return Err(HexError::InvalidInput(
                "账号当前处于封禁状态，暂不可领取口令红包".into(),
            ));
        }

        let mut tx = self.store.begin_immediate().await?;

        if self.host_users().is_none() {
            let active_ban: Option<(String,)> = sqlx::query_as(
                "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if let Some((reason,)) = active_ban
                && reason != BAN_REASON_EXPIRED_GRACE
            {
                return Err(HexError::InvalidInput(
                    "账号当前处于封禁状态，暂不可领取口令红包".into(),
                ));
            }
        }

        type CouponClaimRow = (
            String,
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            Option<String>,
            bool,
        );
        let row: Option<CouponClaimRow> = sqlx::query_as(
            "SELECT id, code, split_mode, per_claim_granules, remaining_granules, max_claims, claimed_count, expires_at, enabled FROM points_coupons WHERE UPPER(code) = ?",
        )
        .bind(&code_upper)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let (
            coupon_id,
            stored_code,
            split_mode,
            per_claim,
            remaining,
            max_claims,
            claimed_count,
            expires_at,
            enabled,
        ) = row.ok_or_else(|| HexError::NotFound(format!("coupon not found: {code}")))?;

        if let Some(exp) = expires_at.as_deref().filter(|s| !s.trim().is_empty())
            && hexgate_db::is_timestamp_due(exp, now)
        {
            return Err(HexError::InvalidInput("coupon has expired".into()));
        }

        if !enabled || remaining <= 0 || (max_claims > 0 && claimed_count >= max_claims) {
            return Err(HexError::InvalidInput(
                "coupon exhausted or disabled".into(),
            ));
        }

        let reward = if split_mode.eq_ignore_ascii_case("random") && max_claims > 0 {
            let left = (max_claims - claimed_count).max(1);
            if left == 1 {
                remaining
            } else {
                let max_allowed = (remaining - (left - 1)).max(1);
                let double_mean = remaining.saturating_mul(2) / left;
                let upper = double_mean.min(max_allowed).max(1);
                rand::rngs::OsRng.gen_range(1..=upper)
            }
        } else {
            let amt = if per_claim > 0 {
                per_claim
            } else {
                remaining / (max_claims - claimed_count).max(1)
            };
            amt.min(remaining)
        };
        if reward <= 0 {
            return Err(HexError::InvalidInput(
                "coupon exhausted or disabled".into(),
            ));
        }

        let claimer_name: String = sqlx::query_scalar(
            "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ? LIMIT 1",
        )
        .bind(emby_user_id)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten()
        .filter(|s: &String| !s.trim().is_empty())
        .unwrap_or_else(|| emby_user_id.to_owned());

        let claim = sqlx::query(
            "INSERT OR IGNORE INTO points_coupon_claims (coupon_id, emby_user_id, emby_user_name, amount_granules, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&coupon_id)
        .bind(emby_user_id)
        .bind(&claimer_name)
        .bind(reward)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if claim.rows_affected() == 0 {
            return Err(HexError::InvalidInput(
                "coupon already claimed by user".into(),
            ));
        }

        let updated = sqlx::query(
            r#"UPDATE points_coupons
               SET claimed_count = claimed_count + 1,
                   remaining_granules = remaining_granules - ?,
                   updated_at = ?
               WHERE id = ?
                 AND enabled = 1
                 AND (max_claims <= 0 OR claimed_count < max_claims)
                 AND remaining_granules >= ?"#,
        )
        .bind(reward)
        .bind(&now_iso)
        .bind(&coupon_id)
        .bind(reward)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if updated.rows_affected() == 0 {
            return Err(HexError::InvalidInput(
                "coupon exhausted or disabled".into(),
            ));
        }

        let (balance, _, _) = adjust_granules_tx(
            &mut tx,
            &AdjustGranulesRequest {
                emby_user_id: emby_user_id.to_owned(),
                emby_user_name: String::new(),
                delta: reward,
                tx_type: TX_TYPE_COUPON_CLAIM.into(),
                related_type: "points_coupon".into(),
                related_id: coupon_id.clone(),
                related_order_id: String::new(),
                idempotency_key: format!("coupon:{coupon_id}:{emby_user_id}"),
                note: format!("口令红包 {stored_code}"),
                operator: "system".into(),
                allow_clamp_to_zero: false,
            },
            &now_iso,
        )
        .await?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        Ok(CouponClaimResult {
            code: stored_code,
            reward_granules: reward,
            balance_after: balance,
        })
    }

    // -------------------------------------------------------------------------
    // Transactions, Admin Airdrop, Settings, Stats & Inflation Analytics
    // -------------------------------------------------------------------------

    pub async fn list_transactions(
        &self,
        emby_user_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<WalletTransactionRow>> {
        if let Some(uid) = emby_user_id {
            sqlx::query_as(
                "SELECT id, emby_user_id, emby_user_name, amount_granules, balance_after, type, note, operator, created_at FROM wallet_transactions WHERE emby_user_id = ? ORDER BY created_at DESC LIMIT ?",
            )
            .bind(uid)
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        } else {
            sqlx::query_as(
                "SELECT id, emby_user_id, emby_user_name, amount_granules, balance_after, type, note, operator, created_at FROM wallet_transactions ORDER BY created_at DESC LIMIT ?",
            )
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        }
    }

    pub async fn list_redeem_orders(&self, limit: i64) -> Result<Vec<PointsRedeemOrderRow>> {
        sqlx::query_as(
            "SELECT id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules, status, result_summary, created_at FROM points_redeem_orders ORDER BY created_at DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 500))
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn admin_airdrop(
        &self,
        user_ids: &[String],
        amount_granules: i64,
        note: &str,
        operator: &str,
    ) -> Result<usize> {
        let (applied, _) = self
            .admin_airdrop_batch(user_ids, amount_granules, note, operator, None)
            .await?;
        Ok(applied)
    }

    pub async fn admin_airdrop_batch(
        &self,
        user_ids: &[String],
        amount_granules: i64,
        note: &str,
        operator: &str,
        batch_id: Option<&str>,
    ) -> Result<(usize, String)> {
        if amount_granules <= 0 {
            return Err(HexError::InvalidInput(
                "amount_granules must be positive".into(),
            ));
        }
        let batch_id = batch_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("airdrop_{}", &Uuid::now_v7().simple().to_string()[..10]));
        let note_text = if note.trim().is_empty() {
            "管理员运营空投"
        } else {
            note.trim()
        };
        let op = if operator.trim().is_empty() {
            "admin"
        } else {
            operator.trim()
        };
        let mut applied = 0usize;
        for raw_uid in user_ids {
            let uid = raw_uid.trim();
            if uid.is_empty() {
                continue;
            }
            if let Ok((_, did_apply, _)) = self
                .adjust_granules(&AdjustGranulesRequest {
                    emby_user_id: uid.to_owned(),
                    emby_user_name: String::new(),
                    delta: amount_granules,
                    tx_type: TX_TYPE_AIRDROP.into(),
                    related_type: "airdrop".into(),
                    related_id: batch_id.clone(),
                    related_order_id: String::new(),
                    idempotency_key: format!("airdrop:{batch_id}:{uid}"),
                    note: note_text.to_owned(),
                    operator: op.to_owned(),
                    allow_clamp_to_zero: false,
                })
                .await
                && did_apply
            {
                applied += 1;
            }
        }
        Ok((applied, batch_id))
    }

    pub async fn stats(&self) -> Result<EconomyStats> {
        let (total_users, total_granules): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(granules), 0) FROM emby_user_accounts")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_checkins,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM checkin_records")
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_redeems,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM points_redeem_orders")
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        let (active_coupons,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM points_coupons WHERE enabled = 1")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(EconomyStats {
            total_users,
            total_granules_circulating: total_granules,
            total_checkins,
            total_redeems,
            active_coupons,
        })
    }

    /// Complete inflation & supply statistics matching Go `economy.GetInflationStats`.
    pub async fn inflation_stats(&self) -> Result<InflationStats> {
        let now_utc = Utc::now();
        let seven_days_ago = (now_utc - ChronoDuration::days(7)).to_rfc3339();
        let today = local_date_string(Local::now());

        let (total_supply,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(granules), 0) FROM emby_user_accounts")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_earned,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(amount_granules), 0) FROM wallet_transactions WHERE amount_granules > 0",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_burned,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(-amount_granules), 0) FROM wallet_transactions WHERE amount_granules < 0",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (earned_7d,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(amount_granules), 0) FROM wallet_transactions WHERE amount_granules > 0 AND datetime(created_at) >= datetime(?)",
        )
        .bind(&seven_days_ago)
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (burned_7d,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(-amount_granules), 0) FROM wallet_transactions WHERE amount_granules < 0 AND datetime(created_at) >= datetime(?)",
        )
        .bind(&seven_days_ago)
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (today_checkin_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM checkin_records WHERE checkin_date = ?")
                .bind(&today)
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let (grace_deduct_users,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM emby_user_accounts WHERE grace_deducted_days > 0")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let grace_banned_users: i64 = if let Some(host) = self.host_users() {
            host.list_disabled_users(Some(BAN_REASON_EXPIRED_GRACE))
                .await?
                .len() as i64
        } else {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM emby_user_ban_states WHERE active = 1 AND reason = ?",
            )
            .bind(BAN_REASON_EXPIRED_GRACE)
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            count
        };
        let (active_temp_perks,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM points_redeem_orders WHERE status = ?")
                .bind(REDEEM_STATUS_ACTIVE)
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let by_type: Vec<WalletTypeBreakdown> = sqlx::query_as(
            r#"SELECT type, COUNT(*) AS count, COALESCE(SUM(amount_granules), 0) AS total_granules
               FROM wallet_transactions
               GROUP BY type
               ORDER BY ABS(COALESCE(SUM(amount_granules), 0)) DESC"#,
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        Ok(InflationStats {
            total_supply,
            total_earned,
            total_burned,
            earned_7d,
            burned_7d,
            today_checkin_count,
            grace_deduct_users,
            grace_banned_users,
            active_temp_perks,
            by_type,
        })
    }

    pub async fn get_settings(&self) -> Result<BTreeMap<String, String>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, value FROM economy_settings ORDER BY key ASC")
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(rows.into_iter().collect())
    }

    pub async fn put_settings(&self, settings: &BTreeMap<String, String>) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        for (k, v) in settings {
            sqlx::query(
                r#"INSERT INTO economy_settings (key, value, updated_at) VALUES (?, ?, ?)
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at"#,
            )
            .bind(k)
            .bind(v)
            .bind(&now)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Grace Deduction, Day-25 Warning, Day-30 / Exhausted Auto-Ban & Temp Perk Reversion
    // -------------------------------------------------------------------------

    /// Backward-compatible grace pass wrapper (uses explicit `daily_grace_cost`).
    pub async fn run_grace_pass(&self, daily_grace_cost: i64) -> Result<usize> {
        let mut cfg = self.get_economy_settings().await?;
        if daily_grace_cost > 0 {
            cfg.daily_grace_cost = daily_grace_cost;
        }
        let sum = self.run_grace_and_expiry_pass_with_settings(&cfg).await?;
        Ok(sum.grace_deducted + sum.auto_banned + sum.temp_perks_reverted)
    }

    /// Full Go-parity grace & expiry pass:
    /// 1. Deducts `daily_grace_cost` for expired non-permanent accounts (up to `max_grace_days`).
    /// 2. Emits warning at `grace_warn_day` (default day 25).
    /// 3. At `max_grace_days` (default day 30) or when balance < `daily_grace_cost`: calls Emby API
    ///    to disable user, disables local account, and upserts `emby_user_ban_states`
    ///    (`reason = 'expired_grace_exhausted'`).
    /// 4. Automatically reverts expired temporary perks (`ip_boost_temp`, `group_trial`).
    pub async fn run_grace_and_expiry_pass(&self) -> Result<GracePassSummary> {
        let cfg = self.get_economy_settings().await?;
        self.run_grace_and_expiry_pass_with_settings(&cfg).await
    }

    pub async fn run_grace_and_expiry_pass_with_settings(
        &self,
        cfg: &EconomySettings,
    ) -> Result<GracePassSummary> {
        self.run_grace_and_expiry_pass_at(cfg, Local::now()).await
    }

    pub async fn run_grace_and_expiry_pass_at(
        &self,
        cfg: &EconomySettings,
        now_local: DateTime<Local>,
    ) -> Result<GracePassSummary> {
        let now_utc = now_local.with_timezone(&Utc);
        let now_iso = now_utc.to_rfc3339();
        let today = local_date_string(now_local);

        let mut sum = GracePassSummary {
            date: today.clone(),
            ..Default::default()
        };

        if cfg.enabled && cfg.daily_grace_cost > 0 {
            let host_users = self.host_users();
            type ExpiredRow = (String, String, String);
            let candidates: Vec<ExpiredRow> = if host_users.is_some() {
                sqlx::query_as(
                    r#"SELECT emby_user_id, emby_user_name, expires_at
                       FROM emby_user_accounts
                       WHERE never_expires = 0
                         AND expires_at IS NOT NULL
                         AND expires_at <> ''"#,
                )
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
            } else {
                sqlx::query_as(
                    r#"SELECT emby_user_id, emby_user_name, expires_at
                       FROM emby_user_accounts
                       WHERE enabled = 1
                         AND never_expires = 0
                         AND expires_at IS NOT NULL
                         AND expires_at <> ''"#,
                )
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
            };

            // D5-P1-2: Propagate active_bans query errors instead of silently degrading to an empty set.
            let banned_set: std::collections::HashSet<String> = if let Some(ref host) = host_users {
                host.list_disabled_users(None)
                    .await?
                    .into_iter()
                    .map(|u| u.id)
                    .collect()
            } else {
                let active_bans: Vec<(String,)> = sqlx::query_as(
                    "SELECT emby_user_id FROM emby_user_ban_states WHERE active = 1",
                )
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                active_bans.into_iter().map(|(u,)| u).collect()
            };

            let _grace_remote_ready = host_users.is_some() || self.emby_client().is_some();
            for (uid, uname, expires_at) in candidates {
                // Match Go `internal/economy/grace.go` & `EmbyUserAccountExpired`:
                // bare `YYYY-MM-DD` dates are interpreted directly as local calendar dates;
                // only accounts strictly before today's local date enter grace deduction.
                if !hexgate_db::is_emby_account_expired(Some(&expires_at), false, now_local) {
                    continue;
                }
                if banned_set.contains(&uid) {
                    continue;
                }
                sum.expired_scanned += 1;

                let idem_key = format!("grace:{uid}:{today}");
                let already_today: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM wallet_transactions WHERE idempotency_key = ?",
                )
                .bind(&idem_key)
                .fetch_one(self.store.pool())
                .await
                .unwrap_or(0);
                if already_today > 0 {
                    continue;
                }

                // Wave 27 D5-P1-1: Acquire the per-user lock ONCE before live grace-deduct
                // re-verification and reuse the same guard if the user falls through to auto-ban
                // (never re-acquire `user_unban_lock(&uid)` to avoid deadlock).
                let user_lock = self.user_unban_lock(&uid);
                let _user_guard = user_lock.lock().await;

                if let Some(ref host) = host_users {
                    match host.get_user(&uid).await {
                        Ok(Some(user)) if !user.is_disabled => {}
                        Ok(_) => continue,
                        Err(_) => {
                            sum.errors += 1;
                            continue;
                        }
                    }
                }

                // Single `BEGIN IMMEDIATE` transaction for live re-check + atomic deduction +
                // `grace_deducted_days` increment.
                let Ok(mut grace_tx) = self.store.begin_immediate().await else {
                    sum.errors += 1;
                    continue;
                };

                let tx_already_today: i64 = match sqlx::query_scalar(
                    "SELECT COUNT(*) FROM wallet_transactions WHERE idempotency_key = ?",
                )
                .bind(&idem_key)
                .fetch_one(&mut *grace_tx)
                .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        drop(grace_tx);
                        sum.errors += 1;
                        continue;
                    }
                };
                if tx_already_today > 0 {
                    drop(grace_tx);
                    continue;
                }

                type LiveGraceAccount = (bool, bool, Option<String>, i64, i64, Option<String>);
                let live_acct: Option<LiveGraceAccount> = match sqlx::query_as(
                    r#"SELECT enabled, never_expires, expires_at, granules,
                              grace_deducted_days, grace_started_at
                       FROM emby_user_accounts
                       WHERE emby_user_id = ?"#,
                )
                .bind(&uid)
                .fetch_optional(&mut *grace_tx)
                .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        drop(grace_tx);
                        sum.errors += 1;
                        continue;
                    }
                };
                let Some((
                    live_enabled,
                    live_never_expires,
                    live_expires_at,
                    live_balance,
                    live_grace_days,
                    live_grace_started_at,
                )) = live_acct
                else {
                    drop(grace_tx);
                    continue;
                };
                if (host_users.is_none() && !live_enabled)
                    || live_never_expires
                    || !hexgate_db::is_emby_account_expired(
                        live_expires_at.as_deref(),
                        false,
                        now_local,
                    )
                {
                    drop(grace_tx);
                    continue;
                }

                if host_users.is_none() {
                    let live_active_ban: Option<(i64,)> = match sqlx::query_as(
                        "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                    )
                    .bind(&uid)
                    .fetch_optional(&mut *grace_tx)
                    .await
                    {
                        Ok(v) => v,
                        Err(_) => {
                            drop(grace_tx);
                            sum.errors += 1;
                            continue;
                        }
                    };
                    if live_active_ban.is_some() {
                        drop(grace_tx);
                        continue;
                    }
                }

                if live_grace_days < cfg.max_grace_days && live_balance >= cfg.daily_grace_cost {
                    let deduct_req = AdjustGranulesRequest {
                        emby_user_id: uid.clone(),
                        emby_user_name: uname.clone(),
                        delta: -cfg.daily_grace_cost,
                        tx_type: TX_TYPE_GRACE_DEDUCT.into(),
                        related_type: "grace_day".into(),
                        related_id: today.clone(),
                        related_order_id: String::new(),
                        idempotency_key: idem_key,
                        note: format!(
                            "会员到期保号扣分（第 {}/{} 天）",
                            live_grace_days + 1,
                            cfg.max_grace_days
                        ),
                        operator: "system".into(),
                        allow_clamp_to_zero: false,
                    };
                    match adjust_granules_tx(&mut grace_tx, &deduct_req, &now_iso).await {
                        Ok((bal_after, true, _)) => {
                            let new_days = live_grace_days + 1;
                            let started_fallback = live_grace_started_at
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&now_iso);
                            let update_res = sqlx::query(
                                "UPDATE emby_user_accounts SET grace_deducted_days = ?, grace_started_at = COALESCE(NULLIF(TRIM(grace_started_at), ''), ?), updated_at = ? WHERE emby_user_id = ?",
                            )
                            .bind(new_days)
                            .bind(started_fallback)
                            .bind(&now_iso)
                            .bind(&uid)
                            .execute(&mut *grace_tx)
                            .await;
                            match update_res {
                                Ok(_) => match grace_tx.commit().await {
                                    Ok(()) => {
                                        sum.grace_deducted += 1;
                                        if new_days >= cfg.grace_warn_day {
                                            sum.grace_warned += 1;
                                            let warn_msg = format!(
                                                "用户 {} 宽限扣分已达 {}/{} 天，耗尽后将自动封禁",
                                                uname, new_days, cfg.max_grace_days
                                            );
                                            sum.warnings.push(warn_msg.clone());
                                            sum.day25_warnings.push(GraceAlertUser {
                                                emby_user_id: uid.clone(),
                                                emby_user_name: uname.clone(),
                                                grace_days: new_days,
                                                max_grace_days: cfg.max_grace_days,
                                                remaining_granules: bal_after,
                                                reason: warn_msg,
                                            });
                                        }
                                    }
                                    Err(_) => {
                                        sum.errors += 1;
                                    }
                                },
                                Err(_) => {
                                    drop(grace_tx);
                                    sum.errors += 1;
                                }
                            }
                            continue;
                        }
                        Ok((_, false, _)) => {
                            // Idempotency key already present -> never double-increment grace days.
                            drop(grace_tx);
                            continue;
                        }
                        Err(HexError::InvalidInput(_)) => {
                            // Balance dropped concurrently -> release tx and fall through to auto-ban.
                            drop(grace_tx);
                        }
                        Err(_) => {
                            drop(grace_tx);
                            sum.errors += 1;
                            continue;
                        }
                    }
                } else {
                    // Grace exhausted or insufficient balance -> release tx before Emby/Lux call.
                    drop(grace_tx);
                }

                let ban_msg = format!(
                    "会员到期且积分不足或已达最大宽限 {} 天，已自动封禁（可通过 /my 积分解封或 /pay 续费自动恢复）",
                    cfg.max_grace_days
                );

                // Lux single-source mode: re-verify hex.db eligibility, then atomically disable on
                // Lux `users` with `set_user_disabled_if_not_other_reason` (never overwriting
                // concurrent `admin_manual`/`risk:*` bans and never touching `emby_user_ban_states`).
                if let Some(ref host) = host_users {
                    type FreshGraceAccount = (bool, Option<String>, i64, i64);
                    let fresh_acct: Option<FreshGraceAccount> = match sqlx::query_as(
                        r#"SELECT never_expires, expires_at, granules, grace_deducted_days
                           FROM emby_user_accounts
                           WHERE emby_user_id = ?"#,
                    )
                    .bind(&uid)
                    .fetch_optional(self.store.pool())
                    .await
                    {
                        Ok(v) => v,
                        Err(_) => {
                            sum.errors += 1;
                            continue;
                        }
                    };
                    let Some((tx_never_expires, tx_expires_at, tx_granules, tx_grace_days)) =
                        fresh_acct
                    else {
                        continue;
                    };
                    let still_expired = hexgate_db::is_emby_account_expired(
                        tx_expires_at.as_deref(),
                        false,
                        now_local,
                    );
                    let still_exhausted =
                        tx_grace_days >= cfg.max_grace_days || tx_granules < cfg.daily_grace_cost;
                    if tx_never_expires || !still_expired || !still_exhausted {
                        continue;
                    }

                    match host
                        .set_user_disabled_if_not_other_reason(
                            &uid,
                            BAN_REASON_EXPIRED_GRACE,
                            &ban_msg,
                        )
                        .await
                    {
                        Ok(true) => {
                            let _ = sqlx::query(
                                "UPDATE emby_user_accounts SET enabled = 0, updated_at = ? WHERE emby_user_id = ?",
                            )
                            .bind(&now_iso)
                            .bind(&uid)
                            .execute(self.store.pool())
                            .await;
                            sum.auto_banned += 1;
                            sum.day30_banned.push(GraceAlertUser {
                                emby_user_id: uid.clone(),
                                emby_user_name: uname.clone(),
                                grace_days: tx_grace_days,
                                max_grace_days: cfg.max_grace_days,
                                remaining_granules: tx_granules,
                                reason: ban_msg,
                            });
                        }
                        Ok(false) => {
                            // Concurrent non-grace ban or deleted user won; preserve intact.
                        }
                        Err(_) => {
                            sum.errors += 1;
                        }
                    }
                    continue;
                }

                // Standalone mode: Grace exhausted or insufficient balance -> auto-ban on Emby & local DB
                // (reusing `_user_guard` acquired above).
                let mut disabled_remote = false;
                if let Some(res) = self
                    .set_remote_user_disabled(&uid, true, BAN_REASON_EXPIRED_GRACE)
                    .await
                {
                    if res.is_err() {
                        sum.errors += 1;
                        continue;
                    }
                    disabled_remote = true;
                }
                let Ok(mut ban_tx) = self.store.begin_immediate().await else {
                    if disabled_remote {
                        let _ = self
                            .set_remote_user_disabled(&uid, false, "grace_auto_ban_tx_rollback")
                            .await;
                    }
                    sum.errors += 1;
                    continue;
                };

                // Wave 26 D5-P1-1: Re-verify account eligibility and active ban state inside
                // `BEGIN IMMEDIATE` before committing `expired_grace_exhausted` + `enabled = 0`.
                // Wave 27 D5-P2-2: Compensate remote disable on any DB error inside `ban_tx`.
                type FreshGraceAccount = (bool, bool, Option<String>, i64, i64);
                let tx_acct: Option<FreshGraceAccount> = match sqlx::query_as(
                    r#"SELECT enabled, never_expires, expires_at, granules, grace_deducted_days
                       FROM emby_user_accounts
                       WHERE emby_user_id = ?"#,
                )
                .bind(&uid)
                .fetch_optional(&mut *ban_tx)
                .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        drop(ban_tx);
                        if disabled_remote {
                            let _ = self
                                .set_remote_user_disabled(
                                    &uid,
                                    false,
                                    "grace_auto_ban_read_rollback",
                                )
                                .await;
                        }
                        sum.errors += 1;
                        continue;
                    }
                };
                let tx_active_ban: Option<(String,)> = match sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
                )
                .bind(&uid)
                .fetch_optional(&mut *ban_tx)
                .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        drop(ban_tx);
                        if disabled_remote {
                            let _ = self
                                .set_remote_user_disabled(&uid, false, "grace_auto_ban_check_rollback")
                                .await;
                        }
                        sum.errors += 1;
                        continue;
                    }
                };

                let Some((tx_enabled, tx_never_expires, tx_expires_at, tx_granules, tx_grace_days)) =
                    tx_acct
                else {
                    drop(ban_tx);
                    continue;
                };

                if tx_active_ban.is_some() {
                    // Another ban became active concurrently; preserve it intact without touching Emby.
                    drop(ban_tx);
                    continue;
                }

                let still_expired =
                    hexgate_db::is_emby_account_expired(tx_expires_at.as_deref(), false, now_local);
                let still_exhausted =
                    tx_grace_days >= cfg.max_grace_days || tx_granules < cfg.daily_grace_cost;

                if !tx_enabled || tx_never_expires || !still_expired || !still_exhausted {
                    drop(ban_tx);
                    // Eligibility was lost concurrently (e.g., user renewed, upgraded to
                    // never_expires, or topped up granules while remote disable was in flight).
                    // Compensate remote Emby when local account remains enabled and unbanned.
                    if tx_enabled && disabled_remote {
                        let _ = self
                            .set_remote_user_disabled(
                                &uid,
                                false,
                                "grace_auto_ban_eligibility_changed",
                            )
                            .await;
                    }
                    continue;
                }

                let upsert_res = sqlx::query(
                    r#"INSERT INTO emby_user_ban_states
                       (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                       VALUES (?, ?, ?, 1, ?, ?, ?, NULL)
                       ON CONFLICT(emby_user_id) DO UPDATE SET
                         emby_user_name = excluded.emby_user_name,
                         reason = excluded.reason,
                         active = 1,
                         message = excluded.message,
                         updated_at = excluded.updated_at,
                         cleared_at = NULL
                       WHERE emby_user_ban_states.active = 0
                          OR emby_user_ban_states.reason = ?"#,
                )
                .bind(&uid)
                .bind(&uname)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .bind(&ban_msg)
                .bind(&now_iso)
                .bind(&now_iso)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .execute(&mut *ban_tx)
                .await;
                match upsert_res {
                    Ok(res) if res.rows_affected() > 0 => {
                        let disable_res = sqlx::query(
                            "UPDATE emby_user_accounts SET enabled = 0, updated_at = ? WHERE emby_user_id = ?",
                        )
                        .bind(&now_iso)
                        .bind(&uid)
                        .execute(&mut *ban_tx)
                        .await;
                        match disable_res {
                            Ok(_) => match ban_tx.commit().await {
                                Ok(()) => {
                                    sum.auto_banned += 1;
                                    sum.day30_banned.push(GraceAlertUser {
                                        emby_user_id: uid.clone(),
                                        emby_user_name: uname.clone(),
                                        grace_days: tx_grace_days,
                                        max_grace_days: cfg.max_grace_days,
                                        remaining_granules: tx_granules,
                                        reason: ban_msg,
                                    });
                                }
                                Err(_) => {
                                    if disabled_remote {
                                        let _ = self
                                            .set_remote_user_disabled(
                                                &uid,
                                                false,
                                                "grace_auto_ban_commit_rollback",
                                            )
                                            .await;
                                    }
                                    sum.errors += 1;
                                }
                            },
                            Err(_) => {
                                drop(ban_tx);
                                if disabled_remote {
                                    let _ = self
                                        .set_remote_user_disabled(
                                            &uid,
                                            false,
                                            "grace_auto_ban_update_rollback",
                                        )
                                        .await;
                                }
                                sum.errors += 1;
                            }
                        }
                    }
                    Ok(_) => {
                        // A concurrent active non-grace ban won the row; preserve it intact.
                        drop(ban_tx);
                    }
                    Err(_) => {
                        drop(ban_tx);
                        if disabled_remote {
                            let _ = self
                                .set_remote_user_disabled(
                                    &uid,
                                    false,
                                    "grace_auto_ban_upsert_rollback",
                                )
                                .await;
                        }
                        sum.errors += 1;
                    }
                }
            }
        }

        // Revert expired temporary perks (ip_boost_temp & group_trial)
        self.revert_expired_temp_perks(now_utc, &now_iso, &mut sum)
            .await;

        Ok(sum)
    }

    async fn revert_expired_temp_perks(
        &self,
        now_utc: DateTime<Utc>,
        now_iso: &str,
        sum: &mut GracePassSummary,
    ) {
        const PAGE_SIZE: i64 = 200;
        const MAX_DUE_PER_PASS: usize = 100;
        type ActivePerkRow = (String, String, String, Option<String>, String);

        let mut due_processed = 0usize;
        let mut last_id = String::new();
        while due_processed < MAX_DUE_PER_PASS {
            let candidates: Vec<ActivePerkRow> = match sqlx::query_as(
                "SELECT id, emby_user_id, item_type, expires_at, revert_payload_json FROM points_redeem_orders WHERE status = ? AND expires_at IS NOT NULL AND expires_at <> '' AND id > ? ORDER BY id ASC LIMIT ?",
            )
            .bind(REDEEM_STATUS_ACTIVE)
            .bind(&last_id)
            .bind(PAGE_SIZE)
            .fetch_all(self.store.pool())
            .await
            {
                Ok(rows) => rows,
                Err(_) => {
                    sum.errors += 1;
                    return;
                }
            };

            if candidates.is_empty() {
                break;
            }
            let batch_len = candidates.len();
            for (order_id, uid, item_type, expires_at, revert_json) in candidates {
                last_id = order_id.clone();
                if due_processed >= MAX_DUE_PER_PASS {
                    break;
                }
                let Some(exp) = expires_at.as_deref() else {
                    continue;
                };
                if !hexgate_db::is_timestamp_due(exp, now_utc) {
                    continue;
                }
                due_processed += 1;
                let payload: serde_json::Value =
                    serde_json::from_str(&revert_json).unwrap_or_else(|_| json!({}));

                let Ok(mut tx) = self.store.begin_immediate().await else {
                    sum.errors += 1;
                    continue;
                };

                let cas = sqlx::query(
                    "UPDATE points_redeem_orders SET status = ?, reverted_at = ?, updated_at = ? WHERE id = ? AND status = ?",
                )
                .bind(REDEEM_STATUS_REVERTED)
                .bind(now_iso)
                .bind(now_iso)
                .bind(&order_id)
                .bind(REDEEM_STATUS_ACTIVE)
                .execute(&mut *tx)
                .await;
                let Ok(cas_res) = cas else {
                    sum.errors += 1;
                    continue;
                };
                if cas_res.rows_affected() == 0 {
                    continue;
                }

                let revert_ok = match item_type.as_str() {
                    ITEM_TYPE_IP_BOOST_TEMP => {
                        let delta = payload["ip_delta"].as_i64().unwrap_or(0);
                        if delta > 0 {
                            sqlx::query(
                                "UPDATE emby_user_accounts SET ip_threshold = MAX(ip_threshold - ?, 0), updated_at = ? WHERE emby_user_id = ?",
                            )
                            .bind(delta)
                            .bind(now_iso)
                            .bind(&uid)
                            .execute(&mut *tx)
                            .await
                            .is_ok()
                        } else {
                            true
                        }
                    }
                    ITEM_TYPE_GROUP_TRIAL => {
                        let already_member = payload["already_member"].as_bool().unwrap_or(false);
                        let gid = payload["group_id"].as_str().unwrap_or("").trim();
                        if !already_member && !gid.is_empty() {
                            sqlx::query(
                                "DELETE FROM emby_user_group_members WHERE group_id = ? AND user_id = ?",
                            )
                            .bind(gid)
                            .bind(&uid)
                            .execute(&mut *tx)
                            .await
                            .is_ok()
                        } else {
                            true
                        }
                    }
                    _ => true,
                };

                if revert_ok && tx.commit().await.is_ok() {
                    sum.temp_perks_reverted += 1;
                } else {
                    sum.errors += 1;
                }
            }
            if (batch_len as i64) < PAGE_SIZE {
                break;
            }
        }
    }
}

/// Hourly background worker executing `EconomyService::run_grace_and_expiry_pass`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraceWorkerStatus {
    pub running: bool,
    pub interval_seconds: u64,
    pub last_run_at: Option<String>,
    pub run_count: u64,
    pub last_summary: GracePassSummary,
}

pub type GraceWorkerStats = GraceWorkerStatus;

#[derive(Clone)]
pub struct GraceWorker {
    service: EconomyService,
    interval: Duration,
    running: Arc<AtomicBool>,
    alert_hook: Arc<Mutex<Option<GraceAlertHook>>>,
    state: Arc<Mutex<GraceWorkerInner>>,
}

struct GraceWorkerInner {
    last_run_at: Option<String>,
    run_count: u64,
    last_summary: GracePassSummary,
    stop_tx: Option<watch::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
}

impl GraceWorker {
    pub fn new(service: EconomyService, interval: Duration) -> Self {
        let interval = if interval.is_zero() {
            Duration::from_secs(3600)
        } else {
            interval
        };
        Self {
            service,
            interval,
            running: Arc::new(AtomicBool::new(false)),
            alert_hook: Arc::new(Mutex::new(None)),
            state: Arc::new(Mutex::new(GraceWorkerInner {
                last_run_at: None,
                run_count: 0,
                last_summary: GracePassSummary::default(),
                stop_tx: None,
                handle: None,
            })),
        }
    }

    /// Attach an admin alert callback invoked whenever a pass emits Day-25 grace warnings
    /// or Day-30 auto-bans.
    pub fn with_alert_hook<F>(self, hook: F) -> Self
    where
        F: Fn(&GraceRunReport) + Send + Sync + 'static,
    {
        self.set_alert_hook(hook);
        self
    }

    pub fn set_alert_hook<F>(&self, hook: F)
    where
        F: Fn(&GraceRunReport) + Send + Sync + 'static,
    {
        if let Ok(mut g) = self.alert_hook.lock() {
            *g = Some(Arc::new(hook));
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn running_flag(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    /// Update live running state (useful when an external scheduler task drives `run_now()`).
    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::SeqCst);
    }

    pub fn start(&self) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if self.running.load(Ordering::SeqCst) {
            return;
        }
        let (tx, mut rx) = watch::channel(false);
        self.running.store(true, Ordering::SeqCst);
        st.stop_tx = Some(tx);
        let worker = self.clone();
        let interval = self.interval;
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // skip immediate tick
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let _ = worker.run_now().await;
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                }
            }
            worker.running.store(false, Ordering::SeqCst);
        });
        st.handle = Some(handle);
    }

    pub fn stop(&self) {
        let handle = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            self.running.store(false, Ordering::SeqCst);
            if let Some(tx) = st.stop_tx.take() {
                let _ = tx.send(true);
            }
            st.handle.take()
        };
        if let Some(h) = handle {
            h.abort();
        }
    }

    pub async fn run_now(&self) -> Result<GracePassSummary> {
        if let Err(e) = self
            .service
            .recover_stale_pending_redeem_orders(None, DEFAULT_STALE_PENDING_REDEEM_SECS)
            .await
        {
            tracing::warn!(error = %e, "GraceWorker stale pending redeem recovery failed");
        }
        let summary = self.service.run_grace_and_expiry_pass().await?;
        let now_iso = Utc::now().to_rfc3339();
        if let Ok(mut st) = self.state.lock() {
            st.last_run_at = Some(now_iso);
            st.run_count += 1;
            st.last_summary = summary.clone();
        }
        if !summary.day25_warnings.is_empty() || !summary.day30_banned.is_empty() {
            let hook = self.alert_hook.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = hook {
                cb(&summary);
            }
        }
        Ok(summary)
    }

    pub async fn run_now_report(&self) -> Result<GraceRunReport> {
        self.run_now().await
    }

    pub fn status(&self) -> GraceWorkerStatus {
        let running = self.running.load(Ordering::Relaxed);
        let Ok(st) = self.state.lock() else {
            return GraceWorkerStatus {
                running,
                interval_seconds: self.interval.as_secs(),
                ..Default::default()
            };
        };
        GraceWorkerStatus {
            running,
            interval_seconds: self.interval.as_secs(),
            last_run_at: st.last_run_at.clone(),
            run_count: st.run_count,
            last_summary: st.last_summary.clone(),
        }
    }

    pub fn stats(&self) -> GraceWorkerStats {
        self.status()
    }
}

pub(crate) async fn adjust_granules_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    req: &AdjustGranulesRequest,
    now_iso: &str,
) -> Result<(i64, bool, i64)> {
    let uid = req.emby_user_id.trim();
    let idem_key = req.idempotency_key.trim();
    if !idem_key.is_empty() {
        let existing: Option<(i64, i64)> = sqlx::query_as(
            "SELECT balance_after, amount_granules FROM wallet_transactions WHERE idempotency_key = ? LIMIT 1",
        )
        .bind(idem_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if let Some((bal, amt)) = existing {
            return Ok((bal, false, amt));
        }
    }

    let uname = if req.emby_user_name.trim().is_empty() {
        uid
    } else {
        req.emby_user_name.trim()
    };

    let existing_acct: Option<(String, i64)> = sqlx::query_as(
        "SELECT emby_user_name, granules FROM emby_user_accounts WHERE emby_user_id = ?",
    )
    .bind(uid)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| HexError::Other(e.to_string()))?;

    let (resolved_name, current_bal) = match existing_acct {
        Some((name, bal)) => (
            if !name.trim().is_empty() && req.emby_user_name.trim().is_empty() {
                name
            } else {
                uname.to_owned()
            },
            bal,
        ),
        None => {
            if req.delta < 0 && !req.allow_clamp_to_zero {
                return Err(HexError::InvalidInput("insufficient granules".into()));
            }
            sqlx::query(
                r#"INSERT OR IGNORE INTO emby_user_accounts
                   (emby_user_id, emby_user_name, display_name, granules, created_at, updated_at)
                   VALUES (?, ?, ?, 0, ?, ?)"#,
            )
            .bind(uid)
            .bind(uname)
            .bind(uname)
            .bind(now_iso)
            .bind(now_iso)
            .execute(&mut **tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            (uname.to_owned(), 0)
        }
    };

    let mut effective_delta = req.delta;
    if effective_delta < 0 {
        if req.allow_clamp_to_zero {
            if current_bal <= 0 {
                effective_delta = 0;
            } else if current_bal + effective_delta < 0 {
                effective_delta = -current_bal;
            }
        }
        if effective_delta < 0 {
            let need = -effective_delta;
            let res = sqlx::query(
                "UPDATE emby_user_accounts SET granules = granules - ?, updated_at = ? WHERE emby_user_id = ? AND granules >= ?",
            )
            .bind(need)
            .bind(now_iso)
            .bind(uid)
            .bind(need)
            .execute(&mut **tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if res.rows_affected() == 0 {
                return Err(HexError::InvalidInput("insufficient granules".into()));
            }
        }
    } else if effective_delta > 0 {
        sqlx::query(
            "UPDATE emby_user_accounts SET granules = granules + ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(effective_delta)
        .bind(now_iso)
        .bind(uid)
        .execute(&mut **tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
    }

    let (balance_after,): (i64,) =
        sqlx::query_as("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(uid)
            .fetch_one(&mut **tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

    let tx_id = format!("wtx_{}", Uuid::now_v7().simple());
    sqlx::query(
        r#"INSERT INTO wallet_transactions
           (id, emby_user_id, emby_user_name, amount_granules, balance_after, type,
            related_type, related_id, related_order_id, idempotency_key, note, operator, created_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(&tx_id)
    .bind(uid)
    .bind(&resolved_name)
    .bind(effective_delta)
    .bind(balance_after)
    .bind(req.tx_type.trim())
    .bind(req.related_type.trim())
    .bind(req.related_id.trim())
    .bind(req.related_order_id.trim())
    .bind(idem_key)
    .bind(req.note.trim())
    .bind(req.operator.trim())
    .bind(now_iso)
    .execute(&mut **tx)
    .await
    .map_err(|e| HexError::Other(e.to_string()))?;

    Ok((balance_after, true, effective_delta))
}

fn generate_invite_raw_token() -> String {
    let mut buf = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn normalize_coupon_code(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_uppercase();
    if trimmed.is_empty() {
        format!(
            "RP{}",
            Uuid::now_v7().simple().to_string()[..8].to_ascii_uppercase()
        )
    } else {
        trimmed
    }
}

/// Single source of truth for points discount calculation (Go `economy.QuotePointsDiscount`
/// parity), shared by economy preview (`quote_points_discount`), payment preview
/// (`preview_discount`), and payment checkout (`create_order`).
///
/// - When `cfg.enabled == false` or `cfg.max_points_discount_pct <= 0`, zero discount is applied.
/// - Guarantees `final_amount_cents >= 1` and `discount_cents <= original * max_discount_pct / 100`.
/// - When `user_balance` is `Some(bal)`, caps usable points by `bal` (authenticated preview and
///   checkout); when `None` (anonymous product preview), caps only by the policy percentage limit.
pub fn calculate_points_discount(
    cfg: &EconomySettings,
    original_amount_cents: i64,
    requested_points: i64,
    user_balance: Option<i64>,
) -> PointsDiscountQuote {
    let bal = user_balance.unwrap_or(0);
    let mut q = PointsDiscountQuote {
        enabled: cfg.enabled && cfg.max_points_discount_pct > 0,
        user_balance: bal,
        points_per_yuan: cfg.points_per_yuan,
        max_discount_pct: cfg.max_points_discount_pct,
        max_usable_points: 0,
        max_discount_cents: 0,
        applied_points: 0,
        discount_cents: 0,
        original_amount_cents,
        final_amount_cents: original_amount_cents,
        estimated_cashback: 0,
    };

    let has_balance = user_balance.is_none_or(|b| b > 0);
    if q.enabled && original_amount_cents > 1 && has_balance {
        let mut max_disc =
            (i128::from(original_amount_cents) * i128::from(cfg.max_points_discount_pct)) / 100;
        if max_disc >= i128::from(original_amount_cents) {
            max_disc = i128::from(original_amount_cents - 1);
        }
        if max_disc > 0 {
            let rate = i128::from(cfg.points_per_yuan.max(1));
            let max_pts_by_cap = (max_disc * rate) / 100;
            let mut max_usable = match user_balance {
                Some(b) => i128::from(b).min(max_pts_by_cap),
                None => max_pts_by_cap,
            };
            let mut max_disc_exact = (max_usable * 100) / rate;
            if max_disc_exact > 0 {
                max_usable = (max_disc_exact * rate + 99) / 100;
                if let Some(b) = user_balance
                    && max_usable > i128::from(b)
                {
                    max_usable = i128::from(b);
                    max_disc_exact = (max_usable * 100) / rate;
                }
            } else {
                max_usable = 0;
            }
            q.max_usable_points = max_usable.min(i128::from(i64::MAX)) as i64;
            q.max_discount_cents = max_disc_exact.min(i128::from(i64::MAX)) as i64;

            if requested_points > 0 && max_usable > 0 {
                let mut use_pts = i128::from(requested_points).min(max_usable);
                let mut disc = (use_pts * 100) / rate;
                if disc > 0 {
                    use_pts = (disc * rate + 99) / 100;
                    if use_pts > max_usable {
                        use_pts = max_usable;
                        disc = (use_pts * 100) / rate;
                    }
                    q.applied_points = use_pts.min(i128::from(i64::MAX)) as i64;
                    q.discount_cents = disc.min(i128::from(i64::MAX)) as i64;
                    q.final_amount_cents = (original_amount_cents - q.discount_cents).max(1);
                }
            }
        }
    }

    if cfg.enabled && cfg.cashback_rate_pct > 0 && q.final_amount_cents > 0 {
        let cb = (i128::from(q.final_amount_cents)
            * i128::from(cfg.points_per_yuan)
            * i128::from(cfg.cashback_rate_pct))
            / 10_000;
        q.estimated_cashback = cb.min(i128::from(i64::MAX)) as i64;
    }
    q
}

fn validate_shop_item_fields(item: &PointsShopItemRow) -> Result<(String, &'static str)> {
    let name = item.name.trim();
    if name.is_empty() || item.cost_granules < 0 {
        return Err(HexError::InvalidInput(
            "商品名称不能为空且积分消耗不能为负".into(),
        ));
    }
    let item_type = match item.item_type.trim() {
        ITEM_TYPE_RENEW_DAYS => ITEM_TYPE_RENEW_DAYS,
        ITEM_TYPE_IP_BOOST_TEMP => ITEM_TYPE_IP_BOOST_TEMP,
        ITEM_TYPE_IP_BOOST_PERM | "ip_boost" => ITEM_TYPE_IP_BOOST_PERM,
        ITEM_TYPE_GROUP_TRIAL => ITEM_TYPE_GROUP_TRIAL,
        ITEM_TYPE_UNBAN_PACK => ITEM_TYPE_UNBAN_PACK,
        ITEM_TYPE_INVITE_CODE => ITEM_TYPE_INVITE_CODE,
        other => {
            return Err(HexError::InvalidInput(format!(
                "不支持的积分商品类型: {other}"
            )));
        }
    };
    Ok((name.to_owned(), item_type))
}

pub(crate) async fn enable_emby_user_with_retry(
    client: &EmbyHttpClient,
    user_id: &str,
) -> Result<()> {
    match client.set_user_disabled(user_id, false).await {
        Ok(()) => Ok(()),
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(50)).await;
            client.set_user_disabled(user_id, false).await
        }
    }
}

fn local_date_string(dt: DateTime<Local>) -> String {
    dt.format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, NaiveTime, TimeZone};
    use hexgate_db::Database;

    fn local_day_start_utc(dt: DateTime<Local>) -> DateTime<Utc> {
        let naive = dt.date_naive().and_time(NaiveTime::MIN);
        Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|| dt.with_timezone(&Utc))
    }

    #[tokio::test]
    async fn p2_12_grace_period_boundary_strictly_requires_expires_at_before_today_start() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        // Pin `now_local` to 14:30:00 local time so `today_start` is strictly earlier than `now`.
        let naive_now = NaiveDate::from_ymd_opt(2026, 12, 26)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        let now_local = Local.from_local_datetime(&naive_now).earliest().unwrap();
        let today_start_utc = local_day_start_utc(now_local);

        let before_today_start = (today_start_utc - ChronoDuration::seconds(1)).to_rfc3339();
        let exact_today_start = today_start_utc.to_rfc3339();
        let earlier_today = (today_start_utc + ChronoDuration::hours(2)).to_rfc3339();

        for (uid, uname, exp) in [
            ("u-before", "before", &before_today_start),
            ("u-exact", "exact", &exact_today_start),
            ("u-same-day", "sameday", &earlier_today),
        ] {
            eco.ensure_user_account(uid, uname).await.unwrap();
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, granules = 100, expires_at = ? WHERE emby_user_id = ?",
            )
            .bind(exp)
            .bind(uid)
            .execute(store.pool())
            .await
            .unwrap();
        }

        let cfg = EconomySettings::default();
        let sum = eco
            .run_grace_and_expiry_pass_at(&cfg, now_local)
            .await
            .unwrap();

        // Only `u-before` (expires_at < todayStart) may be deducted!
        assert_eq!(sum.expired_scanned, 1);
        assert_eq!(sum.grace_deducted, 1);
        assert_eq!(sum.auto_banned, 0);

        let before_acct = eco.ensure_user_account("u-before", "before").await.unwrap();
        let before_grace_days: i64 = sqlx::query_scalar(
            "SELECT grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-before'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(before_acct.granules, 100 - cfg.daily_grace_cost);
        assert_eq!(before_grace_days, 1);

        let exact_acct = eco.ensure_user_account("u-exact", "exact").await.unwrap();
        let exact_grace_days: i64 = sqlx::query_scalar(
            "SELECT grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-exact'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            exact_acct.granules, 100,
            "expires_at == todayStart must NOT trigger grace deduction"
        );
        assert_eq!(exact_grace_days, 0);

        let same_day_acct = eco
            .ensure_user_account("u-same-day", "sameday")
            .await
            .unwrap();
        let same_day_grace_days: i64 = sqlx::query_scalar(
            "SELECT grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-same-day'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            same_day_acct.granules, 100,
            "expires_at earlier on today's local date (>= todayStart) must NOT trigger grace deduction"
        );
        assert_eq!(same_day_grace_days, 0);
    }

    #[tokio::test]
    async fn p1_34_economy_disabled_blocks_shop_and_coupon_and_allows_zero_cost_free_item() {
        let db = Database::open_in_memory().await.unwrap();
        let eco = EconomyService::new(db.store());

        eco.ensure_user_account("u-p134", "alice").await.unwrap();
        eco.admin_airdrop(&["u-p134".into()], 200, "seed", "admin")
            .await
            .unwrap();
        eco.seed_default_shop_items().await.unwrap();
        eco.create_coupon("PROMO10", "Promo", "admin", "", 10, 5, "test")
            .await
            .unwrap();

        // Disable economy -> BOTH shop redemption and coupon claim must be rejected
        eco.save_economy_settings(&EconomySettings {
            enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();

        let err_shop = eco
            .redeem_shop_item_by_id("u-p134", "shop_renew_7d")
            .await
            .unwrap_err();
        assert!(err_shop.to_string().contains("积分系统暂未开启"));

        let err_cpn = eco.claim_coupon("u-p134", "PROMO10").await.unwrap_err();
        assert!(err_cpn.to_string().contains("积分系统暂未开启"));

        // Re-enable economy and create a 0-granule free shop item
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.ensure_user_account("u-zero", "zero_bal").await.unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_free_gift".into(),
            name: "免费体验3天".into(),
            description: "0积分免费福利".into(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 0,
            duration_days: 3,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 3,
            stock: 2,
            sold: 0,
            per_user_limit: 1,
            badge: "免费".into(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        // User with 0 granules can redeem 0-cost free item and receives entitlement
        let (order, bal) = eco
            .redeem_shop_item_by_id("u-zero", "shop_free_gift")
            .await
            .unwrap();
        assert_eq!(order.cost_granules, 0);
        assert_eq!(bal, 0);
        let acct = eco.ensure_user_account("u-zero", "zero_bal").await.unwrap();
        assert!(acct.expires_at.is_some());

        // Per-user limit still enforced on 0-cost free items
        assert!(
            eco.redeem_shop_item_by_id("u-zero", "shop_free_gift")
                .await
                .is_err()
        );

        // Coupon claim works again once re-enabled
        let claimed = eco.claim_coupon("u-zero", "PROMO10").await.unwrap();
        assert_eq!(claimed.reward_granules, 10);
    }

    #[tokio::test]
    async fn d5_p1_7_unban_pack_emby_failure_refunds_points_and_keeps_ban_active() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fail_policy = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_policy.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail_now = fail_flag.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                            if fail_now {
                                ("500 Internal Server Error", r#"{"error":"emby down"}"#)
                            } else {
                                ("204 No Content", "")
                            }
                        } else {
                            (
                                "200 OK",
                                r#"{"Id":"u-unban-fail","Policy":{"IsDisabled":true}}"#,
                            )
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.seed_default_shop_items().await.unwrap();

        eco.ensure_user_account("u-unban-fail", "grace_victim")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-unban-fail".into()], 200, "seed", "admin")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace exhausted', ?, ?, NULL)",
        )
        .bind("u-unban-fail")
        .bind("grace_victim")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // 1. Emby POST /Policy fails -> redeem MUST error, refund points, and keep ban active
        let err = eco
            .redeem_shop_item_by_id("u-unban-fail", "shop_unban_pack")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("积分已退回"));
        assert_eq!(
            eco.get_user_balance("u-unban-fail").await.unwrap(),
            200,
            "deducted points must be refunded when Emby re-enable fails"
        );
        let (ban_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = ? AND reason = ?",
        )
        .bind("u-unban-fail")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ban_active, 1, "ban must stay active when Emby fails");
        let (active_order_cnt,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM points_redeem_orders WHERE emby_user_id = ? AND item_id = 'shop_unban_pack' AND status <> 'failed'",
        )
        .bind("u-unban-fail")
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active_order_cnt, 0);
        let (failed_order_cnt,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM points_redeem_orders WHERE emby_user_id = ? AND item_id = 'shop_unban_pack' AND status = 'failed'",
        )
        .bind("u-unban-fail")
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            failed_order_cnt, 1,
            "rolled-back unban_pack order must be retained as 'failed' audit row"
        );

        // 2. Once Emby recovers, retrying unban_pack succeeds, deducts points, and clears ban
        fail_policy.store(false, Ordering::SeqCst);
        let (order, bal_after) = eco
            .redeem_shop_item_by_id("u-unban-fail", "shop_unban_pack")
            .await
            .unwrap();
        assert_eq!(order.item_type, ITEM_TYPE_UNBAN_PACK);
        assert_eq!(bal_after, 200 - order.cost_granules);
        let (ban_active_after,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = ? AND reason = ?",
        )
        .bind("u-unban-fail")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ban_active_after, 0);

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p1_7_concurrent_self_unban_and_unban_pack_stock_and_per_user_limit() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            unban_cost: 50,
            unban_buffer_days: 3,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        let past_exp = (Utc::now() - ChronoDuration::days(5)).to_rfc3339();

        // 1. Concurrent `self_unban` on same grace-banned user -> strictly 1 succeeds, charged once
        eco.ensure_user_account("u-race", "race_user")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-race".into()], 500, "seed", "admin")
            .await
            .unwrap();
        sqlx::query("UPDATE emby_user_accounts SET expires_at = ? WHERE emby_user_id = ?")
            .bind(&past_exp)
            .bind("u-race")
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, 'race_user', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind("u-race")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let svc = eco.clone();
            handles.push(tokio::spawn(
                async move { svc.self_unban("u-race", 50).await },
            ));
        }
        let mut ok_count = 0usize;
        for h in handles {
            if h.await.unwrap().is_ok() {
                ok_count += 1;
            }
        }
        assert_eq!(
            ok_count, 1,
            "concurrent self_unban must succeed at most once"
        );
        assert_eq!(
            eco.get_user_balance("u-race").await.unwrap(),
            450,
            "points must be deducted strictly once (no double charge)"
        );

        // 2. Concurrent `redeem_unban_pack` across 6 distinct grace-banned users with stock=2
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_unban_limited".into(),
            name: "限量解封包".into(),
            description: "stock=2".into(),
            item_type: ITEM_TYPE_UNBAN_PACK.into(),
            cost_granules: 40,
            duration_days: 3,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 2,
            sold: 0,
            per_user_limit: 1,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        let mut stock_handles = Vec::new();
        for i in 0..6 {
            let uid = format!("u-stock-{i}");
            eco.ensure_user_account(&uid, &uid).await.unwrap();
            eco.admin_airdrop(std::slice::from_ref(&uid), 100, "seed", "admin")
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(&uid)
            .bind(&uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
            let svc = eco.clone();
            stock_handles.push(tokio::spawn(async move {
                svc.redeem_shop_item_by_id(&uid, "shop_unban_limited").await
            }));
        }
        let mut stock_ok = 0usize;
        for h in stock_handles {
            if h.await.unwrap().is_ok() {
                stock_ok += 1;
            }
        }
        assert_eq!(stock_ok, 2, "unban_pack stock=2 must never oversell");
        let (sold,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_unban_limited'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold, 2);

        // 3. Re-banning one of the winners and trying again MUST be blocked by per_user_limit=1
        let (winner_uid,): (String,) = sqlx::query_as(
            "SELECT emby_user_id FROM points_redeem_orders WHERE item_id = 'shop_unban_limited' AND status = 'done' LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        sqlx::query("UPDATE points_shop_items SET stock = 10 WHERE id = 'shop_unban_limited'")
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_ban_states SET active = 1, cleared_at = NULL WHERE emby_user_id = ?",
        )
        .bind(&winner_uid)
        .execute(store.pool())
        .await
        .unwrap();
        let limit_err = eco
            .redeem_shop_item_by_id(&winner_uid, "shop_unban_limited")
            .await
            .unwrap_err();
        assert!(limit_err.to_string().contains("per-user redemption limit"));
    }

    #[tokio::test]
    async fn d5_p1_8_economy_propagates_emby_reenable_errors_without_clearing_ban() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                            (
                                "500 Internal Server Error",
                                r#"{"error":"emby unreachable"}"#,
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"Id":"u-locked","Policy":{"IsDisabled":true}}"#,
                            )
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.seed_default_shop_items().await.unwrap();

        eco.ensure_user_account("u-locked", "locked_user")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-locked".into()], 300, "seed", "admin")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, 'locked_user', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind("u-locked")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // 1. Shop renew_days MUST fail when Emby set_user_disabled(false) fails, without deducting points or clearing ban
        let shop_err = eco
            .redeem_shop_item_by_id("u-locked", "shop_renew_7d")
            .await
            .unwrap_err();
        assert!(shop_err.to_string().contains("恢复 Emby 账号失败"));
        assert_eq!(eco.get_user_balance("u-locked").await.unwrap(), 300);
        let (active_after_shop,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = ? AND reason = ?",
        )
        .bind("u-locked")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active_after_shop, 1);

        // 2. D5-P2-2: on_order_fulfilled logs warning & keeps residual grace ban active when
        //    Emby re-enable fails, without blocking idempotent cashback settlement.
        let hook_res = eco
            .on_order_fulfilled("ord-fail-1", "u-locked", "locked_user", 1500)
            .await
            .unwrap();
        assert!(!hook_res.auto_unbanned);
        assert!(
            hook_res.cashback_granules > 0,
            "cashback must still be settled even if residual grace unban Emby call fails"
        );
        let (active_after_hook,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = ? AND reason = ?",
        )
        .bind("u-locked")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active_after_hook, 1);

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p2_2_expiry_scans_not_starved_by_many_non_expired_rows() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.ensure_user_account("u-scan", "scanner").await.unwrap();

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let future_exp = (now + ChronoDuration::days(30)).to_rfc3339();
        let past_exp = (now - ChronoDuration::days(2)).to_rfc3339();

        // 1. Seed 20 non-expired user coupons + 1 expired coupon sorting AFTER them; limit=5 must STILL refund it
        for i in 0..20 {
            sqlx::query(
                r#"INSERT INTO points_coupons
                   (id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode,
                    total_granules, remaining_granules, per_claim_granules, max_claims, claimed_count,
                    expires_at, enabled, note, created_at, updated_at)
                   VALUES (?, ?, 'future', 'user', 'u-scan', 'scanner', 'fixed', 10, 10, 10, 1, 0, ?, 1, '', ?, ?)"#,
            )
            .bind(format!("cpn_a_{i:03}"))
            .bind(format!("FUT{i:03}"))
            .bind(&future_exp)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO points_coupons
               (id, code, title, creator_type, creator_emby_user_id, creator_name, split_mode,
                total_granules, remaining_granules, per_claim_granules, max_claims, claimed_count,
                expires_at, enabled, note, created_at, updated_at)
               VALUES ('cpn_z_expired', 'EXP999', 'expired', 'user', 'u-scan', 'scanner', 'fixed', 25, 25, 25, 1, 0, ?, 1, '', ?, ?)"#,
        )
        .bind(&past_exp)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let refunded = eco.refund_expired_coupons(5).await.unwrap();
        assert_eq!(
            refunded, 1,
            "expired coupon beyond limit non-expired rows must not be starved"
        );
        assert_eq!(eco.get_user_balance("u-scan").await.unwrap(), 25);

        // 2. Seed 120 non-expired active temp perks + 1 expired active perk sorting AFTER them; grace pass must revert it
        sqlx::query("UPDATE emby_user_accounts SET ip_threshold = 5 WHERE emby_user_id = 'u-scan'")
            .execute(store.pool())
            .await
            .unwrap();
        for i in 0..120 {
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, 'u-scan', 'scanner', 'item_boost', 'boost', ?, 10, ?, '', '{}', ?, '{"ip_delta":1}', ?, ?)"#,
            )
            .bind(format!("ord_a_{i:03}"))
            .bind(ITEM_TYPE_IP_BOOST_TEMP)
            .bind(REDEEM_STATUS_ACTIVE)
            .bind(&future_exp)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES ('ord_z_expired', 'u-scan', 'scanner', 'item_boost', 'boost', ?, 10, ?, '', '{}', ?, '{"ip_delta":2}', ?, ?)"#,
        )
        .bind(ITEM_TYPE_IP_BOOST_TEMP)
        .bind(REDEEM_STATUS_ACTIVE)
        .bind(&past_exp)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let sum = eco.run_grace_and_expiry_pass().await.unwrap();
        assert_eq!(
            sum.temp_perks_reverted, 1,
            "expired temp perk beyond 100 active non-expired rows must not be starved"
        );
        let (ip_after,): (i64,) = sqlx::query_as(
            "SELECT ip_threshold FROM emby_user_accounts WHERE emby_user_id = 'u-scan'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ip_after, 3);
    }

    #[tokio::test]
    async fn d5_p1_1_renew_days_grace_unban_three_phase_rollback_and_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fail_policy = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_policy.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail_now = fail_flag.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                            if fail_now {
                                ("500 Internal Server Error", r#"{"error":"emby down"}"#)
                            } else {
                                ("204 No Content", "")
                            }
                        } else {
                            (
                                "200 OK",
                                r#"{"Id":"u-renew-ban","Policy":{"IsDisabled":true}}"#,
                            )
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_renew_limited".into(),
            name: "7天续费限量卡".into(),
            description: "stock=2".into(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 100,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 2,
            sold: 0,
            per_user_limit: 1,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        eco.ensure_user_account("u-renew-ban", "grace_renewer")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-renew-ban".into()], 300, "seed", "admin")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        let past_exp = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 30 WHERE emby_user_id = ?",
        )
        .bind(&past_exp)
        .bind("u-renew-ban")
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, 'grace_renewer', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind("u-renew-ban")
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // 1. Emby enable fails -> full refund, stock rolled back, order marked 'failed', ban stays active, expiry unchanged
        let err = eco
            .redeem_shop_item_by_id("u-renew-ban", "shop_renew_limited")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("恢复 Emby 账号失败"));
        assert_eq!(eco.get_user_balance("u-renew-ban").await.unwrap(), 300);
        let (sold_after_fail,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_renew_limited'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_fail, 0, "sold must roll back on Emby failure");
        let (order_status,): (String,) = sqlx::query_as(
            "SELECT status FROM points_redeem_orders WHERE emby_user_id = 'u-renew-ban' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(order_status, REDEEM_STATUS_FAILED);
        let (ban_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-renew-ban' AND reason = ?",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ban_active, 1, "ban must remain active on Emby failure");
        let (exp_after_fail,): (Option<String>,) = sqlx::query_as(
            "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-renew-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(exp_after_fail.as_deref(), Some(past_exp.as_str()));

        // 2. Emby recovers -> retry succeeds (failed order did not consume per_user_limit),
        //    points deducted, sold == 1, expiry extended, grace reset, ban cleared, order 'done'
        fail_policy.store(false, Ordering::SeqCst);
        let (order, bal_after) = eco
            .redeem_shop_item_by_id("u-renew-ban", "shop_renew_limited")
            .await
            .unwrap();
        assert_eq!(order.status, REDEEM_STATUS_DONE);
        assert_eq!(bal_after, 200);
        let (sold_after_ok,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_renew_limited'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_ok, 1);
        let (ban_active_ok,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-renew-ban' AND reason = ?",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ban_active_ok, 0, "ban must be cleared after Emby re-enable");
        let (exp_after_ok, grace_after_ok): (Option<String>, i64) = sqlx::query_as(
            "SELECT expires_at, grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-renew-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        let parsed_exp = hexgate_db::parse_compat_timestamp(exp_after_ok.as_deref().unwrap())
            .expect("valid renewed expires_at");
        assert!(parsed_exp > Utc::now() + ChronoDuration::days(6));
        assert_eq!(grace_after_ok, 0);

        // 3. Unconfigured Emby client on grace-banned renew_days MUST also rollback cleanly
        let eco_no_emby = EconomyService::new(store.clone());
        sqlx::query(
            "UPDATE emby_user_ban_states SET active = 1, cleared_at = NULL WHERE emby_user_id = 'u-renew-ban' AND reason = ?",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE points_shop_items SET per_user_limit = 5 WHERE id = 'shop_renew_limited'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let no_emby_err = eco_no_emby
            .redeem_shop_item_by_id("u-renew-ban", "shop_renew_limited")
            .await
            .unwrap_err();
        assert!(no_emby_err.to_string().contains("未配置 Emby 客户端"));
        assert_eq!(
            eco_no_emby.get_user_balance("u-renew-ban").await.unwrap(),
            200
        );
        let (sold_after_no_emby,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_renew_limited'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_no_emby, 1);

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p2_1_shop_item_save_validation_soft_delete_and_group_trial_checks() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let base_item = PointsShopItemRow {
            id: String::new(),
            name: "测试商品".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 10,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 5,
            sold: 0,
            per_user_limit: 0,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        };

        // 1. Empty name rejected
        let mut bad_name = base_item.clone();
        bad_name.name = "   ".into();
        assert!(matches!(
            eco.save_shop_item(&bad_name).await,
            Err(HexError::InvalidInput(_))
        ));

        // 2. Negative cost rejected, zero cost allowed
        let mut neg_cost = base_item.clone();
        neg_cost.cost_granules = -1;
        assert!(matches!(
            eco.save_shop_item(&neg_cost).await,
            Err(HexError::InvalidInput(_))
        ));
        let mut zero_cost = base_item.clone();
        zero_cost.cost_granules = 0;
        let zero_id = eco.save_shop_item(&zero_cost).await.unwrap();
        assert!(!zero_id.is_empty());

        // 3. Invalid item_type rejected
        let mut bad_type = base_item.clone();
        bad_type.item_type = "bogus_type".into();
        assert!(matches!(
            eco.save_shop_item(&bad_type).await,
            Err(HexError::InvalidInput(_))
        ));

        // 4. Soft-deleted item CANNOT be overwritten or resurrected via save_shop_item or update_shop_item
        eco.delete_shop_item(&zero_id).await.unwrap();
        let mut resurrect = zero_cost.clone();
        resurrect.id = zero_id.clone();
        resurrect.name = "Resurrected".into();
        assert!(matches!(
            eco.save_shop_item(&resurrect).await,
            Err(HexError::NotFound(_))
        ));
        assert!(matches!(
            eco.update_shop_item(&resurrect).await,
            Err(HexError::NotFound(_))
        ));
        let mut missing_update = base_item.clone();
        missing_update.id = "does_not_exist".into();
        assert!(matches!(
            eco.update_shop_item(&missing_update).await,
            Err(HexError::NotFound(_))
        ));

        // 5. group_trial redemption pre-validates group_id, duration_days > 0, and emby_user_groups existence
        eco.ensure_user_account("u-grp", "trial_user")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-grp".into()], 200, "seed", "admin")
            .await
            .unwrap();

        let empty_grp_id = eco
            .save_shop_item(&PointsShopItemRow {
                item_type: ITEM_TYPE_GROUP_TRIAL.into(),
                group_id: "   ".into(),
                duration_days: 7,
                cost_granules: 50,
                ..base_item.clone()
            })
            .await
            .unwrap();
        assert!(matches!(
            eco.redeem_shop_item_by_id("u-grp", &empty_grp_id).await,
            Err(HexError::InvalidInput(_))
        ));

        let zero_days_id = eco
            .save_shop_item(&PointsShopItemRow {
                item_type: ITEM_TYPE_GROUP_TRIAL.into(),
                group_id: "grp_missing".into(),
                duration_days: 0,
                cost_granules: 50,
                ..base_item.clone()
            })
            .await
            .unwrap();
        assert!(matches!(
            eco.redeem_shop_item_by_id("u-grp", &zero_days_id).await,
            Err(HexError::InvalidInput(_))
        ));

        let missing_grp_id = eco
            .save_shop_item(&PointsShopItemRow {
                item_type: ITEM_TYPE_GROUP_TRIAL.into(),
                group_id: "grp_missing".into(),
                duration_days: 7,
                cost_granules: 50,
                ..base_item.clone()
            })
            .await
            .unwrap();
        assert!(matches!(
            eco.redeem_shop_item_by_id("u-grp", &missing_grp_id).await,
            Err(HexError::InvalidInput(_))
        ));

        // None of the rejected group_trial attempts deducted points or incremented sold
        assert_eq!(eco.get_user_balance("u-grp").await.unwrap(), 200);
        let (sold_sum,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(sold), 0) FROM points_shop_items WHERE id IN (?, ?, ?)",
        )
        .bind(&empty_grp_id)
        .bind(&zero_days_id)
        .bind(&missing_grp_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(sold_sum, 0);

        // Once the target group exists, redemption succeeds and deducts 50 granules
        sqlx::query(
            "INSERT INTO emby_user_groups (id, name, created_at, updated_at) VALUES ('grp_missing', 'VIP Trial', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let (ord, bal) = eco
            .redeem_shop_item_by_id("u-grp", &missing_grp_id)
            .await
            .unwrap();
        assert_eq!(ord.status, REDEEM_STATUS_ACTIVE);
        assert_eq!(bal, 150);
    }

    #[tokio::test]
    async fn d5_p1_1a_renew_days_phase3_aborts_and_rolls_back_when_ban_reason_changed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pool_for_server = store.pool().clone();
        let re_disabled_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let re_disabled_counter = re_disabled_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let pool = pool_for_server.clone();
                let re_disabled_counter = re_disabled_counter.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut content_len: Option<usize> = None;
                    let mut header_end: Option<usize> = None;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..end]);
                            content_len = hdr.lines().find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            });
                        }
                        if let Some(end) = header_end {
                            let needed = end + content_len.unwrap_or(0);
                            if raw.len() >= needed {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) = if first_line.starts_with("POST ")
                        && first_line.contains("/Policy")
                    {
                        if req.contains("\"IsDisabled\":false") {
                            // Simulate admin upgrading the ban to a manual/risk ban during Phase 2.
                            let _ = sqlx::query(
                                "UPDATE emby_user_ban_states SET reason = 'manual_admin_ban' WHERE emby_user_id = 'u-race'",
                            )
                            .execute(&pool)
                            .await;
                        } else if req.contains("\"IsDisabled\":true") {
                            re_disabled_counter.fetch_add(1, Ordering::SeqCst);
                        }
                        ("204 No Content", "")
                    } else {
                        ("200 OK", r#"{"Id":"u-race","Policy":{"IsDisabled":true}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_renew_race".into(),
            name: "7天续费".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 100,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 5,
            sold: 0,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        eco.ensure_user_account("u-race", "race_user")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-race".into()], 250, "seed", "admin")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        let past_exp = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 0, expires_at = ?, grace_deducted_days = 30 WHERE emby_user_id = 'u-race'",
        )
        .bind(&past_exp)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-race', 'race_user', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let err = eco
            .redeem_shop_item_by_id("u-race", "shop_renew_race")
            .await
            .unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));
        assert!(err.to_string().contains("账号封禁状态已变更"));

        // Local account MUST stay disabled and expiry unchanged.
        let (enabled, exp_after): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-race'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!enabled, "emby_user_accounts.enabled must remain 0");
        assert_eq!(exp_after.as_deref(), Some(past_exp.as_str()));

        // Points refunded, stock restored, order marked failed, and Emby re-disabled.
        assert_eq!(eco.get_user_balance("u-race").await.unwrap(), 250);
        let (sold,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_renew_race'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold, 0);
        let (status,): (String,) = sqlx::query_as(
            "SELECT status FROM points_redeem_orders WHERE emby_user_id = 'u-race' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(status, REDEEM_STATUS_FAILED);
        assert!(
            re_disabled_calls.load(Ordering::SeqCst) >= 1,
            "should best-effort re-disable Emby user when non-grace ban is active"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p1_1b_recover_stale_pending_redeem_orders_idempotent_rollback_and_finalize() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.contains("/Users/u-fin") {
                        r#"{"Id":"u-fin","Name":"fin_user","Policy":{"IsDisabled":false}}"#
                    } else {
                        r#"{"Id":"u-rb","Name":"rb_user","Policy":{"IsDisabled":true}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let emby_cli = EmbyHttpClient::new(&format!("http://{addr}"), "test-key");
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_pending_test".into(),
            name: "7天续费".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 120,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 10,
            sold: 3,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        eco.ensure_user_account("u-rb", "rb_user").await.unwrap();
        eco.ensure_user_account("u-fin", "fin_user").await.unwrap();
        eco.ensure_user_account("u-fresh", "fresh_user")
            .await
            .unwrap();
        let now = Utc::now();
        let stale_ts = (now - ChronoDuration::seconds(600)).to_rfc3339();
        let fresh_ts = (now - ChronoDuration::seconds(30)).to_rfc3339();
        let now_iso = now.to_rfc3339();

        // Seed grace bans for u-rb and u-fin.
        for (uid, uname) in [("u-rb", "rb_user"), ("u-fin", "fin_user")] {
            sqlx::query("UPDATE emby_user_accounts SET enabled = 0 WHERE emby_user_id = ?")
                .bind(uid)
                .execute(store.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uname)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Insert 3 pending orders:
        // 1) rdm_stale_rb (stale, remote still disabled -> rollback + refund 120 + sold-1)
        // 2) rdm_stale_fin (stale, remote already enabled + local grace ban -> finalize done)
        // 3) rdm_fresh (not stale -> untouched)
        for (oid, uid, uname, ts) in [
            ("rdm_stale_rb", "u-rb", "rb_user", &stale_ts),
            ("rdm_stale_fin", "u-fin", "fin_user", &stale_ts),
            ("rdm_fresh", "u-fresh", "fresh_user", &fresh_ts),
        ] {
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, 'shop_pending_test', '7天续费', ?, 120, ?, '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(uname)
            .bind(ITEM_TYPE_RENEW_DAYS)
            .bind(REDEEM_STATUS_PENDING)
            .bind(ts)
            .bind(ts)
            .execute(store.pool())
            .await
            .unwrap();
        }

        let recovered_first = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(recovered_first, 2);

        // Verify rollback order: refunded 120, status = failed, sold decremented 3 -> 2.
        assert_eq!(eco.get_user_balance("u-rb").await.unwrap(), 120);
        let (st_rb,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_stale_rb'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(st_rb, REDEEM_STATUS_FAILED);
        let (sold_after,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_pending_test'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after, 2);

        // Verify finalize order: status = done, ban cleared, account enabled & extended.
        let (st_fin,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_stale_fin'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(st_fin, REDEEM_STATUS_DONE);
        let (fin_enabled,): (bool,) =
            sqlx::query_as("SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-fin'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(fin_enabled);
        let (fin_ban_active,): (i64,) =
            sqlx::query_as("SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-fin'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(fin_ban_active, 0);

        // Fresh pending order untouched.
        let (st_fresh,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_fresh'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(st_fresh, REDEEM_STATUS_PENDING);

        // Re-running recovery is idempotent (0 recovered, balance unchanged).
        let recovered_second = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(recovered_second, 0);
        assert_eq!(eco.get_user_balance("u-rb").await.unwrap(), 120);

        // Even if status were manually forced back to 'pending', idempotency key prevents double refund.
        sqlx::query("UPDATE points_redeem_orders SET status = 'pending' WHERE id = 'rdm_stale_rb'")
            .execute(store.pool())
            .await
            .unwrap();
        let _ = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(
            eco.get_user_balance("u-rb").await.unwrap(),
            120,
            "idempotency_key redeem_pending_refund:{{order_id}} must prevent duplicate credit"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p1_2_partial_then_full_refund_never_exceeds_100_percent() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 10,
            invite_first_pay_pct: 10,
            ..Default::default()
        })
        .await
        .unwrap();

        eco.ensure_user_account("u-inviter", "inviter")
            .await
            .unwrap();
        eco.ensure_user_account("u-buyer", "buyer").await.unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET inviter_emby_user_id = 'u-inviter' WHERE emby_user_id = 'u-buyer'",
        )
        .execute(store.pool())
        .await
        .unwrap();

        // Buyer starts with 500 granules, pays 10000 cents (100 yuan) -> cashback 100, inviter rebate 100.
        // Assume 100 granules were held as points discount on the order.
        eco.admin_airdrop(&["u-buyer".into()], 500, "seed", "admin")
            .await
            .unwrap();
        let ful = eco
            .on_order_fulfilled("ord-split-1", "u-buyer", "buyer", 10_000)
            .await
            .unwrap();
        assert_eq!(ful.cashback_granules, 100);
        assert_eq!(ful.invite_rebate_granules, 100);
        assert_eq!(eco.get_user_balance("u-buyer").await.unwrap(), 600);
        assert_eq!(eco.get_user_balance("u-inviter").await.unwrap(), 100);

        // Batch 1: 40% partial refund (4000 / 10000 cents, full_refund = false)
        eco.on_order_refunded(&OrderRefundedPointsEvent {
            refund_id: "rf-1".into(),
            order_id: "ord-split-1".into(),
            emby_user_id: "u-buyer".into(),
            emby_user_name: "buyer".into(),
            order_amount_cents: 10_000,
            refund_amount_cents: 4_000,
            full_refund: false,
            points_used: 100,
            points_held: true,
            cashback_granules: 100,
        })
        .await
        .unwrap();
        // Buyer: +40 points refunded, -40 cashback clawed back -> still 600. Inviter: 100 - 40 = 60.
        assert_eq!(eco.get_user_balance("u-buyer").await.unwrap(), 600);
        assert_eq!(eco.get_user_balance("u-inviter").await.unwrap(), 60);

        // Batch 2: Remaining 60% refund completes full refund (6000 / 10000 cents, full_refund = true)
        eco.on_order_refunded(&OrderRefundedPointsEvent {
            refund_id: "rf-2".into(),
            order_id: "ord-split-1".into(),
            emby_user_id: "u-buyer".into(),
            emby_user_name: "buyer".into(),
            order_amount_cents: 10_000,
            refund_amount_cents: 6_000,
            full_refund: true,
            points_used: 100,
            points_held: true,
            cashback_granules: 100,
        })
        .await
        .unwrap();

        let (total_pts_refunded,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(amount_granules), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-split-1'",
        )
        .bind(TX_TYPE_ORDER_POINTS_REFUND)
        .fetch_one(store.pool())
        .await
        .unwrap();
        let (total_cashback_clawed,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-split-1'",
        )
        .bind(TX_TYPE_CASHBACK_CLAWBACK)
        .fetch_one(store.pool())
        .await
        .unwrap();
        let (total_invite_clawed,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-split-1'",
        )
        .bind(TX_TYPE_INVITE_REBATE_CLAWBACK)
        .fetch_one(store.pool())
        .await
        .unwrap();

        assert_eq!(
            total_pts_refunded, 100,
            "40% + 60% must refund exactly 100% points"
        );
        assert_eq!(
            total_cashback_clawed, 100,
            "40% + 60% must claw back exactly 100% cashback"
        );
        assert_eq!(
            total_invite_clawed, 100,
            "40% + 60% must claw back exactly 100% invite rebate"
        );
        assert_eq!(eco.get_user_balance("u-inviter").await.unwrap(), 0);

        // Extra duplicate full_refund call with a new refund_id must do nothing (0 remaining).
        eco.on_order_refunded(&OrderRefundedPointsEvent {
            refund_id: "rf-3".into(),
            order_id: "ord-split-1".into(),
            emby_user_id: "u-buyer".into(),
            emby_user_name: "buyer".into(),
            order_amount_cents: 10_000,
            refund_amount_cents: 10_000,
            full_refund: true,
            points_used: 100,
            points_held: true,
            cashback_granules: 100,
        })
        .await
        .unwrap();
        let (pts_after_extra,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(amount_granules), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-split-1'",
        )
        .bind(TX_TYPE_ORDER_POINTS_REFUND)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(pts_after_extra, 100);
    }

    #[tokio::test]
    async fn wave22_a1_recover_stale_pending_defers_on_transient_emby_error_and_recovers_after_reconnect()
     {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let emby_down = Arc::new(AtomicBool::new(true));
        let emby_down_srv = emby_down.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let down = emby_down_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) = if down.load(Ordering::SeqCst) {
                        ("502 Bad Gateway", r#"{"error":"emby restarting"}"#)
                    } else if first_line.contains("/Users/u-w22-fin") {
                        (
                            "200 OK",
                            r#"{"Id":"u-w22-fin","Name":"fin_user","Policy":{"IsDisabled":false}}"#,
                        )
                    } else if first_line.contains("/Users/u-w22-404") {
                        ("404 Not Found", r#"{"error":"user not found"}"#)
                    } else {
                        (
                            "200 OK",
                            r#"{"Id":"u-w22-rb","Name":"rb_user","Policy":{"IsDisabled":true}}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let emby_cli = EmbyHttpClient::new(&format!("http://{addr}"), "test-key");
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_w22_pending".into(),
            name: "7天续费".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 100,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 10,
            sold: 3,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        let now = Utc::now();
        let stale_ts = (now - ChronoDuration::seconds(600)).to_rfc3339();
        let now_iso = now.to_rfc3339();
        for (oid, uid, uname) in [
            ("rdm_w22_fin", "u-w22-fin", "fin_user"),
            ("rdm_w22_rb", "u-w22-rb", "rb_user"),
            ("rdm_w22_404", "u-w22-404", "gone_user"),
        ] {
            eco.ensure_user_account(uid, uname).await.unwrap();
            sqlx::query("UPDATE emby_user_accounts SET enabled = 0 WHERE emby_user_id = ?")
                .bind(uid)
                .execute(store.pool())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uname)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, 'shop_w22_pending', '7天续费', ?, 100, ?, '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(uname)
            .bind(ITEM_TYPE_RENEW_DAYS)
            .bind(REDEEM_STATUS_PENDING)
            .bind(&stale_ts)
            .bind(&stale_ts)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // 1. While Emby returns HTTP 502 (transient error), recovery MUST defer without refunding,
        //    mutating order status, or decrementing `sold`.
        let recovered_during_outage = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(recovered_during_outage, 0);
        for (oid, uid) in [
            ("rdm_w22_fin", "u-w22-fin"),
            ("rdm_w22_rb", "u-w22-rb"),
            ("rdm_w22_404", "u-w22-404"),
        ] {
            let (st,): (String,) =
                sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = ?")
                    .bind(oid)
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            assert_eq!(
                st, REDEEM_STATUS_PENDING,
                "order {oid} must stay pending during transient Emby outage"
            );
            assert_eq!(
                eco.get_user_balance(uid).await.unwrap(),
                0,
                "user {uid} must not be refunded during transient Emby outage"
            );
        }
        let (sold_during_outage,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w22_pending'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_during_outage, 3);

        // 2. Once Emby recovers, recovery idempotently finalizes u-w22-fin and rolls back
        //    u-w22-rb (disabled) + u-w22-404 (404 NotFound).
        emby_down.store(false, Ordering::SeqCst);
        let recovered_after = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(recovered_after, 3);

        let (st_fin,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w22_fin'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(st_fin, REDEEM_STATUS_DONE);
        assert_eq!(eco.get_user_balance("u-w22-fin").await.unwrap(), 0);
        let (fin_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-w22-fin'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(fin_enabled);

        for (oid, uid) in [("rdm_w22_rb", "u-w22-rb"), ("rdm_w22_404", "u-w22-404")] {
            let (st,): (String,) =
                sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = ?")
                    .bind(oid)
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            assert_eq!(st, REDEEM_STATUS_FAILED);
            assert_eq!(eco.get_user_balance(uid).await.unwrap(), 100);
        }
        let (sold_after,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w22_pending'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after, 1);

        // 3. Subsequent pass is a no-op.
        assert_eq!(
            eco.recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
                .await
                .unwrap(),
            0
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave22_a1_unban_pack_and_self_unban_redisable_emby_on_concurrent_ban_escalation_and_cas_rollback()
     {
        use std::sync::Mutex as StdMutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let policy_updates: Arc<StdMutex<Vec<(String, bool)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let policy_updates_srv = policy_updates.clone();
        let store_srv = store.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let updates = policy_updates_srv.clone();
                let st = store_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();

                    if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                        let uid = first_line
                            .split("/Users/")
                            .nth(1)
                            .and_then(|s| s.split('/').next())
                            .unwrap_or("")
                            .to_owned();
                        let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        updates.lock().unwrap().push((uid.clone(), is_disabled));

                        // Simulate concurrent admin/risk ban escalation during Phase 2 Emby I/O!
                        if !is_disabled && (uid == "u-pack-esc" || uid == "u-self-esc") {
                            let now_iso = Utc::now().to_rfc3339();
                            let _ = sqlx::query(
                                "UPDATE emby_user_ban_states SET reason = 'admin_ban', active = 1, updated_at = ? WHERE emby_user_id = ?",
                            )
                            .bind(&now_iso)
                            .bind(&uid)
                            .execute(st.pool())
                            .await;
                        }
                        let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let uid = first_line
                            .split("/Users/")
                            .nth(1)
                            .and_then(|s| s.split([' ', '?']).next())
                            .unwrap_or("u")
                            .to_owned();
                        let body = format!(
                            r#"{{"Id":"{uid}","Name":"{uid}","Policy":{{"IsDisabled":true}}}}"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            unban_cost: 60,
            unban_buffer_days: 3,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_w22_unban".into(),
            name: "解封包".into(),
            description: String::new(),
            item_type: ITEM_TYPE_UNBAN_PACK.into(),
            cost_granules: 50,
            duration_days: 3,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 5,
            sold: 0,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        for uid in ["u-pack-esc", "u-self-esc", "u-cas"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            eco.admin_airdrop(&[uid.to_owned()], 200, "seed", "admin")
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Part A: `redeem_unban_pack` concurrent ban escalation -> re-disables Emby, refunds points,
        //         restores `sold`, and retains a `'failed'` audit row (NOT deleted).
        let pack_err = eco
            .redeem_shop_item_by_id("u-pack-esc", "shop_w22_unban")
            .await
            .unwrap_err();
        assert!(matches!(pack_err, HexError::InvalidInput(_)));
        assert_eq!(eco.get_user_balance("u-pack-esc").await.unwrap(), 200);
        let (sold_after_pack,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w22_unban'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_pack, 0);
        let (pack_order_status, pack_order_summary): (String, String) = sqlx::query_as(
            "SELECT status, result_summary FROM points_redeem_orders WHERE emby_user_id = 'u-pack-esc' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            pack_order_status, REDEEM_STATUS_FAILED,
            "rolled-back unban_pack order must be retained as 'failed' audit row"
        );
        assert!(!pack_order_summary.is_empty());
        {
            let calls: Vec<bool> = policy_updates
                .lock()
                .unwrap()
                .iter()
                .filter(|(u, _)| u == "u-pack-esc")
                .map(|(_, d)| *d)
                .collect();
            assert_eq!(
                calls,
                vec![false, true],
                "redeem_unban_pack must re-disable Emby after concurrent non-grace ban escalation"
            );
        }

        // Part B: `self_unban_with_params` concurrent ban escalation -> re-disables Emby & refunds points.
        let self_err = eco
            .self_unban_detailed("u-self-esc", "u-self-esc")
            .await
            .unwrap_err();
        assert!(matches!(self_err, HexError::InvalidInput(_)));
        assert_eq!(eco.get_user_balance("u-self-esc").await.unwrap(), 200);
        {
            let calls: Vec<bool> = policy_updates
                .lock()
                .unwrap()
                .iter()
                .filter(|(u, _)| u == "u-self-esc")
                .map(|(_, d)| *d)
                .collect();
            assert_eq!(
                calls,
                vec![false, true],
                "self_unban_with_params must re-disable Emby after concurrent non-grace ban escalation"
            );
        }

        // Part C: `rollback_unban_pack_reservation` CAS prevents duplicate refund & duplicate `sold` decrement.
        sqlx::query("UPDATE points_shop_items SET sold = 2 WHERE id = 'shop_w22_unban'")
            .execute(store.pool())
            .await
            .unwrap();
        let stale_ts = (Utc::now() - ChronoDuration::seconds(600)).to_rfc3339();
        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES ('rdm_w22_cas', 'u-cas', 'u-cas', 'shop_w22_unban', '解封包', ?, 50, ?, '', '{}', NULL, '', ?, ?)"#,
        )
        .bind(ITEM_TYPE_UNBAN_PACK)
        .bind(REDEEM_STATUS_PENDING)
        .bind(&stale_ts)
        .bind(&stale_ts)
        .execute(store.pool())
        .await
        .unwrap();

        eco.rollback_unban_pack_reservation(
            "rdm_w22_cas",
            "shop_w22_unban",
            "u-cas",
            "u-cas",
            50,
            "op_cas_1",
            "Emby 恢复账号失败，原路退回解封积分",
        )
        .await;
        assert_eq!(eco.get_user_balance("u-cas").await.unwrap(), 250);
        let (sold_after_rb1,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w22_unban'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_rb1, 1);
        let (cas_status,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w22_cas'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(cas_status, REDEEM_STATUS_FAILED);

        // Second rollback call (even with a different op_id) must be rejected by CAS: no double refund, no extra sold-1.
        eco.rollback_unban_pack_reservation(
            "rdm_w22_cas",
            "shop_w22_unban",
            "u-cas",
            "u-cas",
            50,
            "op_cas_2",
            "重复回滚不应生效",
        )
        .await;
        assert_eq!(eco.get_user_balance("u-cas").await.unwrap(), 250);
        let (sold_after_rb2,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w22_unban'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after_rb2, 1);

        // Even if order status were forced back to 'pending', unified `redeem_pending_refund:{order_id}`
        // idempotency key prevents `recover_stale_pending_redeem_orders` from crediting a second time.
        sqlx::query("UPDATE points_redeem_orders SET status = 'pending' WHERE id = 'rdm_w22_cas'")
            .execute(store.pool())
            .await
            .unwrap();
        let _ = eco
            .recover_stale_pending_redeem_orders(None, 300)
            .await
            .unwrap();
        assert_eq!(
            eco.get_user_balance("u-cas").await.unwrap(),
            250,
            "unified redeem_pending_refund:{{order_id}} key must prevent double refund across rollback & recovery"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave23_a4_d5_p1_2_grace_worker_propagates_ban_query_err_rechecks_and_never_downgrades_non_grace_ban()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let store_srv = store.clone();
        let disabled_users: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let disabled_srv = disabled_users.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = store_srv.clone();
                let rec = disabled_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        rec.lock().unwrap().push(uid.clone());
                        // Simulate a risk/admin ban arriving concurrently during Emby disable I/O
                        if uid == "u-grace-race" {
                            let ts = Utc::now().to_rfc3339();
                            let _ = sqlx::query(
                                    r#"INSERT INTO emby_user_ban_states
                                       (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                                       VALUES ('u-grace-race', 'u-grace-race', 'risk_ip_abuse', 1, 'risk', ?, ?, NULL)
                                       ON CONFLICT(emby_user_id) DO UPDATE SET
                                         reason = 'risk_ip_abuse', active = 1, updated_at = excluded.updated_at, cleared_at = NULL"#,
                                )
                                .bind(&ts)
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        }
                        ("204 No Content", "")
                    } else {
                        ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":false}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        let cfg = EconomySettings {
            enabled: true,
            daily_grace_cost: 15,
            max_grace_days: 30,
            ..Default::default()
        };
        let expired_ts = (Utc::now() - ChronoDuration::days(3)).to_rfc3339();
        let future_ts = (Utc::now() + ChronoDuration::days(30)).to_rfc3339();

        for uid in ["u-grace-race", "u-renewed-mid", "u-normal-exhaust"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ?, granules = 0 WHERE emby_user_id = ?",
            )
            .bind(&expired_ts)
            .bind(uid)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Hold per-user lock on `u-renewed-mid`, renew it while worker waits on the lock, then release.
        let mid_lock = eco.user_unban_lock("u-renewed-mid");
        let mid_guard = mid_lock.lock().await;
        let eco_task = eco.clone();
        let cfg_task = cfg.clone();
        let pass_handle = tokio::spawn(async move {
            eco_task
                .run_grace_and_expiry_pass_at(&cfg_task, Local::now())
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ? WHERE emby_user_id = 'u-renewed-mid'",
        )
        .bind(&future_ts)
        .execute(store.pool())
        .await
        .unwrap();
        drop(mid_guard);

        let sum = pass_handle.await.unwrap().unwrap();
        // Only `u-normal-exhaust` should be recorded as auto_banned:
        // - `u-renewed-mid` was renewed before acquiring lock -> skipped
        // - `u-grace-race` received concurrent `risk_ip_abuse` ban -> preserved, never downgraded
        assert_eq!(sum.auto_banned, 1);
        assert_eq!(sum.day30_banned.len(), 1);
        assert_eq!(sum.day30_banned[0].emby_user_id, "u-normal-exhaust");

        let (race_reason, race_active): (String, i64) = sqlx::query_as(
            "SELECT reason, active FROM emby_user_ban_states WHERE emby_user_id = 'u-grace-race'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(race_reason, "risk_ip_abuse");
        assert_eq!(race_active, 1);

        let (mid_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-renewed-mid'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(mid_enabled);
        assert!(
            !disabled_users
                .lock()
                .unwrap()
                .iter()
                .any(|u| u == "u-renewed-mid"),
            "concurrently renewed user must not be disabled on Emby"
        );

        let (norm_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-normal-exhaust'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!norm_enabled);
        let (norm_reason, norm_active): (String, i64) = sqlx::query_as(
            "SELECT reason, active FROM emby_user_ban_states WHERE emby_user_id = 'u-normal-exhaust'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(norm_reason, BAN_REASON_EXPIRED_GRACE);
        assert_eq!(norm_active, 1);

        // Verify `active_bans` query error is propagated via `?` instead of silently defaulting to empty
        let broken_db = Database::open_in_memory().await.unwrap();
        let broken_store = broken_db.store();
        sqlx::query("DROP TABLE emby_user_ban_states")
            .execute(broken_store.pool())
            .await
            .unwrap();
        let broken_eco = EconomyService::new(broken_store);
        assert!(
            broken_eco
                .run_grace_and_expiry_pass_at(&cfg, Local::now())
                .await
                .is_err(),
            "active_bans query failure must propagate Err instead of silently degrading to empty set"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave23_a4_d5_p2_1_recover_stale_pending_handles_admin_unban_and_defers_non_grace_redisable_error()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let store_srv = store.clone();
        let fail_redisable = Arc::new(AtomicBool::new(true));
        let fail_srv = fail_redisable.clone();
        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = store_srv.clone();
                let fail_flag = fail_srv.clone();
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        calls.lock().unwrap().push((uid.clone(), is_disabled));
                        if uid == "u-esc-fail" && is_disabled && fail_flag.load(Ordering::SeqCst) {
                            ("500 Internal Server Error", r#"{"error":"emby down"}"#)
                        } else {
                            ("204 No Content", "")
                        }
                    } else {
                        let ts = Utc::now().to_rfc3339();
                        if uid == "u-admin-unbanned" {
                            // Simulate admin clearing the grace ban concurrently before fin_tx
                            let _ = sqlx::query(
                                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = 'u-admin-unbanned'",
                                )
                                .bind(&ts)
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        } else if uid == "u-esc-fail" {
                            // Simulate concurrent escalation to non-grace ban before fin_tx
                            let _ = sqlx::query(
                                    "UPDATE emby_user_ban_states SET reason = 'admin_manual_ban', active = 1, updated_at = ? WHERE emby_user_id = 'u-esc-fail'",
                                )
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        }
                        ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":false}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let emby_cfg = EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "test-key".into(),
            ..Default::default()
        };
        let emby_cli = EmbyHttpClient::new(&emby_cfg.url, &emby_cfg.api_key);
        let eco = EconomyService::with_emby(store.clone(), emby_cfg);
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        let stale_iso = (Utc::now() - ChronoDuration::seconds(600)).to_rfc3339();
        for (oid, uid) in [
            ("rdm_w23_admin_unban", "u-admin-unbanned"),
            ("rdm_w23_esc_fail", "u-esc-fail"),
        ] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, 'shop_unban_pack', '解封包', ?, 80, ?, '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(uid)
            .bind(ITEM_TYPE_UNBAN_PACK)
            .bind(REDEEM_STATUS_PENDING)
            .bind(&stale_iso)
            .bind(&stale_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Pass 1:
        // - `u-admin-unbanned` was concurrently unbanned -> skips set_user_disabled(true), refunds 80, marks failed
        // - `u-esc-fail` escalated to non-grace ban & Emby re-disable fails -> stays 'pending', NOT refunded yet
        let count1 = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(count1, 1);

        let (admin_status,): (String,) = sqlx::query_as(
            "SELECT status FROM points_redeem_orders WHERE id = 'rdm_w23_admin_unban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(admin_status, REDEEM_STATUS_FAILED);
        assert_eq!(eco.get_user_balance("u-admin-unbanned").await.unwrap(), 80);
        assert!(
            !policy_calls
                .lock()
                .unwrap()
                .iter()
                .any(|(u, _)| u == "u-admin-unbanned"),
            "admin-unbanned user must NOT be re-disabled on Emby during stale pending rollback"
        );

        let (esc_status_1,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w23_esc_fail'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            esc_status_1, REDEEM_STATUS_PENDING,
            "pending order must be deferred when re-disabling a non-grace banned Emby user fails"
        );
        assert_eq!(eco.get_user_balance("u-esc-fail").await.unwrap(), 0);

        // Pass 2: Emby recovers -> re-disable succeeds, pending order terminates as 'failed' and refunds 80
        fail_redisable.store(false, Ordering::SeqCst);
        let count2 = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(count2, 1);
        let (esc_status_2,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w23_esc_fail'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(esc_status_2, REDEEM_STATUS_FAILED);
        assert_eq!(eco.get_user_balance("u-esc-fail").await.unwrap(), 80);

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave23_a4_d5_p2_2_on_order_fulfilled_skips_cleared_grace_ban_and_never_blocks_cashback_or_rebate()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let policy_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = policy_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                            hits.fetch_add(1, Ordering::SeqCst);
                            ("500 Internal Server Error", r#"{"error":"emby hiccup"}"#)
                        } else {
                            ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":true}}"#)
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 5,
            invite_first_pay_pct: 10,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        for uid in ["u-inv-1", "u-buy-cleared", "u-inv-2", "u-buy-residual"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
        }
        sqlx::query("UPDATE emby_user_accounts SET inviter_emby_user_id = 'u-inv-1' WHERE emby_user_id = 'u-buy-cleared'")
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE emby_user_accounts SET inviter_emby_user_id = 'u-inv-2' WHERE emby_user_id = 'u-buy-residual'")
            .execute(store.pool())
            .await
            .unwrap();
        // Cleared grace ban (active = 0)
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-buy-cleared', 'u-buy-cleared', ?, 0, 'grace', ?, ?, ?)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        // Residual active grace ban (active = 1)
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-buy-residual', 'u-buy-residual', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // Case 1: Already cleared grace ban -> 0 Emby Policy calls, cashback + invite rebate settled
        let res1 = eco
            .on_order_fulfilled("ord-w23-1", "u-buy-cleared", "u-buy-cleared", 10_000)
            .await
            .unwrap();
        assert!(!res1.auto_unbanned);
        assert_eq!(res1.cashback_granules, 50);
        assert_eq!(res1.invite_rebate_granules, 100);
        assert_eq!(policy_hits.load(Ordering::SeqCst), 0);

        // Case 2: Residual active grace ban + Emby 500 -> logs warning, keeps ban active, STILL settles cashback & invite rebate
        let res2 = eco
            .on_order_fulfilled("ord-w23-2", "u-buy-residual", "u-buy-residual", 10_000)
            .await
            .unwrap();
        assert!(!res2.auto_unbanned);
        assert_eq!(res2.cashback_granules, 50);
        assert_eq!(res2.invite_rebate_granules, 100);
        assert!(policy_hits.load(Ordering::SeqCst) > 0);
        let (residual_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-buy-residual'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(residual_active, 1);

        // Re-running on_order_fulfilled is idempotent (no duplicate cashback or invite rebate)
        let res2_dup = eco
            .on_order_fulfilled("ord-w23-2", "u-buy-residual", "u-buy-residual", 10_000)
            .await
            .unwrap();
        assert_eq!(res2_dup.cashback_granules, 0);
        assert_eq!(res2_dup.invite_rebate_granules, 0);
        assert_eq!(eco.get_user_balance("u-buy-residual").await.unwrap(), 50);
        assert_eq!(eco.get_user_balance("u-inv-2").await.unwrap(), 100);

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave23_a4_d5_p2_3_self_unban_three_phase_pending_recovery_and_unified_refund_key() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fail_policy = Arc::new(AtomicBool::new(false));
        let fail_srv = fail_policy.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail_flag = fail_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && path.contains("/Policy") {
                            if fail_flag.load(Ordering::SeqCst) {
                                ("500 Internal Server Error", r#"{"error":"emby down"}"#)
                            } else {
                                ("204 No Content", "")
                            }
                        } else if uid == "u-self-stale-fin" {
                            (
                                "200 OK",
                                r#"{"Id":"u-self-stale-fin","Policy":{"IsDisabled":false}}"#,
                            )
                        } else {
                            ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":true}}"#)
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let emby_cfg = EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "test-key".into(),
            ..Default::default()
        };
        let emby_cli = EmbyHttpClient::new(&emby_cfg.url, &emby_cfg.api_key);
        let eco = EconomyService::with_emby(store.clone(), emby_cfg);
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            unban_cost: 60,
            unban_buffer_days: 4,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        let stale_iso = (Utc::now() - ChronoDuration::seconds(600)).to_rfc3339();
        for uid in [
            "u-self-ok",
            "u-self-emby-fail",
            "u-self-stale-fin",
            "u-self-stale-rb",
            "u-renew-rb-key",
        ] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            eco.admin_airdrop(&[uid.to_owned()], 200, "seed", "admin")
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Part A: Successful self_unban records a `'done'` row in `points_redeem_orders`
        let ok_res = eco
            .self_unban_detailed("u-self-ok", "u-self-ok")
            .await
            .unwrap();
        assert_eq!(ok_res.balance_after, 140);
        let (ok_type, ok_status): (String, String) = sqlx::query_as(
            "SELECT item_type, status FROM points_redeem_orders WHERE emby_user_id = 'u-self-ok' LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ok_type, ITEM_TYPE_SELF_UNBAN);
        assert_eq!(ok_status, REDEEM_STATUS_DONE);

        // Part B: Failed Emby enable marks order `'failed'`, refunds via `redeem_pending_refund:{order_id}`,
        //         and prevents duplicate refund even if forced back to `'pending'`.
        fail_policy.store(true, Ordering::SeqCst);
        assert!(
            eco.self_unban_detailed("u-self-emby-fail", "u-self-emby-fail")
                .await
                .is_err()
        );
        assert_eq!(eco.get_user_balance("u-self-emby-fail").await.unwrap(), 200);
        let (fail_oid, fail_status): (String, String) = sqlx::query_as(
            "SELECT id, status FROM points_redeem_orders WHERE emby_user_id = 'u-self-emby-fail' LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(fail_status, REDEEM_STATUS_FAILED);
        sqlx::query(
            "UPDATE points_redeem_orders SET status = 'pending', created_at = ? WHERE id = ?",
        )
        .bind(&stale_iso)
        .bind(&fail_oid)
        .execute(store.pool())
        .await
        .unwrap();
        let _ = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(
            eco.get_user_balance("u-self-emby-fail").await.unwrap(),
            200,
            "self_unban rollback and recovery must share redeem_pending_refund:{{order_id}}"
        );

        // Part C & D: Stale pending `self_unban` orders are finalized (when Emby enabled) or rolled back (when Emby disabled)
        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES
               ('rdm_self_fin', 'u-self-stale-fin', 'u-self-stale-fin', ?, '自助积分解封', ?, 60,
                ?, '', '{"buffer_days":5}', NULL, '', ?, ?),
               ('rdm_self_rb', 'u-self-stale-rb', 'u-self-stale-rb', ?, '自助积分解封', ?, 60,
                ?, '', '{"buffer_days":5}', NULL, '', ?, ?)"#,
        )
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind(REDEEM_STATUS_PENDING)
        .bind(&stale_iso)
        .bind(&stale_iso)
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind(ITEM_TYPE_SELF_UNBAN)
        .bind(REDEEM_STATUS_PENDING)
        .bind(&stale_iso)
        .bind(&stale_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let rec = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(rec, 2);

        let (fin_status,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_self_fin'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(fin_status, REDEEM_STATUS_DONE);
        let (fin_ban_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-self-stale-fin'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(fin_ban_active, 0);

        let (rb_status,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_self_rb'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(rb_status, REDEEM_STATUS_FAILED);
        assert_eq!(eco.get_user_balance("u-self-stale-rb").await.unwrap(), 260);

        // Part E: `rollback_renew_unban_reservation` uses unified `redeem_pending_refund:{order_id}`
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_w23_renew".into(),
            name: "续期7天".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 50,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 5,
            sold: 1,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO points_redeem_orders
               (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
               VALUES ('rdm_renew_unified', 'u-renew-rb-key', 'u-renew-rb-key', 'shop_w23_renew', '续期7天', ?, 50,
                       ?, '', '{}', NULL, '', ?, ?)"#,
        )
        .bind(ITEM_TYPE_RENEW_DAYS)
        .bind(REDEEM_STATUS_PENDING)
        .bind(&stale_iso)
        .bind(&stale_iso)
        .execute(store.pool())
        .await
        .unwrap();

        eco.rollback_renew_unban_reservation(
            "rdm_renew_unified",
            "shop_w23_renew",
            "u-renew-rb-key",
            "u-renew-rb-key",
            50,
            "Emby 恢复失败回滚",
        )
        .await;
        assert_eq!(eco.get_user_balance("u-renew-rb-key").await.unwrap(), 250);

        // Even if forced back to 'pending', recovery cannot double-refund thanks to unified idempotency key
        sqlx::query(
            "UPDATE points_redeem_orders SET status = 'pending' WHERE id = 'rdm_renew_unified'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let _ = eco
            .recover_stale_pending_redeem_orders(None, 300)
            .await
            .unwrap();
        assert_eq!(
            eco.get_user_balance("u-renew-rb-key").await.unwrap(),
            250,
            "rollback_renew_unban_reservation must use unified redeem_pending_refund:{{order_id}}"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave24_a4_d5_p1_1_manual_disabled_account_rejected_from_renew_days() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();

        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_w24_renew".into(),
            name: "续期7天".into(),
            description: String::new(),
            item_type: ITEM_TYPE_RENEW_DAYS.into(),
            cost_granules: 50,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 5,
            sold: 0,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();

        eco.ensure_user_account("u-manual-off", "manual_off")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-manual-off".into()], 200, "seed", "admin")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 0 WHERE emby_user_id = 'u-manual-off'",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let err = eco
            .redeem_shop_item_by_id("u-manual-off", "shop_w24_renew")
            .await
            .unwrap_err();
        assert!(
            matches!(err, HexError::InvalidInput(_)),
            "manually disabled account without grace ban must be rejected from renew_days, got: {err:?}"
        );

        let (enabled, expires_at): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-manual-off'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!enabled, "enabled must remain 0 after rejected renew_days");
        assert!(expires_at.is_none(), "expires_at must not be modified");
        assert_eq!(eco.get_user_balance("u-manual-off").await.unwrap(), 200);
        let (sold,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_w24_renew'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(sold, 0);
        let (orders,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM points_redeem_orders WHERE emby_user_id = 'u-manual-off'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(orders, 0);

        // Enabled normal account still succeeds with renew_days
        eco.ensure_user_account("u-enabled-ok", "enabled_ok")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-enabled-ok".into()], 200, "seed", "admin")
            .await
            .unwrap();
        let (ord, bal_after) = eco
            .redeem_shop_item_by_id("u-enabled-ok", "shop_w24_renew")
            .await
            .unwrap();
        assert_eq!(ord.status, REDEEM_STATUS_DONE);
        assert_eq!(bal_after, 150);
        let (ok_enabled, ok_exp): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-enabled-ok'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(ok_enabled);
        assert!(ok_exp.is_some());
    }

    #[tokio::test]
    async fn wave24_a4_d5_p2_1_stale_pending_recovery_refreshes_non_grace_ban_before_redisable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let store_srv = store.clone();
        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = store_srv.clone();
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        calls.lock().unwrap().push((uid.clone(), is_disabled));
                        ("204 No Content", "")
                    } else {
                        if uid == "u-nongrace-unbanned" {
                            // Simulate admin concurrently unbanning an `admin_manual` user
                            // after recovery's initial ban-state query and before re-disable.
                            let ts = Utc::now().to_rfc3339();
                            let _ = sqlx::query(
                                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = 'u-nongrace-unbanned'",
                                )
                                .bind(&ts)
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        }
                        ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":false}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let emby_cfg = EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "test-key".into(),
            ..Default::default()
        };
        let emby_cli = EmbyHttpClient::new(&emby_cfg.url, &emby_cfg.api_key);
        let eco = EconomyService::with_emby(store.clone(), emby_cfg);
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        let stale_iso = (Utc::now() - ChronoDuration::seconds(600)).to_rfc3339();
        for (oid, uid) in [
            ("rdm_w24_ng_unban", "u-nongrace-unbanned"),
            ("rdm_w24_ng_keep", "u-nongrace-still-banned"),
        ] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, 'admin_manual', 1, 'manual ban', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uid)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, 'shop_unban_pack', '解封包', ?, 75, ?, '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(uid)
            .bind(ITEM_TYPE_UNBAN_PACK)
            .bind(REDEEM_STATUS_PENDING)
            .bind(&stale_iso)
            .bind(&stale_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        let count = eco
            .recover_stale_pending_redeem_orders(Some(&emby_cli), 300)
            .await
            .unwrap();
        assert_eq!(count, 2);

        let (unban_status,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w24_ng_unban'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(unban_status, REDEEM_STATUS_FAILED);
        assert_eq!(
            eco.get_user_balance("u-nongrace-unbanned").await.unwrap(),
            75
        );

        let (keep_status,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_w24_ng_keep'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(keep_status, REDEEM_STATUS_FAILED);
        assert_eq!(
            eco.get_user_balance("u-nongrace-still-banned")
                .await
                .unwrap(),
            75
        );

        {
            let calls = policy_calls.lock().unwrap();
            assert!(
                !calls.iter().any(|(u, _)| u == "u-nongrace-unbanned"),
                "concurrently unbanned admin_manual user must NOT be re-disabled on Emby"
            );
            assert!(
                calls
                    .iter()
                    .any(|(u, disabled)| u == "u-nongrace-still-banned" && *disabled),
                "still-banned admin_manual user must still be re-disabled on Emby"
            );
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave24_a4_d5_p2_2_on_order_fulfilled_residual_grace_unban_syncs_account_enabled() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) =
                        if first_line.starts_with("POST ") && path.contains("/Policy") {
                            let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                                .ok()
                                .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                                .unwrap_or(false);
                            calls.lock().unwrap().push((uid, is_disabled));
                            ("204 No Content", "")
                        } else {
                            ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":true}}"#)
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 5,
            ..Default::default()
        })
        .await
        .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        for uid in ["u-residual-ok", "u-residual-manual"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 0, grace_deducted_days = 5 WHERE emby_user_id = ?",
            )
            .bind(uid)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-residual-ok', 'u-residual-ok', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-residual-manual', 'u-residual-manual', 'admin_manual', 1, 'manual', ?, ?, NULL)",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let res = eco
            .on_order_fulfilled("ord-w24-res-1", "u-residual-ok", "u-residual-ok", 10_000)
            .await
            .unwrap();
        assert!(res.auto_unbanned);
        assert_eq!(res.cashback_granules, 50);

        let (ban_active, cleared_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-residual-ok'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(ban_active, 0);
        assert!(cleared_at.is_some());

        let (acct_enabled, grace_days): (bool, i64) = sqlx::query_as(
            "SELECT enabled, grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-residual-ok'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(
            acct_enabled,
            "residual grace fallback unban must atomically sync emby_user_accounts.enabled = 1"
        );
        assert_eq!(grace_days, 0);
        assert!(
            policy_calls
                .lock()
                .unwrap()
                .iter()
                .any(|(u, disabled)| u == "u-residual-ok" && !*disabled)
        );

        // Non-grace ban must NOT be cleared or re-enabled
        let res_manual = eco
            .on_order_fulfilled(
                "ord-w24-res-2",
                "u-residual-manual",
                "u-residual-manual",
                10_000,
            )
            .await
            .unwrap();
        assert!(!res_manual.auto_unbanned);
        let (manual_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-residual-manual'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!manual_enabled);
        let (manual_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-residual-manual'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(manual_active, 1);

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave25_d5_on_order_fulfilled_redisables_emby_on_concurrent_non_grace_escalation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let store_srv = store.clone();
        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = store_srv.clone();
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        calls.lock().unwrap().push((uid.clone(), is_disabled));
                        if uid == "u-race-esc" && !is_disabled {
                            // Simulate concurrent admin_manual ban escalation right as Emby
                            // enable completes, before unban_tx executes.
                            let ts = Utc::now().to_rfc3339();
                            let _ = sqlx::query(
                                    "UPDATE emby_user_ban_states SET reason = 'admin_manual', active = 1, cleared_at = NULL, updated_at = ? WHERE emby_user_id = 'u-race-esc'",
                                )
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        }
                        ("204 No Content", "")
                    } else {
                        (
                            "200 OK",
                            r#"{"Id":"u-race-esc","Policy":{"IsDisabled":true}}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 5,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.ensure_user_account("u-race-esc", "race_esc")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 0, updated_at = ? WHERE emby_user_id = 'u-race-esc'",
        )
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-race-esc', 'race_esc', ?, 1, 'grace', ?, ?, NULL)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let res = eco
            .on_order_fulfilled("ord-w25-race", "u-race-esc", "race_esc", 10_000)
            .await
            .unwrap();
        assert!(!res.auto_unbanned);

        let (enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-race-esc'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!enabled, "local account must stay disabled");

        let (reason, active): (String, i64) = sqlx::query_as(
            "SELECT reason, active FROM emby_user_ban_states WHERE emby_user_id = 'u-race-esc'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(reason, "admin_manual");
        assert_eq!(active, 1);

        let calls = policy_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                ("u-race-esc".to_owned(), false),
                ("u-race-esc".to_owned(), true),
            ],
            "must re-disable Emby immediately after concurrent non-grace ban escalation"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave26_d5_grace_worker_toctou_compensates_emby_when_renewed_mid_flight() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let store_srv = store.clone();
        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();

        let future_ts = (Utc::now() + ChronoDuration::days(30)).to_rfc3339();
        let future_srv = future_ts.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let st = store_srv.clone();
                let calls = calls_srv.clone();
                let fut = future_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        calls.lock().unwrap().push((uid.clone(), is_disabled));
                        if is_disabled {
                            // Simulate concurrent state mutations arriving while remote
                            // Emby disable is in flight (before ban_tx acquires lock).
                            match uid.as_str() {
                                "u-mid-permanent" => {
                                    let _ = sqlx::query(
                                            "UPDATE emby_user_accounts SET never_expires = 1 WHERE emby_user_id = 'u-mid-permanent'",
                                        )
                                        .execute(st.pool())
                                        .await;
                                }
                                "u-mid-renewed" => {
                                    let _ = sqlx::query(
                                            "UPDATE emby_user_accounts SET expires_at = ? WHERE emby_user_id = 'u-mid-renewed'",
                                        )
                                        .bind(&fut)
                                        .execute(st.pool())
                                        .await;
                                }
                                "u-mid-topup" => {
                                    let _ = sqlx::query(
                                            "UPDATE emby_user_accounts SET granules = 100 WHERE emby_user_id = 'u-mid-topup'",
                                        )
                                        .execute(st.pool())
                                        .await;
                                }
                                _ => {}
                            }
                        }
                        ("204 No Content", "")
                    } else {
                        ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":false}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        let cfg = EconomySettings {
            enabled: true,
            daily_grace_cost: 15,
            max_grace_days: 30,
            ..Default::default()
        };

        // Pin `now_local` to 00:30 local time to also verify bare YYYY-MM-DD local calendar
        // date parity (D1-P1-1): yesterday bare date is expired, today bare date is still valid.
        let naive_now = NaiveDate::from_ymd_opt(2026, 12, 26)
            .unwrap()
            .and_hms_opt(0, 30, 0)
            .unwrap();
        let now_local = Local.from_local_datetime(&naive_now).earliest().unwrap();
        let yesterday_bare = "2026-12-25";
        let today_bare = "2026-12-26";

        for uid in ["u-mid-permanent", "u-mid-renewed", "u-mid-topup"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ?, granules = 0, grace_deducted_days = 0 WHERE emby_user_id = ?",
            )
            .bind(yesterday_bare)
            .bind(uid)
            .execute(store.pool())
            .await
            .unwrap();
        }
        eco.ensure_user_account("u-today-bare", "today_bare")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ?, granules = 0 WHERE emby_user_id = 'u-today-bare'",
        )
        .bind(today_bare)
        .execute(store.pool())
        .await
        .unwrap();

        let sum = eco
            .run_grace_and_expiry_pass_at(&cfg, now_local)
            .await
            .unwrap();
        assert_eq!(sum.expired_scanned, 3);
        assert_eq!(sum.auto_banned, 0);
        assert!(sum.day30_banned.is_empty());

        for uid in ["u-mid-permanent", "u-mid-renewed", "u-mid-topup"] {
            let (enabled,): (bool,) =
                sqlx::query_as("SELECT enabled FROM emby_user_accounts WHERE emby_user_id = ?")
                    .bind(uid)
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            assert!(
                enabled,
                "{uid} must remain enabled after mid-flight eligibility change"
            );
            let active_ban: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 LIMIT 1",
            )
            .bind(uid)
            .fetch_optional(store.pool())
            .await
            .unwrap();
            assert!(
                active_ban.is_none(),
                "{uid} must not receive expired_grace_exhausted ban row"
            );
        }

        let calls = policy_calls.lock().unwrap().clone();
        for uid in ["u-mid-permanent", "u-mid-renewed", "u-mid-topup"] {
            let uid_calls: Vec<bool> = calls
                .iter()
                .filter(|(u, _)| u == uid)
                .map(|(_, d)| *d)
                .collect();
            assert_eq!(
                uid_calls,
                vec![true, false],
                "{uid} must be immediately compensated with set_user_disabled(false)"
            );
        }
        assert!(
            !calls.iter().any(|(u, _)| u == "u-today-bare"),
            "bare YYYY-MM-DD equal to local today must not trigger grace or disable"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave26_d5_on_order_refunded_concurrent_partial_refunds_never_exceed_100_percent() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        eco.ensure_user_account("u-buyer", "buyer").await.unwrap();
        eco.ensure_user_account("u-inviter", "inviter")
            .await
            .unwrap();
        eco.admin_airdrop(
            &["u-buyer".into(), "u-inviter".into()],
            200,
            "seed",
            "admin",
        )
        .await
        .unwrap();

        // Seed inviter first-pay rebate tied to the exact order being refunded.
        eco.adjust_granules(&AdjustGranulesRequest {
            emby_user_id: "u-inviter".into(),
            emby_user_name: "inviter".into(),
            delta: 80,
            tx_type: TX_TYPE_INVITE_REBATE.into(),
            related_type: "payment_order".into(),
            related_id: "ord-w26-conc".into(),
            related_order_id: "ord-w26-conc".into(),
            idempotency_key: "invite_rebate:ord-w26-conc".into(),
            note: "首单返利".into(),
            operator: "system".into(),
            allow_clamp_to_zero: false,
        })
        .await
        .unwrap();

        let ev_partial_1 = OrderRefundedPointsEvent {
            refund_id: "rf-w26-1".into(),
            order_id: "ord-w26-conc".into(),
            emby_user_id: "u-buyer".into(),
            emby_user_name: "buyer".into(),
            order_amount_cents: 1000,
            refund_amount_cents: 600,
            full_refund: false,
            points_used: 100,
            points_held: true,
            cashback_granules: 60,
        };
        let ev_partial_2 = OrderRefundedPointsEvent {
            refund_id: "rf-w26-2".into(),
            ..ev_partial_1.clone()
        };
        let ev_full = OrderRefundedPointsEvent {
            refund_id: "rf-w26-3".into(),
            refund_amount_cents: 1000,
            full_refund: true,
            ..ev_partial_1.clone()
        };

        let (r1, r2, r3) = tokio::join!(
            eco.on_order_refunded(&ev_partial_1),
            eco.on_order_refunded(&ev_partial_2),
            eco.on_order_refunded(&ev_full),
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();

        let total_pts_refunded: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount_granules), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-w26-conc'",
        )
        .bind(TX_TYPE_ORDER_POINTS_REFUND)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            total_pts_refunded, 100,
            "concurrent partial + full refunds must never exceed 100% of points_used"
        );

        let total_cashback_clawed: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-w26-conc'",
        )
        .bind(TX_TYPE_CASHBACK_CLAWBACK)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            total_cashback_clawed, 60,
            "concurrent partial + full refunds must never exceed 100% of cashback_granules"
        );

        let total_invite_clawed: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(ABS(amount_granules)), 0) FROM wallet_transactions WHERE type = ? AND related_order_id = 'ord-w26-conc'",
        )
        .bind(TX_TYPE_INVITE_REBATE_CLAWBACK)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            total_invite_clawed, 80,
            "concurrent partial + full refunds must never exceed 100% of inviter rebate"
        );

        assert_eq!(eco.get_user_balance("u-buyer").await.unwrap(), 240);
        assert_eq!(eco.get_user_balance("u-inviter").await.unwrap(), 200);
    }

    #[tokio::test]
    async fn wave27_d5_grace_deduct_rechecks_live_state_under_lock_and_atomic_days() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        let cfg = EconomySettings {
            enabled: true,
            daily_grace_cost: 15,
            max_grace_days: 30,
            grace_warn_day: 25,
            ..Default::default()
        };

        let now_local = Local::now();
        let expired_ts = (Utc::now() - ChronoDuration::days(3)).to_rfc3339();
        let future_ts = (Utc::now() + ChronoDuration::days(30)).to_rfc3339();

        for (uid, days) in [
            ("u-w27-renewed", 2_i64),
            ("u-w27-permanent", 3_i64),
            ("u-w27-dropped-bal", 0_i64),
            ("u-w27-normal", 4_i64),
        ] {
            eco.ensure_user_account(uid, uid).await.unwrap();
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ?, granules = 100, grace_deducted_days = ?, grace_started_at = NULL WHERE emby_user_id = ?",
            )
            .bind(&expired_ts)
            .bind(days)
            .bind(uid)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // Hold per-user locks before spawning the grace pass so the worker snapshots stale
        // candidate rows first, then blocks on each user's lock while concurrent mutations run.
        let lock_renewed = eco.user_unban_lock("u-w27-renewed");
        let lock_perm = eco.user_unban_lock("u-w27-permanent");
        let lock_drop = eco.user_unban_lock("u-w27-dropped-bal");
        let guard_renewed = lock_renewed.lock().await;
        let guard_perm = lock_perm.lock().await;
        let guard_drop = lock_drop.lock().await;

        let eco_task = eco.clone();
        let cfg_task = cfg.clone();
        let pass_handle = tokio::spawn(async move {
            eco_task
                .run_grace_and_expiry_pass_at(&cfg_task, now_local)
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 1. Concurrent renewal resets grace counter & extends expiry
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL WHERE emby_user_id = 'u-w27-renewed'",
        )
        .bind(&future_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // 2. Concurrent permanent upgrade sets never_expires = 1
        sqlx::query(
            "UPDATE emby_user_accounts SET never_expires = 1 WHERE emby_user_id = 'u-w27-permanent'",
        )
        .execute(store.pool())
        .await
        .unwrap();

        // 3. Concurrent spend drops balance to 0 -> must fall through to auto-ban without deadlock
        sqlx::query(
            "UPDATE emby_user_accounts SET granules = 0 WHERE emby_user_id = 'u-w27-dropped-bal'",
        )
        .execute(store.pool())
        .await
        .unwrap();

        drop(guard_renewed);
        drop(guard_perm);
        drop(guard_drop);

        let sum = pass_handle.await.unwrap().unwrap();
        assert_eq!(sum.expired_scanned, 4);
        assert_eq!(sum.grace_deducted, 1);
        assert_eq!(sum.auto_banned, 1);
        assert_eq!(sum.errors, 0);

        // Renewed user: untouched balance and grace counter
        let (bal_ren, days_ren, started_ren): (i64, i64, Option<String>) = sqlx::query_as(
            "SELECT granules, grace_deducted_days, grace_started_at FROM emby_user_accounts WHERE emby_user_id = 'u-w27-renewed'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(bal_ren, 100);
        assert_eq!(days_ren, 0);
        assert!(started_ren.is_none());

        // Permanent user: untouched balance and grace counter
        let (bal_perm, days_perm): (i64, i64) = sqlx::query_as(
            "SELECT granules, grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-w27-permanent'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(bal_perm, 100);
        assert_eq!(days_perm, 3);

        // Dropped-balance user: cleanly auto-banned reusing the same per-user lock
        let (drop_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-w27-dropped-bal'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!drop_enabled);
        let (drop_reason, drop_active): (String, i64) = sqlx::query_as(
            "SELECT reason, active FROM emby_user_ban_states WHERE emby_user_id = 'u-w27-dropped-bal'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(drop_reason, BAN_REASON_EXPIRED_GRACE);
        assert_eq!(drop_active, 1);

        // Normal user: deducted atomically once; same-day rerun is idempotent
        let (bal_norm, days_norm, started_norm): (i64, i64, Option<String>) = sqlx::query_as(
            "SELECT granules, grace_deducted_days, grace_started_at FROM emby_user_accounts WHERE emby_user_id = 'u-w27-normal'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(bal_norm, 85);
        assert_eq!(days_norm, 5);
        assert!(started_norm.as_deref().is_some_and(|s| !s.is_empty()));

        let rerun = eco
            .run_grace_and_expiry_pass_at(&cfg, now_local)
            .await
            .unwrap();
        assert_eq!(rerun.grace_deducted, 0);
        let (bal_after_rerun, days_after_rerun): (i64, i64) = sqlx::query_as(
            "SELECT granules, grace_deducted_days FROM emby_user_accounts WHERE emby_user_id = 'u-w27-normal'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(bal_after_rerun, 85);
        assert_eq!(days_after_rerun, 5);
    }

    #[tokio::test]
    async fn wave27_d5_grace_auto_ban_db_error_compensates_remote_emby_enable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) =
                        if first_line.starts_with("POST ") && path.contains("/Policy") {
                            let is_disabled = serde_json::from_str::<serde_json::Value>(&body_part)
                                .ok()
                                .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                                .unwrap_or(false);
                            calls.lock().unwrap().push((uid, is_disabled));
                            ("204 No Content", "")
                        } else {
                            (
                                "200 OK",
                                r#"{"Id":"u-w27-db-err","Policy":{"IsDisabled":false}}"#,
                            )
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let eco = EconomyService::with_emby(
            store.clone(),
            EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            },
        );
        let cfg = EconomySettings {
            enabled: true,
            daily_grace_cost: 15,
            max_grace_days: 30,
            ..Default::default()
        };

        let expired_ts = (Utc::now() - ChronoDuration::days(3)).to_rfc3339();
        eco.ensure_user_account("u-w27-db-err", "db_err")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ?, granules = 0 WHERE emby_user_id = 'u-w27-db-err'",
        )
        .bind(&expired_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // Force a SQLite error during `ban_tx` ban-state upsert.
        sqlx::query(
            r#"CREATE TRIGGER fail_w27_ban_upsert
               BEFORE INSERT ON emby_user_ban_states
               WHEN NEW.emby_user_id = 'u-w27-db-err'
               BEGIN
                   SELECT RAISE(ABORT, 'simulated ban upsert failure');
               END"#,
        )
        .execute(store.pool())
        .await
        .unwrap();

        let sum = eco
            .run_grace_and_expiry_pass_at(&cfg, Local::now())
            .await
            .unwrap();
        assert_eq!(sum.auto_banned, 0);
        assert_eq!(sum.errors, 1);

        let uid_calls: Vec<bool> = policy_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(u, _)| u == "u-w27-db-err")
            .map(|(_, d)| *d)
            .collect();
        assert_eq!(
            uid_calls,
            vec![true, false],
            "DB error inside ban_tx must immediately compensate remote Emby disable"
        );

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave27_d5_daily_checkin_same_day_rfc3339_expiry_is_vip() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            checkin_base_min: 10,
            checkin_base_max: 10,
            checkin_vip_multiplier: 2.0,
            ..Default::default()
        })
        .await
        .unwrap();

        let today_start_utc = local_day_start_utc(Local::now());
        // RFC3339 timestamp on TODAY's local calendar date but already <= now_utc:
        // must still count as VIP for the full local calendar day.
        let same_day_rfc3339 = today_start_utc.to_rfc3339();
        let yesterday_rfc3339 = (today_start_utc - ChronoDuration::seconds(1)).to_rfc3339();

        eco.ensure_user_account("u-w27-vip-today", "vip_today")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-w27-vip-today'",
        )
        .bind(&same_day_rfc3339)
        .execute(store.pool())
        .await
        .unwrap();

        eco.ensure_user_account("u-w27-exp-yday", "exp_yday")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-w27-exp-yday'",
        )
        .bind(&yesterday_rfc3339)
        .execute(store.pool())
        .await
        .unwrap();

        eco.ensure_user_account("u-w27-no-exp", "no_exp")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = NULL, never_expires = 0 WHERE emby_user_id = 'u-w27-no-exp'",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let r_today = eco
            .daily_checkin_detailed("u-w27-vip-today", "vip_today")
            .await
            .unwrap();
        assert!(!r_today.already_checked_in);
        assert!(r_today.is_vip);
        assert_eq!(r_today.base_reward, 10);
        assert_eq!(r_today.vip_bonus, 10);
        assert_eq!(r_today.total_reward, 20);

        // Idempotent second check-in path must also report is_vip = true
        let r_today_dup = eco
            .daily_checkin_detailed("u-w27-vip-today", "vip_today")
            .await
            .unwrap();
        assert!(r_today_dup.already_checked_in);
        assert!(r_today_dup.is_vip);

        let r_yday = eco
            .daily_checkin_detailed("u-w27-exp-yday", "exp_yday")
            .await
            .unwrap();
        assert!(!r_yday.is_vip);
        assert_eq!(r_yday.vip_bonus, 0);
        assert_eq!(r_yday.total_reward, 10);

        let r_no_exp = eco
            .daily_checkin_detailed("u-w27-no-exp", "no_exp")
            .await
            .unwrap();
        assert!(!r_no_exp.is_vip);
        assert_eq!(r_no_exp.vip_bonus, 0);
        assert_eq!(r_no_exp.total_reward, 10);
    }

    #[tokio::test]
    async fn wave27_d1_bare_date_renewal_uses_local_expiry_end_without_utc_drift() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.seed_default_shop_items().await.unwrap();

        eco.ensure_user_account("u-w27-bare-renew", "bare_renew")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-w27-bare-renew".into()], 1000, "seed", "admin")
            .await
            .unwrap();

        // Use a fixed mid-January future bare date so no timezone on Earth crosses a DST boundary
        // during the +7 day extension.
        let target_base_date = NaiveDate::from_ymd_opt(2035, 1, 10).unwrap();
        let bare_date = target_base_date.format("%Y-%m-%d").to_string();
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 1, never_expires = 0, expires_at = ? WHERE emby_user_id = 'u-w27-bare-renew'",
        )
        .bind(&bare_date)
        .execute(store.pool())
        .await
        .unwrap();

        eco.redeem_shop_item_by_id("u-w27-bare-renew", "shop_renew_7d")
            .await
            .unwrap();

        let (updated_exp,): (Option<String>,) = sqlx::query_as(
            "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-w27-bare-renew'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        let actual_utc = updated_exp
            .as_deref()
            .and_then(hexgate_db::parse_compat_timestamp)
            .expect("valid renewed expires_at");
        let expected_base = hexgate_db::parse_emby_account_expiry_end(&bare_date)
            .expect("bare date must parse in local tz");
        let expected_utc = expected_base + ChronoDuration::days(7);

        assert_eq!(actual_utc, expected_utc);
        assert_eq!(
            actual_utc.with_timezone(&Local).date_naive(),
            target_base_date + ChronoDuration::days(7),
            "bare YYYY-MM-DD renewal must not drift by +1 calendar day on UTC+ hosts"
        );
    }

    #[tokio::test]
    async fn economy_audit_p1_p2_cashback_shop_validation_coupon_airdrop_and_seed() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());

        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 10,
            ..Default::default()
        })
        .await
        .unwrap();

        // P1-15: seed_default_shop_items skips when non-deleted items already exist.
        assert_eq!(eco.seed_default_shop_items().await.unwrap(), 6);
        assert_eq!(eco.seed_default_shop_items().await.unwrap(), 0);

        eco.ensure_user_account("u-eco-1", "AliceRealName")
            .await
            .unwrap();

        // P1-12: admin_airdrop_batch rejects <= 0 and persists shared batch_id in related_id.
        assert!(
            eco.admin_airdrop_batch(&["u-eco-1".into()], 0, "zero", "admin", None)
                .await
                .is_err()
        );
        assert!(
            eco.admin_airdrop_batch(&["u-eco-1".into()], -50, "neg", "admin", None)
                .await
                .is_err()
        );
        let (applied, batch_id) = eco
            .admin_airdrop_batch(
                &["u-eco-1".into()],
                500,
                "",
                "admin",
                Some("batch_fixed_01"),
            )
            .await
            .unwrap();
        assert_eq!(applied, 1);
        assert_eq!(batch_id, "batch_fixed_01");
        let (rel_type, rel_id): (String, String) = sqlx::query_as(
            "SELECT related_type, related_id FROM wallet_transactions WHERE emby_user_id = 'u-eco-1' AND type = 'airdrop' LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(rel_type, "airdrop");
        assert_eq!(rel_id, "batch_fixed_01");

        // P1-8: on_order_fulfilled atomically credits cashback and updates payment_orders.cashback_granules.
        let now = Utc::now().to_rfc3339();
        let exp = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HG_CB_01', 'prod_month', '月卡', 'plan_renew', 'u-eco-1', 'AliceRealName',
                       2000, 2000, 'epay', 'alipay', 'tok_cb_01', 'paid', 'succeeded',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&exp)
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        let fulfilled = eco
            .on_order_fulfilled("HG_CB_01", "u-eco-1", "AliceRealName", 2000)
            .await
            .unwrap();
        assert_eq!(fulfilled.cashback_granules, 20);
        let (stored_cb,): (i64,) = sqlx::query_as(
            "SELECT cashback_granules FROM payment_orders WHERE order_id = 'HG_CB_01'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(stored_cb, 20);

        // P1-9: Invalid/unknown shop item types & zero duration_days (e.g. legacy DB rows)
        // must be rejected at redeem time BEFORE deducting points or stock.
        let bal_before_bad = eco.get_user_balance("u-eco-1").await.unwrap();
        for (id, kind, days) in [
            ("shop_bad_unknown", "mystery_perk", 10),
            ("shop_bad_zero_renew", "renew_days", 0),
        ] {
            sqlx::query(
                r#"INSERT INTO points_shop_items
                   (id, name, description, item_type, cost_granules, duration_days, ip_delta,
                    group_id, valid_days, stock, sold, per_user_limit, badge, features_json,
                    enabled, sort_order, created_at, updated_at)
                   VALUES (?, ?, '', ?, 100, ?, 0, '', 0, 5, 0, 0, '', '[]', 1, 99, ?, ?)"#,
            )
            .bind(id)
            .bind(id)
            .bind(kind)
            .bind(days)
            .bind(&now)
            .bind(&now)
            .execute(store.pool())
            .await
            .unwrap();
            assert!(
                eco.redeem_shop_item_by_id("u-eco-1", id).await.is_err(),
                "{id} must be rejected"
            );
            let (sold,): (i64,) = sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = ?")
                .bind(id)
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(sold, 0, "{id} must not increment sold on rejection");
        }
        assert_eq!(
            eco.get_user_balance("u-eco-1").await.unwrap(),
            bal_before_bad,
            "rejected shop redemption must not deduct points"
        );

        // P1-13: create_admin_coupon preserves exact expires_at (sub-hour precision) and rejects past timestamps.
        assert!(
            eco.create_admin_coupon(&CreateAdminCouponRequest {
                code: "PAST01".into(),
                max_claims: 1,
                per_claim_granules: 10,
                expires_at: Some(Utc::now() - ChronoDuration::minutes(5)),
                ..Default::default()
            })
            .await
            .is_err()
        );
        let exact_exp = Utc::now() + ChronoDuration::minutes(35);
        let cpn = eco
            .create_admin_coupon(&CreateAdminCouponRequest {
                code: "EXACT35".into(),
                split_mode: "random".into(),
                total_granules: 30,
                max_claims: 3,
                expires_at: Some(exact_exp),
                ..Default::default()
            })
            .await
            .unwrap();
        let stored_exp = cpn
            .expires_at
            .as_deref()
            .and_then(hexgate_db::parse_compat_timestamp)
            .expect("exact expires_at stored");
        assert!(
            (stored_exp - exact_exp).num_seconds().abs() <= 1,
            "expires_at must preserve exact timestamp, got {stored_exp} vs {exact_exp}"
        );

        // P1-10 & P1-11: claim_coupon normalizes user ID whitespace and blocks duplicate claim.
        let c1 = eco.claim_coupon("  u-eco-1  ", "exact35").await.unwrap();
        assert!(c1.reward_granules >= 1);
        assert!(
            eco.claim_coupon("u-eco-1", "EXACT35").await.is_err(),
            "whitespace-padded user ID must not double-claim coupon"
        );

        // P2-10: refund_expired_coupons emits TX_TYPE_COUPON_REFUND and preserves real emby_user_name.
        let (user_rp, _) = eco
            .create_user_red_packet(
                "u-eco-1",
                "AliceRealName",
                &CreateUserRedPacketRequest {
                    code: "REFUNDME".into(),
                    title: "Expire Test".into(),
                    split_mode: "fixed".into(),
                    total_granules: 40,
                    max_claims: 2,
                    expire_hours: 1,
                    note: String::new(),
                },
            )
            .await
            .unwrap();
        sqlx::query("UPDATE points_coupons SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?")
            .bind(&user_rp.id)
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(eco.refund_expired_coupons(10).await.unwrap(), 1);
        let (tx_type, tx_uname): (String, String) = sqlx::query_as(
            "SELECT type, emby_user_name FROM wallet_transactions WHERE related_id = ? AND type = ? LIMIT 1",
        )
        .bind(&user_rp.id)
        .bind(TX_TYPE_COUPON_REFUND)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(tx_type, TX_TYPE_COUPON_REFUND);
        assert_eq!(tx_uname, "AliceRealName");
    }
}

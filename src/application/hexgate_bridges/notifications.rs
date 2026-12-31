//! In-process bridge routing embedded Hexgate notifications and WeCom self-built app
//! bidirectional callbacks through Lux's unified plugin notifier pipeline (`WebhookService`).

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostNotificationBridge, HostNotificationEvent, HostWecomAppConfig, Result,
};

use crate::application::webhooks::{WebhookEventType, WebhookService};

pub(crate) struct LuxNotificationBridge {
    webhooks: WebhookService,
}

impl LuxNotificationBridge {
    pub(crate) fn new(webhooks: WebhookService) -> Self {
        Self { webhooks }
    }
}

pub(crate) fn map_hexgate_event_type(source_event: &str) -> WebhookEventType {
    match source_event.trim().to_ascii_lowercase().as_str() {
        "strm" => WebhookEventType::CloudStrm,
        "organizer" | "media_arrival" => WebhookEventType::CloudOrganizer,
        "upload" => WebhookEventType::CloudUpload,
        "subscription"
        | "subscriptions"
        | "resource_subscriber"
        | "media_request"
        | "media_request_created"
        | "media_request_hot"
        | "media_request_fulfilled"
        | "media_request_rejected" => WebhookEventType::CloudSubscription,
        "account" | "emby_risk" | "payment_anomaly" | "cookie" | "115" | "p115" => {
            WebhookEventType::CloudAccount
        }
        _ => WebhookEventType::CloudSystem,
    }
}

#[async_trait]
impl HostNotificationBridge for LuxNotificationBridge {
    async fn dispatch_notification(&self, event: HostNotificationEvent) -> Result<usize> {
        let event_type = map_hexgate_event_type(&event.source_event);
        let occurred_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or_default();
        let dedupe_key = event
            .dedupe_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("hex:{}:{}", event_type.as_str(), uuid::Uuid::now_v7()));
        match self
            .webhooks
            .publish_cloud_event(
                event_type,
                &dedupe_key,
                occurred_at,
                &event.title,
                &event.content,
                event.image_url.as_deref(),
                event.detail_url.as_deref(),
                Some(event.source_event.as_str()),
            )
            .await
        {
            Ok(Some(_)) => Ok(1),
            Ok(None) => Ok(0),
            Err(error) => Err(HexError::Other(format!(
                "lux host notification dispatch failed: {error}"
            ))),
        }
    }

    async fn get_wecom_app(&self, destination_id: &str) -> Result<Option<HostWecomAppConfig>> {
        self.webhooks
            .resolve_wecom_app_for_bridge(destination_id)
            .await
            .map_err(|error| HexError::Other(format!("resolve wecom app failed: {error}")))
    }

    async fn list_wecom_apps(&self) -> Result<Vec<HostWecomAppConfig>> {
        self.webhooks
            .list_wecom_apps_for_bridge()
            .await
            .map_err(|error| HexError::Other(format!("list wecom apps failed: {error}")))
    }
}

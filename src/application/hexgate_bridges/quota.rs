//! In-process bridge forwarding embedded Hexgate media-request quota charges to the active
//! `quota.charge_hook` plugin (`org.lux.payment-economy` or any compatible plugin) per ADR-059.

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostQuotaChargeBridge, HostQuotaChargeReserveResult, Result as HexResult,
};
use lux_plugin_protocol::{QuotaCommitRpcRequest, QuotaRefundRpcRequest, QuotaReserveRpcRequest};

use crate::application::plugins::PluginService;

pub(crate) struct LuxQuotaChargeBridge {
    plugins: PluginService,
}

impl LuxQuotaChargeBridge {
    pub(crate) fn new(plugins: PluginService) -> Self {
        Self { plugins }
    }
}

#[async_trait]
impl HostQuotaChargeBridge for LuxQuotaChargeBridge {
    async fn is_enabled(&self) -> bool {
        self.plugins.has_active_quota_charge_plugin().await
    }

    async fn reserve(
        &self,
        user_id: &str,
        action: &str,
        idempotency_key: &str,
        metadata: serde_json::Value,
    ) -> HexResult<Option<HostQuotaChargeReserveResult>> {
        let resource_id = metadata
            .get("resource_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| {
                let trimmed = idempotency_key.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
        let metadata_opt = (!metadata.is_null()).then_some(metadata);
        let Some(result) = self
            .plugins
            .quota_reserve(QuotaReserveRpcRequest {
                idempotency_key: idempotency_key.to_owned(),
                user_id: user_id.to_owned(),
                action: action.to_owned(),
                resource_id,
                quantity: 1,
                metadata: metadata_opt,
            })
            .await
            .map_err(|err| HexError::Other(err.to_string()))?
        else {
            return Ok(None);
        };

        if !result.allowed {
            let reason = result
                .reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "配额或积分不足，无法完成请求".to_owned());
            return Err(HexError::InvalidInput(reason));
        }

        let receipt_id = result.receipt_id.unwrap_or_default();
        Ok(Some(HostQuotaChargeReserveResult {
            charged: result.charged_amount > 0 && !receipt_id.trim().is_empty(),
            receipt_id,
            amount: result.charged_amount,
            balance_after: result.remaining_balance,
            currency_label: result.currency,
        }))
    }

    async fn commit(&self, receipt_id: &str, idempotency_key: &str) -> HexResult<()> {
        let trimmed = receipt_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let key = if idempotency_key.trim().is_empty() {
            format!("commit:{trimmed}")
        } else {
            idempotency_key.trim().to_owned()
        };
        let _ = self
            .plugins
            .quota_commit(QuotaCommitRpcRequest {
                receipt_id: trimmed.to_owned(),
                idempotency_key: key,
            })
            .await
            .map_err(|err| HexError::Other(err.to_string()))?;
        Ok(())
    }

    async fn refund(&self, receipt_id: &str, idempotency_key: &str, reason: &str) -> HexResult<()> {
        let trimmed = receipt_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let key = if idempotency_key.trim().is_empty() {
            format!("refund:{trimmed}")
        } else {
            idempotency_key.trim().to_owned()
        };
        let _ = self
            .plugins
            .quota_refund(QuotaRefundRpcRequest {
                receipt_id: trimmed.to_owned(),
                idempotency_key: key,
                reason: (!reason.trim().is_empty()).then(|| reason.trim().to_owned()),
            })
            .await
            .map_err(|err| HexError::Other(err.to_string()))?;
        Ok(())
    }
}

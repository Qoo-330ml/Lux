//! In-process bridge exposing Lux's unified scoped API token store (`AdminApiKeyService`) to
//! embedded Hexgate webhooks, share-transfer endpoints, and 302 playback auth fallback.

use async_trait::async_trait;
use hexgate_core::{HostApiTokenBridge, HostApiTokenCheck, HostApiTokenScope};

use crate::auth::admin_api_key::{AdminApiKeyService, ApiTokenScope, ScopeVerification};

pub(crate) struct LuxApiTokenBridge {
    service: AdminApiKeyService,
}

impl LuxApiTokenBridge {
    pub(crate) fn new(service: AdminApiKeyService) -> Self {
        Self { service }
    }
}

fn map_scope(scope: HostApiTokenScope) -> ApiTokenScope {
    match scope {
        HostApiTokenScope::Admin => ApiTokenScope::Admin,
        HostApiTokenScope::ShareTransfer => ApiTokenScope::ShareTransfer,
        HostApiTokenScope::Webhook => ApiTokenScope::Webhook,
    }
}

#[async_trait]
impl HostApiTokenBridge for LuxApiTokenBridge {
    async fn verify_token(
        &self,
        candidate: Option<&str>,
        scope: HostApiTokenScope,
    ) -> HostApiTokenCheck {
        match self.service.verify_scope(candidate, map_scope(scope)).await {
            Ok(ScopeVerification::Authorized) => HostApiTokenCheck::Authorized,
            Ok(ScopeVerification::NotConfigured) => HostApiTokenCheck::NotConfigured,
            Ok(ScopeVerification::Unauthorized) => HostApiTokenCheck::Unauthorized,
            Err(error) => {
                tracing::warn!(
                    event = "hexgate_api_token_verify_failed",
                    %error,
                    "failed to verify API token via Lux token store"
                );
                HostApiTokenCheck::Unauthorized
            }
        }
    }

    async fn first_token_for_scope(&self, scope: HostApiTokenScope) -> Option<String> {
        self.service
            .first_token_for_scope(map_scope(scope))
            .await
            .ok()
            .flatten()
    }
}

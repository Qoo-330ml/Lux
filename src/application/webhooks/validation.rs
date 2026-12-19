use super::*;

#[derive(Debug, Eq, PartialEq)]
pub enum WebhookUrlError {
    Invalid,
    Scheme,
    Credentials,
    QueryOrFragment,
    MissingHost,
    PrivateNetwork,
    DangerousAddress,
}

impl fmt::Display for WebhookUrlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Invalid => "webhook URL is invalid",
            Self::Scheme => "webhook URL must use http or https",
            Self::Credentials => "webhook URL must not contain credentials",
            Self::QueryOrFragment => "webhook URL must not contain a query or fragment",
            Self::MissingHost => "webhook URL host is missing",
            Self::PrivateNetwork => "webhook URL targets a private network",
            Self::DangerousAddress => "webhook URL targets a dangerous reserved address",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for WebhookUrlError {}

pub fn validate_webhook_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Url, WebhookUrlError> {
    validate_webhook_url_with_query_policy(value, allow_private_network, false, true)
}

pub(super) fn validate_provider_target_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Url, WebhookUrlError> {
    validate_webhook_url_with_query_policy(value, allow_private_network, true, false)
}

pub(super) fn validate_webhook_url_with_query_policy(
    value: &str,
    allow_private_network: bool,
    allow_query: bool,
    strict_metadata: bool,
) -> Result<Url, WebhookUrlError> {
    let url = Url::parse(value.trim()).map_err(|_| WebhookUrlError::Invalid)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(WebhookUrlError::Scheme);
    }
    if strict_metadata && (url.username() != "" || url.password().is_some()) {
        return Err(WebhookUrlError::Credentials);
    }
    if strict_metadata
        && (url.fragment().is_some()
            || (!allow_query && url.query().is_some())
            || url.query_pairs().any(|(key, _)| {
                ["secret", "token", "password", "apikey", "api_key"]
                    .iter()
                    .any(|sensitive| key.to_ascii_lowercase().contains(sensitive))
            }))
    {
        return Err(WebhookUrlError::QueryOrFragment);
    }
    let host = OutboundHost::from_url(&url).ok_or(WebhookUrlError::MissingHost)?;
    match &host {
        OutboundHost::Ipv4(address) => {
            validate_webhook_literal(IpAddr::V4(*address), allow_private_network)?;
        }
        OutboundHost::Ipv6(address) => {
            validate_webhook_literal(IpAddr::V6(*address), allow_private_network)?;
        }
        OutboundHost::Domain { normalized, .. } => {
            // The shared host type already folded ASCII case and the trailing root dot, so
            // `router.local.` cannot pass as a public name any more.
            if !allow_private_network && domain_matches_any(normalized, &LOCAL_HOST_SUFFIXES) {
                return Err(WebhookUrlError::PrivateNetwork);
            }
        }
    }

    Ok(url)
}

/// The literal half of the webhook URL policy: a dangerous reserved address is never a destination,
/// and a private one needs the explicit administrator approval.
pub(super) fn validate_webhook_literal(
    address: IpAddr,
    allow_private_network: bool,
) -> Result<(), WebhookUrlError> {
    if is_dangerous_address(address) {
        return Err(WebhookUrlError::DangerousAddress);
    }
    if !allow_private_network && is_private_address(address) {
        return Err(WebhookUrlError::PrivateNetwork);
    }
    Ok(())
}

pub fn canonical_signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut message = Vec::with_capacity(timestamp.len() + 1 + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    let digest = hmac_sha256(secret.as_bytes(), &message);
    let mut encoded = String::with_capacity(7 + digest.len() * 2);
    encoded.push_str("sha256=");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

type HmacSha256 = Hmac<Sha256>;

pub(super) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = match HmacSha256::new_from_slice(key) {
        Ok(mac) => mac,
        Err(_) => {
            // `Hmac<Sha256>` accepts keys of any length; this branch cannot trigger at runtime
            // and keeps production code free of `unwrap`/`expect`/`panic`.
            let mut block = [0_u8; 64];
            block[..32].copy_from_slice(&Sha256::digest(key));
            HmacSha256::new(&block.into())
        }
    };
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// Whether an address must never be a webhook destination, even when the administrator approved the
/// private network: unspecified, link-local (cloud metadata), multicast and broadcast ranges.
///
/// Shared with the notifier plugin SDK destination guard so both keep one classification.
pub(crate) fn is_dangerous_address(address: IpAddr) -> bool {
    match canonical_ip(address) {
        IpAddr::V4(value) => {
            let [first, second, third, _] = value.octets();
            value.is_unspecified()
                || value.is_link_local()
                || value.is_multicast()
                || ipv4_is_this_network(value)
                // Alibaba Cloud metadata service (inside 100.64/10 CGNAT).
                || value.octets() == [100, 100, 100, 200]
                // Documentation, 6to4 relay anycast, 240/4 reserved & limited broadcast.
                || matches!(
                    (first, second, third),
                    (192, 0, 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
                )
                || first >= 240
        }
        IpAddr::V6(value) => {
            let segments = value.segments();
            let is_tunnel = segments[0] == 0x2002
                || (segments[0] == 0x2001 && segments[1] == 0)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b);
            let is_documentation = (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] & 0xfff0) == 0x3ff0;
            let is_discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
            let is_deprecated_site_local = (segments[0] & 0xffc0) == 0xfec0;
            let is_aws_imds_v6 = segments == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            value.is_unspecified()
                || value.is_multicast()
                || value.is_unicast_link_local()
                || is_tunnel
                || is_documentation
                || is_discard
                || is_deprecated_site_local
                || is_aws_imds_v6
        }
    }
}

/// Whether an address is a loopback, private or link-local destination that the host only permits
/// after an explicit private-network approval.
///
/// Shared with the notifier plugin SDK destination guard so both keep one classification.
pub(crate) fn is_private_address(address: IpAddr) -> bool {
    match canonical_ip(address) {
        IpAddr::V4(value) => {
            value.is_private()
                || value.is_loopback()
                || value.is_link_local()
                || ipv4_is_carrier_grade_nat(value)
                || ipv4_is_benchmark(value)
                || ipv4_is_ietf_protocol_assignment(value)
        }
        IpAddr::V6(value) => {
            value.is_loopback() || value.is_unicast_link_local() || value.is_unique_local()
        }
    }
}

pub(super) fn validate_name(value: &str) -> Result<&str, WebhookError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_NAME_LENGTH {
        return Err(WebhookError::Invalid(
            "webhook name must be between 1 and 128 characters".to_owned(),
        ));
    }
    Ok(value)
}

pub(super) fn validate_destination(
    value: &str,
    allow_private_network: bool,
) -> Result<Url, WebhookError> {
    if value.trim().len() > MAX_URL_LENGTH {
        return Err(WebhookError::Invalid("webhook URL is too long".to_owned()));
    }
    validate_webhook_url(value, allow_private_network)
        .map_err(|error| WebhookError::Invalid(error.to_string()))
}

pub(super) fn normalize_event_types(values: &[String]) -> Result<Vec<String>, WebhookError> {
    let mut result = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| {
            WebhookEventType::from_wire_name(value)
                .map(|event_type| event_type.as_str().to_owned())
                .ok_or_else(|| WebhookError::Invalid("unknown webhook event type".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    result.sort();
    result.dedup();
    Ok(result)
}

pub(super) fn normalize_payload_format(value: &str) -> Result<WebhookPayloadFormat, WebhookError> {
    WebhookPayloadFormat::from_wire_name(value)
        .ok_or_else(|| WebhookError::Invalid("unknown webhook payload format".to_owned()))
}

pub(super) fn event_types_from_json(value: &str) -> Result<Vec<String>, WebhookError> {
    let values = serde_json::from_str::<Vec<String>>(value)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    normalize_event_types(&values)
}

pub(super) fn normalize_or_generate_secret(value: Option<&str>) -> Result<String, WebhookError> {
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if let Some(value) = value {
        if !(16..=256).contains(&value.len()) {
            return Err(WebhookError::Invalid(
                "webhook secret must be between 16 and 256 bytes".to_owned(),
            ));
        }
        return Ok(value.to_owned());
    }
    generate_secret()
}

/// Normalizes a third-party credential submitted by an administrator.
///
/// Channel credentials (Bark device keys, WeCom corp secrets, bot webhook keys, SMTP passwords) are
/// issued by the provider, so the host must not impose the webhook HMAC length rule; it only
/// rejects values that cannot be forwarded safely.
pub(super) fn normalize_provider_credential(value: &str) -> Result<String, WebhookError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(WebhookError::Invalid(
            "notification provider credential is required".to_owned(),
        ));
    }
    if value.chars().count() > MAX_PROVIDER_CREDENTIAL_CHARS {
        return Err(WebhookError::Invalid(
            "notification provider credential is too long".to_owned(),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(WebhookError::Invalid(
            "notification provider credential must not contain control characters".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

pub(super) fn generate_secret() -> Result<String, WebhookError> {
    let mut bytes = [0_u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| WebhookError::RequestSetup(error.to_string()))?;
    Ok(format!("lux_wh_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

/// A webhook destination whose URL and resolver answer both passed the policy.
pub(super) struct WebhookTarget {
    /// The authority as the request carries it, which is also the resolver-override key.
    pub(super) host: String,
    /// The checked address set the delivery client must be pinned to. Empty for an IP literal,
    /// which DNS cannot redirect.
    pub(super) addresses: Vec<SocketAddr>,
}

/// Resolves a webhook destination and checks the whole answer.
///
/// One dangerous address rejects the answer even when the administrator approved private networks;
/// a private address needs that approval. The checked addresses are what the delivery connects to,
/// so a second DNS answer can never redirect it.
pub(super) async fn resolve_webhook_address(
    url: &Url,
    allow_private_network: bool,
) -> Result<WebhookTarget, WebhookError> {
    let host = OutboundHost::from_url(url)
        .ok_or_else(|| WebhookError::Invalid("webhook URL host is missing".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| WebhookError::Invalid("webhook URL port is missing".to_owned()))?;
    let Some(request_host) = host.request_host() else {
        // `validate_destination` already classified the literal; there is nothing to resolve.
        return Ok(WebhookTarget {
            host: url.host_str().unwrap_or_default().to_owned(),
            addresses: Vec::new(),
        });
    };
    let addresses = resolve_checked_addresses(&SystemHostResolver, request_host, port, |address| {
        !is_dangerous_address(address)
    })
    .await
    .map_err(webhook_resolution_error)?;
    if !allow_private_network
        && addresses
            .iter()
            .any(|address| is_private_address(address.ip()))
    {
        return Err(WebhookError::Invalid(
            "webhook host resolves to a private address".to_owned(),
        ));
    }
    Ok(WebhookTarget {
        host: request_host.to_owned(),
        addresses,
    })
}

pub(super) fn webhook_resolution_error(error: HostResolutionError) -> WebhookError {
    match error {
        HostResolutionError::Lookup(_) => {
            WebhookError::RequestSetup("webhook host could not be resolved".to_owned())
        }
        HostResolutionError::Check(AddressCheckError::Empty) => {
            WebhookError::RequestSetup("webhook host has no resolved address".to_owned())
        }
        HostResolutionError::Check(AddressCheckError::Rejected) => {
            WebhookError::Invalid("webhook host resolves to a reserved address".to_owned())
        }
    }
}

pub(super) fn destination_view(
    destination: StoredNotificationDestination,
    secret_configured: bool,
) -> Result<WebhookDestinationView, WebhookError> {
    let provider_config = serde_json::from_str(&destination.provider_config_json)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    Ok(WebhookDestinationView {
        id: destination.id,
        name: destination.name,
        url: destination.url,
        enabled: destination.enabled,
        allow_private_network: destination.allow_private_network,
        event_types: event_types_from_json(&destination.event_types_json)?,
        payload_format: normalize_payload_format(&destination.payload_format)?
            .as_str()
            .to_owned(),
        provider_plugin_id: destination.provider_plugin_id,
        provider_config,
        secret_configured,
        created_at: destination.created_at,
        updated_at: destination.updated_at,
    })
}

pub(super) fn validate_provider_id(value: &str) -> Result<&str, WebhookError> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(WebhookError::Invalid(
            "notification provider ID is invalid".to_owned(),
        ));
    }
    Ok(value)
}

pub(super) fn provider_config_json(value: &Value) -> Result<String, WebhookError> {
    let Some(object) = value.as_object() else {
        return Err(WebhookError::Invalid(
            "notification provider config must be an object".to_owned(),
        ));
    };
    if object.keys().any(|key| {
        let key = key.to_ascii_lowercase();
        ["secret", "token", "password", "apikey", "api_key"]
            .iter()
            .any(|sensitive| key.contains(sensitive))
    }) || value_contains_secret_key(value)
    {
        return Err(WebhookError::Invalid(
            "provider secrets must be sent through the secret field".to_owned(),
        ));
    }
    let encoded = serde_json::to_string(value)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    if encoded.len() > 64 * 1024 {
        return Err(WebhookError::Invalid(
            "notification provider config is too large".to_owned(),
        ));
    }
    Ok(encoded)
}

pub(super) fn value_contains_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            (["secret", "token", "password", "apikey", "api_key"])
                .iter()
                .any(|sensitive| key.contains(sensitive))
                || value_contains_secret_key(value)
        }),
        Value::Array(values) => values.iter().any(value_contains_secret_key),
        _ => false,
    }
}

pub(super) fn validate_optional_provider_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Option<Url>, WebhookError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() > MAX_URL_LENGTH {
        return Err(WebhookError::Invalid("webhook URL is too long".to_owned()));
    }
    validate_provider_target_url(value, allow_private_network)
        .map(Some)
        .map_err(|error| WebhookError::Invalid(error.to_string()))
}

pub(super) async fn validate_provider(
    service: &WebhookService,
    provider_plugin_id: &str,
    config: &Value,
    validate_values: bool,
) -> Result<(), WebhookError> {
    provider_config_json(config)?;
    if provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID {
        return Ok(());
    }
    let plugins = service.plugins.as_ref().ok_or_else(|| {
        WebhookError::Plugin("notification plugin service is unavailable".to_owned())
    })?;
    plugins
        .validate_notification_provider(provider_plugin_id)
        .await
        .map_err(|error| WebhookError::Plugin(error.to_string()))?;
    if !validate_values {
        return Ok(());
    }
    let fields = plugins
        .notification_provider_config_fields(provider_plugin_id)
        .await
        .map_err(|error| WebhookError::Plugin(error.to_string()))?;
    validate_provider_config_values(&fields, config)
}

/// Validates a notification target config against the fields the provider declared.
///
/// The config reaches the plugin verbatim, so a value the manifest does not describe (an unknown
/// key, a wrong type, an invalid option, a missing required field) is rejected here instead of
/// being silently forwarded.
pub(super) fn validate_provider_config_values(
    fields: &[PluginConfigField],
    config: &Value,
) -> Result<(), WebhookError> {
    let Some(object) = config.as_object() else {
        return Err(WebhookError::Invalid(
            "notification provider config must be an object".to_owned(),
        ));
    };
    if let Some(unknown) = object
        .keys()
        .find(|key| !fields.iter().any(|field| field.key == **key))
    {
        return Err(WebhookError::Invalid(format!(
            "unknown notification provider config field: {unknown}"
        )));
    }
    for field in fields {
        match object.get(&field.key) {
            None | Some(Value::Null) => {
                if field.required {
                    return Err(WebhookError::Invalid(format!(
                        "notification provider config field is required: {}",
                        field.key
                    )));
                }
            }
            Some(value) => validate_provider_config_value(field, value)?,
        }
    }
    Ok(())
}

pub(super) fn validate_provider_config_value(
    field: &PluginConfigField,
    value: &Value,
) -> Result<(), WebhookError> {
    let invalid = || {
        WebhookError::Invalid(format!(
            "notification provider config field is invalid: {}",
            field.key
        ))
    };
    match field.input_type.as_str() {
        "text" | "textarea" | "password" => {
            let Some(text) = value.as_str() else {
                return Err(invalid());
            };
            if text.chars().count() > 4096 || (field.required && text.trim().is_empty()) {
                return Err(invalid());
            }
        }
        "toggle" => {
            if !value.is_boolean() {
                return Err(invalid());
            }
        }
        "number" => {
            let Some(number) = value.as_i64() else {
                return Err(invalid());
            };
            if field.minimum.is_some_and(|minimum| number < minimum)
                || field.maximum.is_some_and(|maximum| number > maximum)
            {
                return Err(invalid());
            }
        }
        "select" => {
            if field.multiple {
                let Some(values) = value.as_array() else {
                    return Err(invalid());
                };
                if field.required && values.is_empty() {
                    return Err(invalid());
                }
                if values
                    .iter()
                    .any(|value| !provider_config_option_is_valid(field, value))
                {
                    return Err(invalid());
                }
            } else if !provider_config_option_is_valid(field, value) {
                return Err(invalid());
            }
        }
        // Notification providers cannot declare image fields, and an unknown type is already
        // rejected when the manifest is validated.
        _ => return Err(invalid()),
    }
    Ok(())
}

pub(super) fn provider_config_option_is_valid(field: &PluginConfigField, value: &Value) -> bool {
    let Some(candidate) = value.as_str() else {
        return false;
    };
    // Dynamic options (for example media library IDs) cannot be resolved for a notification
    // target here, so the value is only checked for shape.
    field.options_source.is_some() || field.options.iter().any(|option| option.value == candidate)
}

pub(super) fn delivery_view(delivery: StoredNotificationDelivery) -> WebhookDeliveryView {
    let (title, content) = delivery_display_fields(&delivery.payload_json);
    WebhookDeliveryView {
        id: delivery.id,
        event_id: delivery.event_id,
        destination_id: delivery.destination_id,
        destination_name: delivery.destination_name,
        event_type: delivery.event_type,
        title,
        content,
        status: delivery.status,
        attempt_count: delivery.attempt_count,
        next_attempt_at: delivery.next_attempt_at,
        last_http_status: delivery.last_http_status,
        last_error: delivery.last_error,
        delivered_at: delivery.delivered_at,
        created_at: delivery.created_at,
        updated_at: delivery.updated_at,
    }
}

pub(super) fn delivery_display_fields(payload_json: &str) -> (Option<String>, Option<String>) {
    let Ok(Value::Object(payload)) = serde_json::from_str(payload_json) else {
        return (None, None);
    };
    (
        bounded_display_string(payload.get("title")),
        bounded_display_string(payload.get("content")),
    )
}

pub(super) fn bounded_display_string(value: Option<&Value>) -> Option<String> {
    let value = value.and_then(Value::as_str)?.trim();
    (!value.is_empty()).then(|| value.chars().take(4096).collect())
}

pub(super) async fn read_secret_map(path: &Path) -> Result<BTreeMap<String, String>, WebhookError> {
    let contents = match fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(WebhookError::Io(error)),
    };
    serde_json::from_str(&contents).map_err(|error| WebhookError::Serialization(error.to_string()))
}

pub(super) async fn write_secret_map(
    path: &Path,
    secrets: &BTreeMap<String, String>,
) -> Result<(), WebhookError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let contents = serde_json::to_vec_pretty(secrets)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    let path = path.to_owned();
    let temporary = path.with_file_name(format!(
        ".{WEBHOOK_SECRET_FILE}.{}.tmp",
        uuid::Uuid::now_v7()
    ));
    tokio::task::spawn_blocking(move || {
        use std::{fs::OpenOptions, io::Write};
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        std::fs::set_permissions(
            &temporary,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )?;
        let write_result = file.write_all(&contents).and_then(|()| file.sync_all());
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        drop(file);
        if let Err(error) = std::fs::rename(&temporary, &path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        #[cfg(unix)]
        if let Some(parent) = path.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })
    .await
    .map_err(|error| WebhookError::Io(io::Error::other(error.to_string())))?
    .map_err(WebhookError::Io)
}

pub(super) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

pub(super) fn retry_delay(attempt_count: i64) -> i64 {
    match attempt_count {
        0 | 1 => 1,
        2 => 10,
        3 => 60,
        4 => 300,
        5 => 1_800,
        _ => 7_200,
    }
}

pub(super) fn is_retryable_http_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error()
}

pub(super) fn parse_retry_after(value: Option<&str>, now: SystemTime) -> Option<i64> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        let seconds = match i64::try_from(seconds) {
            Ok(seconds) => seconds,
            Err(_) => MAX_RETRY_DELAY_SECONDS,
        };
        return Some(seconds.min(MAX_RETRY_DELAY_SECONDS));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    let seconds = retry_at
        .duration_since(now)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0);
    Some(seconds.min(MAX_RETRY_DELAY_SECONDS))
}

pub(super) fn public_error_message(error: &WebhookError) -> String {
    error
        .to_string()
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(512)
        .collect()
}

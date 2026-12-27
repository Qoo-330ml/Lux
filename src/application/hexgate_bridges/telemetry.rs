//! Bridge 5: Non-blocking Lux ResourceMetrics -> Hexgate SystemTelemetrySampler.

use hexgate_core::{HostTelemetryBridge, HostTelemetrySnapshot};

use crate::observability::resources::ResourceMetrics;

/// Serves Hexgate's telemetry sampler from Lux's cached [`ResourceMetrics`] so Hexgate never
/// spawns `ps`/`vm_stat` subprocesses or executes blocking `/proc` I/O on Tokio core workers.
#[derive(Clone)]
pub(crate) struct LuxTelemetryBridge {
    resources: ResourceMetrics,
}

impl LuxTelemetryBridge {
    pub(crate) fn new(resources: ResourceMetrics) -> Self {
        Self { resources }
    }
}

impl HostTelemetryBridge for LuxTelemetryBridge {
    fn sample_non_blocking(&self) -> Option<HostTelemetrySnapshot> {
        let (cpu_percent, mem_used_bytes, mem_total_bytes, process_rss_bytes) =
            self.resources.try_cached_host_telemetry();
        Some(HostTelemetrySnapshot {
            cpu_percent,
            mem_used_bytes,
            mem_total_bytes,
            process_rss_bytes,
            uptime_secs: self.resources.uptime_seconds(),
        })
    }
}

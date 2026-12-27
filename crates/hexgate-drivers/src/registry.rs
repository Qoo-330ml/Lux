use std::collections::HashSet;
use std::sync::Arc;

use dashmap::DashMap;
use hexgate_core::{StorageDriver, VfsKind};
use serde::Serialize;

use crate::openlist::OpenListDriver;
use crate::webdav::WebDavDriver;

#[derive(Debug, Clone, Serialize)]
pub struct DriverSummary {
    pub name: String,
    pub kind: VfsKind,
    pub insecure_tls: bool,
}

/// Lock-free runtime registry of all configured storage drivers (115, 123pan, alipan, cloud189,
/// guangyapan, openlist, webdav, local) along with per-driver TLS skip-verify metadata.
#[derive(Clone, Default)]
pub struct DriverRegistry {
    drivers: Arc<DashMap<String, Arc<dyn StorageDriver>>>,
    insecure_tls: Arc<DashMap<String, bool>>,
}

impl DriverRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, name: impl Into<String>, driver: Arc<dyn StorageDriver>) {
        self.register_with_tls(name, driver, false);
    }

    /// Register a storage driver along with its `insecure_tls` setting so downstream HTTP
    /// proxies (`redirect302`, `filemanager`) can honor TLS skip-verify consistently.
    pub fn register_with_tls(
        &self,
        name: impl Into<String>,
        driver: Arc<dyn StorageDriver>,
        insecure_tls: bool,
    ) {
        let key = name.into();
        self.drivers.insert(key.clone(), driver);
        if insecure_tls {
            self.insecure_tls.insert(key, true);
        } else {
            self.insecure_tls.remove(&key);
        }
    }

    /// Register an `OpenListDriver` while automatically capturing its `insecure_tls()` setting.
    pub fn register_openlist(&self, name: impl Into<String>, driver: Arc<OpenListDriver>) {
        let insecure = driver.insecure_tls();
        self.register_with_tls(name, driver, insecure);
    }

    /// Register a `WebDavDriver` while automatically capturing its `insecure_tls()` setting.
    pub fn register_webdav(&self, name: impl Into<String>, driver: Arc<WebDavDriver>) {
        let insecure = driver.insecure_tls();
        self.register_with_tls(name, driver, insecure);
    }

    /// Update the recorded `insecure_tls` flag for a registered driver ID/name.
    pub fn set_insecure_tls(&self, id: &str, insecure_tls: bool) {
        let key = id.trim();
        if key.is_empty() {
            return;
        }
        if insecure_tls {
            self.insecure_tls.insert(key.to_owned(), true);
        } else {
            self.insecure_tls.remove(key);
        }
    }

    /// Report whether the registered driver identified by `id` has `insecure_tls` enabled.
    pub fn driver_insecure_tls(&self, id: &str) -> bool {
        let key = id.trim();
        if key.is_empty() {
            return false;
        }
        self.insecure_tls
            .get(key)
            .map(|v| *v.value())
            .unwrap_or(false)
    }

    pub fn unregister(&self, name: &str) {
        self.drivers.remove(name);
        self.insecure_tls.remove(name);
    }

    pub fn clear(&self) {
        self.drivers.clear();
        self.insecure_tls.clear();
    }

    /// Retain only drivers whose keys appear in `keep`, pruning stale entries from both
    /// `drivers` and `insecure_tls` in place without introducing a `clear()` empty window.
    pub fn retain_keys(&self, keep: &HashSet<String>) {
        self.drivers.retain(|k, _| keep.contains(k));
        self.insecure_tls.retain(|k, _| keep.contains(k));
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn StorageDriver>> {
        self.drivers.get(name).map(|v| v.value().clone())
    }

    pub fn default_115(&self) -> Option<Arc<dyn StorageDriver>> {
        if let Some(primary) = self.get("115") {
            return Some(primary);
        }
        self.drivers
            .iter()
            .find(|e| e.value().kind() == VfsKind::P115)
            .map(|e| e.value().clone())
    }

    pub fn list(&self) -> Vec<DriverSummary> {
        self.drivers
            .iter()
            .map(|e| {
                let name = e.key().clone();
                let insecure_tls = self.driver_insecure_tls(&name);
                DriverSummary {
                    name,
                    kind: e.value().kind(),
                    insecure_tls,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openlist::OpenListConfig;
    use crate::webdav::WebDavConfig;

    #[test]
    fn tracks_driver_insecure_tls_across_register_update_and_remove() {
        let reg = DriverRegistry::new();
        let ol = Arc::new(OpenListDriver::new_with_config(OpenListConfig {
            name: "ol1".into(),
            base_url: "https://127.0.0.1:5244".into(),
            insecure_tls: true,
            ..Default::default()
        }));
        let dav = Arc::new(WebDavDriver::new_with_config(WebDavConfig {
            name: "dav1".into(),
            base_url: "https://127.0.0.1:8443/dav".into(),
            insecure_tls: false,
            ..Default::default()
        }));

        reg.register_openlist("ol1", ol);
        reg.register_webdav("dav1", dav);

        assert!(reg.driver_insecure_tls("ol1"));
        assert!(!reg.driver_insecure_tls("dav1"));
        assert!(!reg.driver_insecure_tls("missing"));

        reg.set_insecure_tls("dav1", true);
        assert!(reg.driver_insecure_tls("dav1"));

        reg.unregister("ol1");
        assert!(!reg.driver_insecure_tls("ol1"));

        reg.clear();
        assert!(!reg.driver_insecure_tls("dav1"));
    }

    #[test]
    fn retain_keys_prunes_stale_drivers_and_tls_flags_in_place() {
        let reg = DriverRegistry::new();
        let ol_keep = Arc::new(OpenListDriver::new_with_config(OpenListConfig {
            name: "ol-keep".into(),
            base_url: "https://127.0.0.1:5244".into(),
            insecure_tls: true,
            ..Default::default()
        }));
        let ol_drop = Arc::new(OpenListDriver::new_with_config(OpenListConfig {
            name: "ol-drop".into(),
            base_url: "https://127.0.0.1:5245".into(),
            insecure_tls: true,
            ..Default::default()
        }));
        let dav_keep = Arc::new(WebDavDriver::new_with_config(WebDavConfig {
            name: "dav-keep".into(),
            base_url: "https://127.0.0.1:8443/dav".into(),
            insecure_tls: false,
            ..Default::default()
        }));

        reg.register_openlist("ol-keep", ol_keep);
        reg.register_openlist("ol-drop", ol_drop);
        reg.register_webdav("dav-keep", dav_keep);
        reg.set_insecure_tls("orphan-tls", true);

        let keep: HashSet<String> = ["ol-keep", "dav-keep"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        reg.retain_keys(&keep);

        assert!(reg.get("ol-keep").is_some());
        assert!(reg.get("dav-keep").is_some());
        assert!(reg.get("ol-drop").is_none());
        assert!(reg.driver_insecure_tls("ol-keep"));
        assert!(!reg.driver_insecure_tls("dav-keep"));
        assert!(!reg.driver_insecure_tls("ol-drop"));
        assert!(!reg.driver_insecure_tls("orphan-tls"));
        assert_eq!(reg.list().len(), 2);

        reg.retain_keys(&HashSet::new());
        assert!(reg.list().is_empty());
        assert!(!reg.driver_insecure_tls("ol-keep"));
    }
}

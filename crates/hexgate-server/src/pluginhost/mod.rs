//! External `vfs.v1` Unix Domain Socket (UDS) plugin host, remote trait adapters,
//! binary architecture validator, and hot-installable plugin package installer.

pub mod adapters;
pub mod binfmt;
pub mod client;
pub mod installer;
pub mod manager;

pub use adapters::{RemoteDownloaderClient, RemoteSourceClient, RemoteVfsDriver};
pub use binfmt::{
    BinaryInfo, host_arch, host_os, host_platform, inspect_binary, inspect_binary_file,
    validate_binary_file_for_current_platform, validate_binary_for_current_platform,
    validate_binary_for_platform,
};
pub use client::{
    MAX_UI_ASSET_BYTES, PLUGIN_MAGIC_ENV, PLUGIN_MAGIC_VALUE, PluginDownloaderGetRequest,
    PluginDownloaderListRequest, PluginDownloaderListResponse, PluginDownloaderStatusResponse,
    PluginDownloaderSubmitRequest, PluginDownloaderSubmitResponse, PluginDownloaderTask,
    PluginEntry, PluginHealth, PluginSourceDetailRequest, PluginSourceFeedRequest,
    PluginSourceItemsResponse, PluginSourcePayloadRequest, PluginSourceSearchRequest,
    PluginSpaceInfo, PluginStreamRequest, PluginStreamResolution, UdsPluginClient, VFS_API_VERSION,
    sanitize_ui_asset_path,
};
pub use installer::{
    CheckUpdateResult, HostEnvironmentInfo, InspectUrlRequest, InspectUrlResult,
    InstallBytesOptions, InstallError, InstallResult, InstallUrlRequest, InstalledPluginRecord,
    InstalledPluginView, MAX_EXTRACT_BYTES, MAX_MANIFEST_BYTES, MAX_UPLOAD_BYTES,
    PLUGIN_PACKAGE_SCHEMA_V1, PLUGIN_REGISTRY_SCHEMA_V1, PackageArtifactSpec, PluginInstaller,
    PluginPackageManifest, PluginRegistryEntry, PluginRegistryIndex, UninstallResult,
    extract_remote_url_and_auth, is_install_enabled,
};
pub use manager::{
    BINARY_PREFIX_DOWNLOADER, BINARY_PREFIX_DRIVER, BINARY_PREFIX_SOURCE, BinarySlot,
    ExternalPluginSnapshot, PLUGIN_BINARY_PREFIXES, PluginHostConfig, PluginHostManager,
    ProbedPluginInfo, category_subdir_and_prefix, is_valid_plugin_id, normalize_plugin_id,
    resolve_default_plugin_state_dir, validate_category,
};

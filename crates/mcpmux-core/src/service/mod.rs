//! Domain services
//!
//! Business logic that operates on domain entities via repositories.

pub mod app_settings_service;
mod cimd_fetcher;
mod client_install;
mod config_export;
pub mod credential_profile;
pub mod credential_reuse;
pub mod gateway_port_service;
pub(crate) mod private_library;
mod registry_api_client;
mod server_discovery;
mod server_log_manager;
mod space_service;
mod workspace_snippet;

pub use app_settings_service::{keys, AppSettingsService};
pub use cimd_fetcher::*;
pub use client_install::{cursor_deep_link, vscode_deep_link};
pub use config_export::*;
pub use credential_profile::{CredentialProfileService, ProfileUpdateResult};
pub use credential_reuse::*;
pub use gateway_port_service::{
    allocate_dynamic_port, is_port_available, wait_for_port_available, GatewayPortService,
    PortAllocationError, PortResolution, AUTOSTART_PORT_WAIT, DEFAULT_GATEWAY_PORT,
};
pub use private_library::*;
pub use registry_api_client::*;
pub use server_discovery::*;
pub use server_log_manager::*;
pub use space_service::*;
pub use workspace_snippet::{
    build_entry, find_client, render_config, snippet, ClientSpec, ConfigFileFormat, CLIENTS,
    SERVER_NAME, WORKSPACE_HEADER,
};

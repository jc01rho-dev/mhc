//! omo `packages/account-core`: account sign-in, device registration, and credential
//! storage (SUL-1.0).
//!
//! The ported modules and their status are listed in `parity.d/`; the remaining modules are
//! open scope in `docs/omo-sync/v5.1.99/open-scope.md`.

pub mod account_home;
pub mod accounts_gate;
pub mod bounded_command;
pub mod browser;
pub mod calls;
pub mod credential_lock;
pub mod credential_owner;
pub mod device_flow;
pub mod device_invite;
pub mod device_invite_mint;
pub mod device_invite_refusal;
pub mod device_keys;
pub mod device_name;
pub mod devices;
pub mod enrollment_grant;
pub mod keychain_helper;
pub mod keyring;
pub mod linux_store_route;
pub mod listed_device;
pub mod live_device;
pub mod login_routes;
pub mod login_session;
pub mod loopback;
mod loopback_server;
pub mod machine_device;
pub mod machine_digest;
pub mod machine_reconcile;
pub mod machine_sign_in_decision;
pub mod owned_refresh;
pub mod protocol;
pub mod protocol_request;
pub mod protocol_v2;
pub mod recovery_clock;
pub mod refresh_attempt;
pub mod replace_device;
pub mod secret_service_lock;
pub mod service_session;
pub mod session;
pub mod signed_out_marker;
pub mod state_file_store;
pub mod sync_pin_retire;
pub mod terminal_text;

pub use accounts_gate::{
    Hint, SERVICE_ACCOUNTS_OPEN, SignInRoute, default_sign_in_route, service_accounts_open,
    sign_in_hint, sign_in_route,
};
pub use credential_owner::CredentialOwner;
pub use device_name::{UNNAMED, device_name, device_platform, is_generated_device_name};
pub use listed_device::{ListedDevice, live_devices};
pub use live_device::LiveDevice;
pub use protocol::{
    ApiRefusal, Credentials, DeviceCode, DeviceRef, DeviceTokenGrant, Grant, Limit, MachineDevice,
    Platform, RefusalCode, RefusalContext, RefusalGuidance, ReplaceMismatch, RequestFailure,
    ServiceRefusal, SignInError, Token, WireRefusal, current_service_device, json_request,
    refusal_guidance, refusal_message, service_origin, service_refusal,
};
pub use protocol_request::{ApiRequest, InvalidApiResponse, request_api, resource_of};
pub use terminal_text::terminal_text;

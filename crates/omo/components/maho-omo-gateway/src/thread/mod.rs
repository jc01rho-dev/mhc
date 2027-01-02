//! The session gateway: durable delivery between sessions.
//!
//! Upstream counterpart: `packages/omo-senpi/src/components/thread/`. One upstream file maps to one
//! module here (`gateway/<name>.ts` -> `thread/<name>.rs`).

pub mod adapter;
pub mod address;
pub mod address_book;
pub mod addressing;
pub mod attachment_fence;
pub mod backlog;
pub mod component;
pub mod connection_lost;
pub mod constants;
pub mod consumer;
pub mod contracts_create_params;
pub mod contracts_permission_presets;
pub mod contracts_results;
pub mod contracts_state;
pub mod control;
pub mod control_tools;
pub mod create_tool;
pub mod decision;
pub mod declared_tools;
pub mod delivery_ledger;
pub mod devices_tool;
pub mod drain;
pub mod drain_admit;
pub mod endpoint_controls;
pub mod endpoint_registry;
pub mod engine;
pub mod engine_outdated;
pub mod errors;
pub mod extension_registrations;
pub mod extension_session_await;
pub mod extension_transaction;
pub mod gateway_replies;
pub mod graceful_close_returns;
pub mod harnesses;
pub mod host_view;
pub mod initial_skills;
pub mod intake_admission;
pub mod lazy_live_surface;
pub mod ledger_change;
pub mod live_surface;
pub mod local_entry_page;
pub mod local_read_failure;
pub mod local_transport;
pub mod model_match;
pub mod native;
pub mod opened_by;
pub mod operation_errors;
pub mod paged_reader;
pub mod provenance;
pub mod provenance_config;
pub mod provenance_record;
pub mod provenance_resolver;
pub mod queued_turns;
pub mod read_cursor;
pub mod read_item;
pub mod read_ops;
pub mod reader;
pub mod reader_file_window;
pub mod registration;
pub mod remote;
pub mod reply_permission;
pub mod reply_target;
pub mod result;
pub mod retired;
pub mod retired_failure;
pub mod run_alerts;
pub mod run_context;
pub mod same_device_wake;
pub mod schema;
pub mod sdk;
pub mod send_book;
pub mod session_args_schema;
pub mod session_wait_types;
pub mod store;
pub mod store_api;
pub mod store_extension_facade;
pub mod store_extension_ops;
pub mod store_ledger_ops;
pub use store_extension_session_ops as extension_session_ops;
pub mod store_extension_session_ops;
pub mod store_extensions;
pub mod store_ops;
pub mod store_ownership;
pub mod store_tool_receipts;
pub mod store_woken_facade;
pub mod store_woken_ops;
pub mod store_worker;
pub mod subsession_notice;
pub mod thread_row;
pub mod thread_state;
pub mod tool_receipts;
pub mod tools;
pub mod tui_turn;
pub mod turn_reservation;
pub mod types;
pub mod wake;
pub mod wake_wiring;
pub mod woken_types;
pub mod worktree;

pub use adapter::{
    Admission, DeliverySender, DrainWakeEvent, EndpointLiveness, GatewayAdmissionKind,
    GatewayEndpointPort, GatewayEndpointRef, GatewayWakeReply, ReleaseSessionReply,
    SessionAdmissionGate, SessionRuntimePort, WakeReason,
};
pub use constants::{
    GATEWAY_BUSY_TIMEOUT_MS, GATEWAY_LOCK_WAIT_MAX_MS, GATEWAY_PROVENANCE_SENTENCE, MAX_HOPS,
};
pub use engine::{
    GatewayDeliverRequest, GatewayEngine, GatewayEngineOptions, GatewayResolution, GatewayResolve,
    GatewayTarget,
};
pub use errors::{ThreadErrorCode, ThreadToolFailure, thread_tool_failure};
pub use operation_errors::{
    THREAD_OPERATION_ERROR_CODES, THREAD_WIRE_ONLY_CODES, ThreadOperationErrorCode,
    is_thread_operation_error_code, thread_operation_failure,
};
pub use provenance::{delivery_provenance_line, delivery_sender, render_delivery_text};
pub use provenance_record::{PROVENANCE_MIGRATION, is_provenance};
pub use provenance_resolver::{ProvenanceRuntime, ProvenanceWorkspace, resolve_provenance};
pub use schema::{GATEWAY_MIGRATIONS, GATEWAY_TABLES, GatewaySchemaVersionError};
pub use store::{GatewayStoreOptions, SqliteGatewayStore, create_gateway_store};
pub use store_api::{GatewayStoreApi, SharedGatewayStore};
pub use store_extensions::{
    DeclaredSessionOp, SessionCaller, StoreExtensionRegistration, StoreExtensionResult,
};
pub use types::{
    DeliveryRow, EnqueueRequest, GatewayDeliveryMode, GatewayDeliveryResult, GatewaySender,
    Provenance,
};

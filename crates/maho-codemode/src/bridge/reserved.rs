pub const RESERVED_AGENT_TOOL: &str = "__agent__";
pub const RESERVED_OUTPUT_TOOL: &str = "__output__";
pub const RESERVED_SCHEMA_TOOL: &str = "__schema__";
pub const RESERVED_PACKAGES_INSTALL_TOOL: &str = "__packages_install__";
/// The JS kernel's fill-by-reference hook (senpi#7945): resolves a secret reference for the browser library,
/// never for the model.
pub const RESERVED_SECRET_FILL_TOOL: &str = "__secret_fill__";
pub const RESERVED_WAIT_TOOL: &str = "__wait__";
pub const RESERVED_HANDLE_STATUS_TOOL: &str = "__handle_status__";
pub const RESERVED_HANDLE_OUTPUT_TOOL: &str = "__handle_output__";
pub const RESERVED_HANDLE_SEND_TOOL: &str = "__handle_send__";
pub const RESERVED_HANDLE_CANCEL_TOOL: &str = "__handle_cancel__";
pub const TIMEOUT_PAUSE_OP: &str = "timeout-pause";
pub const TIMEOUT_RESUME_OP: &str = "timeout-resume";
pub const INTERRUPT_ACK_OP: &str = "interrupt-ack";
/// A JS cell's `scope().monitor()` holds (`held: true`) or released (`held: false`) the watch `bashId`.
pub const SCOPE_MONITOR_OP: &str = "scope-monitor";
pub const CHILD_LIFECYCLE_OP: &str = "child";

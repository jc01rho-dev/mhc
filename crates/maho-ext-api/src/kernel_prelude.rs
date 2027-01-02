//! Port of senpi `core/extensions/kernel-prelude.ts`: the eval kernel globals no extension may define.

pub const KERNEL_BUILTIN_GLOBALS: &[&str] = &[
    "agent",
    "completion",
    "display",
    "env",
    "log",
    "output",
    "parallel",
    "phase",
    "pipeline",
    "print",
    "read",
    "tool",
    "tool_schema",
    "tools",
    "workpool",
    "write",
];

pub fn is_kernel_global_reserved(name: &str) -> bool {
    KERNEL_BUILTIN_GLOBALS.contains(&name) || name.starts_with("__")
}

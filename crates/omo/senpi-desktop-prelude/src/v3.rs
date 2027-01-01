//! Native Rust port of `@oh-my-opencode/omo-computer-prelude` (`10b7f7a9d3`, stop
//! receipts `e0a6539e0`, bare-report stops `79ae14713`): standalone JS and Python eval
//! helpers for computer-use v3, kept separate from the v2 [`crate::ComputerPreludeAssets`]
//! facade so v2 `computer.window(id)` retains its snapshot-handle contract.

/// Standalone JS helper factory (`createComputerPrelude(tool)`), ported from
/// `packages/omo-computer-prelude/src/functions.ts`.
pub const V3_FUNCTIONS_JS: &str = include_str!("v3_functions.js");

/// Standalone Python helper module (`Computer(tool)`), ported from
/// `packages/omo-computer-prelude/src/computer.py`.
pub const V3_COMPUTER_PY: &str = include_str!("v3_computer.py");

/// Standalone computer-use v3 eval prelude assets (`createComputerPrelude` in JS,
/// `Computer` in Python).
pub struct ComputerV3PreludeAssets;

impl ComputerV3PreludeAssets {
    pub const fn javascript() -> &'static str {
        V3_FUNCTIONS_JS
    }

    pub const fn python() -> &'static str {
        V3_COMPUTER_PY
    }
}

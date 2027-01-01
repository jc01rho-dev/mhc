//! Wayland libei input, ScreenCast capture, compositor probes and the stop ladder.
// `eprintln!` panics once nobody reads stderr, which would end a thread or cut a cleanup short.
#![cfg_attr(not(test), deny(clippy::print_stderr))]

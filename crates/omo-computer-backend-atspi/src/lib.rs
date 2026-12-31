//! AT-SPI tree, refs, actions and menus shared by the Linux backends.
// `eprintln!` panics once nobody reads stderr, which would end a thread or cut a cleanup short.
#![cfg_attr(not(test), deny(clippy::print_stderr))]

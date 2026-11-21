//! `fixture`, a small `wasm32-wasip1` command written in C: the tests' example
//! of a program that isn't JavaScript.
//!
//! `fixture.wasm` is committed, so building the workspace needs no extra tools.
//! `build.sh` rebuilds it from `fixture.c` with wasi-sdk (see
//! `scripts/wasi-sdk.sh`), links libpocket, and applies Asyncify with
//! Binaryen's `wasm-opt`, as every C program run in a pocket machine is built.
//!
//! ```text
//! fixture cat [FILE...]    copy each FILE, or stdin, to stdout as it arrives
//! fixture upper            copy stdin to stdout in upper case
//! fixture echo [WORD...]   print the words, separated by spaces
//! fixture sum              add up the integers in stdin and print the total
//! fixture exit CODE [MSG]  print MSG to stderr and exit with CODE
//! fixture spin             loop forever
//! ```

/// The command, ready for `pocket_wasi::Program::new`.
pub const WASM: &[u8] = include_bytes!("../fixture.wasm");

//! Helpers the sandbox's test files share. Each file includes this module
//! and uses some of it.
#![allow(dead_code)]

use pocket_abi::{SysResult, mode};
use pocket_sandbox::Sandbox;

/// Writes `text` to `path` as the host, or panics.
pub(crate) fn write(sandbox: &Sandbox, path: &str, text: &str) {
  sandbox
    .write_file(path, text.as_bytes(), mode::FILE)
    .unwrap_or_else(|error| panic!("write {path}: {error}"));
}

/// Makes `path` and its parents as the host, or panics.
pub(crate) fn mkdir(sandbox: &Sandbox, path: &str) {
  sandbox
    .mkdir_all(path)
    .unwrap_or_else(|error| panic!("mkdir {path}: {error}"));
}

/// The text of the file at `path`, read as the host.
pub(crate) fn read(sandbox: &Sandbox, path: &str) -> SysResult<String> {
  sandbox
    .read_file(path)
    .map(|bytes| String::from_utf8(bytes).expect("utf-8"))
}

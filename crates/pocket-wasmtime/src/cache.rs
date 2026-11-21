use std::path::Path;

use wasmtime::{Engine, Module};

#[cfg(target_os = "linux")]
mod linux;

pub(crate) fn compiled(
  dir: &Path,
  engine: &Engine,
  digest: &[u8; 32],
  compile: impl FnOnce() -> wasmtime::Result<Module>,
) -> wasmtime::Result<Module> {
  #[cfg(target_os = "linux")]
  {
    linux::compiled(dir, engine, digest, compile)
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = (dir, engine, digest);
    compile()
  }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
  use std::cell::Cell;

  use super::*;

  #[test]
  fn unsupported_platforms_compile_from_source() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = Engine::default();
    let count = Cell::new(0);
    for _ in 0..2 {
      compiled(dir.path(), &engine, &[7; 32], || {
        count.set(count.get() + 1);
        Module::new(&engine, b"\0asm\x01\0\0\0")
      })
      .expect("compiled");
    }
    assert_eq!(count.get(), 2);
    assert_eq!(std::fs::read_dir(dir.path()).expect("entries").count(), 0);
  }
}

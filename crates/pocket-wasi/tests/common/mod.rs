//! The probe fixture, built for wasm32-wasip1 and run through Asyncify once
//! per test process. pocket-scheduler's tests use it too.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// The probe's asyncified module.
pub(crate) fn probe() -> &'static [u8] {
  static WASM: OnceLock<Vec<u8>> = OnceLock::new();
  WASM.get_or_init(|| {
    // pocket-wasi's directory, from its own tests or a sibling crate's.
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pocket-wasi");
    let manifest = crate_dir.join("tests/fixtures/probe/Cargo.toml");
    let target = crate_dir.join("../../target/wasi-fixtures");
    // Even a fresh `cargo build` deletes and relinks probe.wasm, so another
    // process's build can leave it missing for a moment. Every process builds
    // and copies it out under this lock, and runs wasm-opt on its own copy.
    std::fs::create_dir_all(&target).expect("creating target/wasi-fixtures");
    let lock = std::fs::File::create(target.join("probe.lock")).expect("probe.lock");
    lock.lock().expect("locking probe.lock");
    let status =
      Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()))
        .args([
          "build",
          "--release",
          "--offline",
          "--target",
          "wasm32-wasip1",
          "--manifest-path",
        ])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .expect("cargo");
    assert!(status.success(), "the probe fixture failed to build");
    let release = target.join("wasm32-wasip1/release");
    let id = std::process::id();
    let built = release.join(format!("probe.{id}.wasm"));
    std::fs::copy(release.join("probe.wasm"), &built).expect("copying probe.wasm");
    drop(lock);
    // nextest runs each test in its own process, and wasm-opt doesn't write
    // its output atomically, so each process instruments into its own file
    // rather than reading one that another process is halfway through writing.
    let asyncified = release.join(format!("probe.asyncified.{id}.wasm"));
    let status = Command::new("sh")
      .arg(crate_dir.join("../../scripts/asyncify.sh"))
      .arg(&built)
      .arg(&asyncified)
      .status()
      .expect("sh");
    assert!(status.success(), "the probe fixture failed to asyncify");
    let wasm = std::fs::read(&asyncified).expect("probe.asyncified.wasm");
    std::fs::remove_file(&built).expect("removing the copy of probe.wasm");
    std::fs::remove_file(&asyncified).expect("removing probe.asyncified.wasm");
    wasm
  })
}

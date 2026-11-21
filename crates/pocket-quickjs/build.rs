use std::path::Path;

fn main() {
  println!("cargo::rerun-if-changed=build.rs");

  let wasm = std::env::var("CARGO_CFG_TARGET_FAMILY")
    .is_ok_and(|family| family.split(',').any(|entry| entry == "wasm"));
  if wasm {
    println!("cargo::rustc-link-arg-cdylib=--export=__stack_pointer");

    // libpocket's cwd.c sends wasi-libc's chdir, getcwd and relative paths to the
    // kernel, so Rust std's `current_dir` (which llrt's `path.resolve` reads) agrees
    // with `process.cwd()`. It goes in whole: libc reaches its overrides only
    // through weak symbols. `src/preview1.rs` defines what it imports.
    let libpocket =
      Path::new(env!("CARGO_MANIFEST_DIR")).join("../pocket-wasi/libpocket");
    println!(
      "cargo::rerun-if-changed={}",
      libpocket.join("libpocket.a").display()
    );
    println!("cargo::rustc-link-search=native={}", libpocket.display());
    println!("cargo::rustc-link-lib=static:+whole-archive=pocket");
  }
}

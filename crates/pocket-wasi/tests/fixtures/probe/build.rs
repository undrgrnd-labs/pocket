use std::path::Path;

fn main() {
  // Asyncify saves Wasm locals but not globals, so a checkpoint has to carry the
  // shadow stack pointer itself; pocket-wasi refuses modules that hide it.
  println!("cargo::rustc-link-arg-bins=--export=__stack_pointer");
  // libpocket routes the working directory to the kernel. It goes in whole:
  // libc reaches its overrides only through weak symbols.
  let libpocket = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../libpocket");
  println!(
    "cargo::rerun-if-changed={}",
    libpocket.join("libpocket.a").display()
  );
  println!("cargo::rustc-link-search=native={}", libpocket.display());
  println!("cargo::rustc-link-lib=static:+whole-archive=pocket");
}

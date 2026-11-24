use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

#[path = "src/wasmtime_config.rs"]
mod wasmtime_config;

const ENGINE_PACKAGE: &str = "pocket-quickjs";
const ENGINE_TARGET: &str = "pocket_quickjs";
const WASM_TARGET: &str = "wasm32-wasip1";
const PRECOMPILED_ENGINE_PATH_ENV: &str = "POCKET_QUICKJS_PRECOMPILED_ENGINE_PATH";
const ENGINE_DIGEST_PATH_ENV: &str = "POCKET_QUICKJS_ENGINE_DIGEST_PATH";
const ENGINE_PATH_ENV: &str = "POCKET_QUICKJS_ENGINE_PATH";
const TARGET_ENV: &str = "POCKET_QUICKJS_TARGET";
/// Where rquickjs-sys looks for the wasi-sdk it compiles `QuickJS` with. Unset,
/// it downloads one with no checksum, so the engine build always sets it.
const WASI_SDK_ENV: &str = "WASI_SDK";
/// Prints the checksum-verified wasi-sdk, installing it on first use.
const WASI_SDK_SCRIPT: &str = "scripts/wasi-sdk.sh";
/// libpocket's own symbols, which the engine exports but its host never uses.
const LIBPOCKET: [&str; 3] = ["__pocket_v1", "__pocket_chdir", "__pocket_getcwd"];

fn main() -> Result<()> {
  let workspace_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    .parent()
    .and_then(Path::parent)
    .context("pocket-wasmtime must sit directly inside crates/")?
    .to_path_buf();

  // Everything the engine build reads: the engine crate and what it links
  // (pocket-abi, the patched llrt_modules), the resolved versions, and the
  // workspace manifest that holds the `runtime-component` profile it builds
  // with. Without these, an edit there would embed a stale engine.
  for watched in [
    "crates/pocket-quickjs",
    "crates/pocket-abi",
    "crates/pocket-wasi/libpocket",
    "vendor/llrt_logging",
    "vendor/llrt_modules",
    "Cargo.lock",
    "Cargo.toml",
    WASI_SDK_SCRIPT,
  ] {
    println!(
      "cargo::rerun-if-changed={}",
      workspace_dir.join(watched).display()
    );
  }

  let engine_wasm = build_engine(&workspace_dir)?;
  println!("cargo::rerun-if-changed={}", engine_wasm.display());
  println!("cargo::rerun-if-changed=src/wasmtime_config.rs");

  let target = env::var("TARGET").context("Cargo must set TARGET")?;
  let config =
    wasmtime_config::config_for_target(&target, pocket_abi::DEFAULT_WASM_STACK_BYTES)
      .map_err(|error| bridge(&error))?;
  let engine = wasmtime::Engine::new(&config).map_err(|error| bridge(&error))?;
  let linked = fs::read(&engine_wasm)
    .with_context(|| format!("failed to read {}", engine_wasm.display()))?;
  let module = serve_preview1_inside(&linked)?;

  let out_dir = PathBuf::from(env::var_os("OUT_DIR").context("Cargo must set OUT_DIR")?);
  let precompiled = engine
    .precompile_module(&module)
    .map_err(|error| bridge(&error))?;

  let precompiled_path = out_dir.join("pocket-quickjs.cwasm");
  fs::write(&precompiled_path, precompiled)
    .with_context(|| format!("failed to write {}", precompiled_path.display()))?;

  println!(
    "cargo::rustc-env={PRECOMPILED_ENGINE_PATH_ENV}={}",
    precompiled_path.display()
  );

  let served_path = out_dir.join("pocket-quickjs.wasm");
  fs::write(&served_path, &module)
    .with_context(|| format!("failed to write {}", served_path.display()))?;
  println!(
    "cargo::rustc-env={ENGINE_PATH_ENV}={}",
    served_path.display()
  );

  let digest_path = out_dir.join("pocket-quickjs.digest");
  fs::write(&digest_path, Sha256::digest(&module))
    .with_context(|| format!("failed to write {}", digest_path.display()))?;
  println!(
    "cargo::rustc-env={ENGINE_DIGEST_PATH_ENV}={}",
    digest_path.display()
  );
  println!("cargo::rustc-env={TARGET_ENV}={target}");

  Ok(())
}

/// Rewires the engine's `wasi_snapshot_preview1` imports to the functions
/// `pocket-quickjs/src/preview1.rs` defines for them, so the engine's only
/// imports are the pocket interface.
///
/// wasi-libc and Rust std import preview1 directly, and std's imports have
/// mangled symbol names, so the linker can't resolve them to the engine's
/// functions by name. This does it after linking instead: each import
/// `wasi_snapshot_preview1.{name}` becomes a local function that calls
/// `__pocket_preview1_{name}`, and those functions stop being exports.
fn serve_preview1_inside(wasm: &[u8]) -> Result<Vec<u8>> {
  const PREVIEW1: &str = "wasi_snapshot_preview1";
  const PREFIX: &str = "__pocket_preview1_";

  let mut module = walrus::Module::from_buffer(wasm)
    .map_err(|error| anyhow::anyhow!("failed to parse the engine: {error:#}"))?;

  let mut imports = Vec::new();
  for import in module
    .imports
    .iter()
    .filter(|import| import.module == PREVIEW1)
  {
    let walrus::ImportKind::Function(function) = import.kind else {
      bail!(
        "the engine imports {PREVIEW1}.{}, which is not a function",
        import.name
      );
    };
    imports.push((import.name.clone(), function));
  }

  let mut unserved = Vec::new();
  for (name, import) in imports {
    let Some(served) = module.funcs.by_name(&format!("{PREFIX}{name}")) else {
      unserved.push(name);
      continue;
    };
    let wanted = module.types.get(module.funcs.get(import).ty());
    let given = module.types.get(module.funcs.get(served).ty());
    if wanted.params() != given.params() || wanted.results() != given.results() {
      bail!(
        "{PREFIX}{name} takes {:?} -> {:?}, but {PREVIEW1}.{name} is {:?} -> {:?}",
        given.params(),
        given.results(),
        wanted.params(),
        wanted.results()
      );
    }
    module
      .replace_imported_func(import, |(body, arguments)| {
        for argument in arguments {
          body.local_get(*argument);
        }
        body.call(served);
      })
      .map_err(|error| {
        anyhow::anyhow!("failed to rewire {PREVIEW1}.{name}: {error:#}")
      })?;
  }
  if !unserved.is_empty() {
    bail!(
      "the engine imports {PREVIEW1} {}, which pocket-quickjs/src/preview1.rs does not \
       serve; add a {PREFIX}{{name}} function for each",
      unserved.join(", ")
    );
  }

  // libpocket's own symbols are exports too: its ABI marker, and the two
  // functions `pocket-quickjs` defines for its `cwd.c`.
  let shims: Vec<walrus::ExportId> = module
    .exports
    .iter()
    .filter(|export| {
      export.name.starts_with(PREFIX) || LIBPOCKET.contains(&export.name.as_str())
    })
    .map(walrus::Export::id)
    .collect();
  for export in shims {
    module.exports.delete(export);
  }
  walrus::passes::gc::run(&mut module);

  pocket_abi::engine::check(
    module
      .imports
      .iter()
      .map(|import| (import.module.as_str(), import.name.as_str())),
    module.exports.iter().map(|export| export.name.as_str()),
  )
  .map_err(|error| anyhow::anyhow!("{error}"))?;

  Ok(module.emit_wasm())
}

fn bridge(error: &wasmtime::Error) -> anyhow::Error {
  anyhow::anyhow!("{error:#}")
}

/// The wasi-sdk the engine's C code (`QuickJS`, via rquickjs-sys) is compiled
/// with: `WASI_SDK` if the builder set it, else the one `scripts/wasi-sdk.sh`
/// verifies by SHA-256 and installs (which honours `WASI_SDK_PATH`).
///
/// rquickjs-sys downloads its own SDK when `WASI_SDK` is unset, with no
/// checksum, and runs its clang; this never lets it get that far.
fn wasi_sdk(workspace_dir: &Path) -> Result<PathBuf> {
  println!("cargo::rerun-if-env-changed={WASI_SDK_ENV}");
  println!("cargo::rerun-if-env-changed=WASI_SDK_PATH");

  let sdk = match env::var_os(WASI_SDK_ENV) {
    Some(sdk) if !sdk.is_empty() => PathBuf::from(sdk),
    _ => {
      let script = workspace_dir.join(WASI_SDK_SCRIPT);
      let output = Command::new("sh")
        .arg(&script)
        .current_dir(workspace_dir)
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("failed to run {}", script.display()))?;
      if !output.status.success() {
        bail!(
          "{} exited with {}; the engine needs a verified wasi-sdk. Fix the error \
           above, or set {WASI_SDK_ENV} to an installed wasi-sdk",
          script.display(),
          output.status
        );
      }
      let path = String::from_utf8(output.stdout)
        .with_context(|| format!("{} printed a non-UTF-8 path", script.display()))?;
      PathBuf::from(path.trim_end())
    }
  };

  if !sdk.join("bin/clang").is_file() || !sdk.join("share/wasi-sysroot").is_dir() {
    bail!(
      "{} is not a wasi-sdk (no bin/clang or share/wasi-sysroot); set {WASI_SDK_ENV} to \
       one, or unset it to use {WASI_SDK_SCRIPT}'s",
      sdk.display()
    );
  }
  Ok(sdk)
}

fn build_engine(workspace_dir: &Path) -> Result<PathBuf> {
  let sdk = wasi_sdk(workspace_dir)?;
  let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
  let mut child = Command::new(cargo)
    .current_dir(workspace_dir)
    .env(WASI_SDK_ENV, &sdk)
    // Opting out of the SDK would compile QuickJS with whatever `cc` finds.
    .env_remove("RQUICKJS_SYS_NO_WASI_SDK")
    .args([
      "build",
      // Build from exactly the versions in Cargo.lock, never a fresh
      // resolution. Building this workspace, the outer cargo has already
      // brought the lockfile up to date; as a git dependency, it is the
      // committed one.
      "--locked",
      "-p",
      ENGINE_PACKAGE,
      "--target",
      WASM_TARGET,
      "--profile",
      "runtime-component",
      "--message-format=json-render-diagnostics",
    ])
    .stdout(Stdio::piped())
    .spawn()
    .context("failed to start the JavaScript engine build")?;

  let stdout = child
    .stdout
    .take()
    .context("Cargo did not provide engine build output")?;

  let mut paths = BTreeSet::new();
  // Cargo's --message-format=json output: one JSON object per line.
  for line in BufReader::new(stdout).lines() {
    let line = line.context("failed to read Cargo build output")?;
    let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
      continue;
    };
    match message["reason"].as_str() {
      Some("compiler-artifact")
        if message["target"]["name"] == ENGINE_TARGET
          && message["target"]["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "cdylib")) =>
      {
        paths.extend(
          message["filenames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(PathBuf::from)
            .filter(|path| {
              path
                .extension()
                .is_some_and(|extension| extension == "wasm")
            }),
        );
      }
      _ => {}
    }
  }

  let status = child
    .wait()
    .context("failed to wait for the engine build")?;
  if !status.success() {
    bail!("engine build exited with {status}");
  }

  let mut paths = paths.into_iter();
  let engine = paths
    .next()
    .context("Cargo did not report a JavaScript engine artifact")?;
  if let Some(other) = paths.next() {
    bail!(
      "Cargo reported multiple engine artifacts: {} and {}",
      engine.display(),
      other.display()
    );
  }

  Ok(engine)
}

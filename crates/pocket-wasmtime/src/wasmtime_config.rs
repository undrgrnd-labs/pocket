use wasmtime::Config;

pub(crate) fn config_for_target(
  target: &str,
  wasm_stack_bytes: usize,
) -> wasmtime::Result<Config> {
  let mut config = Config::new();
  config.consume_fuel(true);
  config.max_wasm_stack(wasm_stack_bytes);
  config.target(target)?;

  Ok(config)
}

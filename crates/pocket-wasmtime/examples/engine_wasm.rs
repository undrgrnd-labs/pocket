use std::io::{Error, ErrorKind};

fn main() -> Result<(), Error> {
  let path = std::env::args_os()
    .nth(1)
    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "usage: engine_wasm <path>"))?;
  std::fs::write(path, include_bytes!(env!("POCKET_QUICKJS_ENGINE_PATH")))
}

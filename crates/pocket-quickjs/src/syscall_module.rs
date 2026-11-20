use std::sync::{Arc, Mutex};

use pocket_abi::{Kernel, Reply, Request, SysError, SysResult, buffers, lock};
use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Exception, Function, IntoJs, Result, TypedArray, Value};

/// The modules the engine serves from JavaScript source: the names a guest
/// imports each by, and its source.
pub(crate) const BUILTINS: [(&[&str], &str); 4] = [
  (&["fs", "node:fs"], include_str!("fs.js")),
  (
    &["fs/promises", "node:fs/promises"],
    include_str!("promises.js"),
  ),
  (
    &["child_process", "node:child_process"],
    include_str!("child_process.js"),
  ),
  (&["zlib", "node:zlib"], include_str!("zlib.js")),
];

pub(crate) type Shared = Arc<Mutex<Box<dyn Kernel + Send>>>;

#[derive(rquickjs::JsLifetime)]
struct KernelSlot {
  kernel: Shared,
}

pub(crate) fn install(ctx: &Ctx<'_>, kernel: &Shared) -> Result<()> {
  ctx
    .store_userdata(KernelSlot {
      kernel: Arc::clone(kernel),
    })
    .map_err(|_| Exception::throw_message(ctx, "the kernel is already in use"))?;
  Ok(())
}

fn shared(ctx: &Ctx<'_>) -> Result<Shared> {
  ctx
    .userdata::<KernelSlot>()
    .map(|slot| Arc::clone(&slot.kernel))
    .ok_or_else(|| Exception::throw_message(ctx, "the kernel is not installed"))
}

#[allow(
  unsafe_code,
  reason = "rquickjs only lends a typed array's bytes unsafely; each is copied at once"
)]
fn attachments(ctx: &Ctx<'_>, list: Opt<Array<'_>>) -> Result<Vec<Vec<u8>>> {
  let Some(list) = list.0 else {
    return Ok(Vec::new());
  };
  list
    .iter::<TypedArray<'_, u8>>()
    .map(|typed| {
      let typed = typed?;
      // SAFETY: the slice is copied before anything else happens, so no
      // JavaScript runs while it borrows the engine's memory.
      unsafe { typed.as_bytes() }
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Exception::throw_type(ctx, "a request buffer is detached"))
    })
    .collect()
}

fn parse(request: &str, attached: Vec<Vec<u8>>) -> SysResult<Request> {
  buffers::decode(request.as_bytes(), attached)
    .map_err(|error| SysError::invalid(format!("malformed request: {error}")))
}

pub(crate) fn deliver<'js>(
  ctx: &Ctx<'js>,
  value: &SysResult<Reply>,
) -> Result<Value<'js>> {
  if let Err(error) = value {
    return exception(ctx, error);
  }
  let (header, attached) = buffers::encode(value)
    .map_err(|error| Exception::throw_message(ctx, &error.to_string()))?;
  let header = String::from_utf8(header)
    .map_err(|error| Exception::throw_message(ctx, &error.to_string()))?;
  if attached.is_empty() {
    return header.into_js(ctx);
  }
  let list = Array::new(ctx.clone())?;
  for (index, buffer) in attached.into_iter().enumerate() {
    list.set(index, TypedArray::<u8>::new(ctx.clone(), buffer)?)?;
  }
  let pair = Array::new(ctx.clone())?;
  pair.set(0, header)?;
  pair.set(1, list)?;
  Ok(pair.into_value())
}

#[allow(
  clippy::needless_pass_by_value,
  reason = "rquickjs passes JavaScript arguments by value"
)]
fn submit_call<'js>(
  ctx: Ctx<'js>,
  id: f64,
  request: String,
  list: Opt<Array<'js>>,
) -> Result<Option<Value<'js>>> {
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
  let id = id as u64;
  let attached = attachments(&ctx, list)?;
  let ready = match parse(&request, attached) {
    Ok(request) => lock(&*shared(&ctx)?).submit(id, request),
    Err(error) => Some(Err(error)),
  };
  ready.map(|result| deliver(&ctx, &result)).transpose()
}

#[allow(
  clippy::needless_pass_by_value,
  reason = "rquickjs passes JavaScript arguments by value"
)]
fn block_call<'js>(
  ctx: Ctx<'js>,
  request: String,
  list: Opt<Array<'js>>,
) -> Result<Value<'js>> {
  let attached = attachments(&ctx, list)?;
  let result = match parse(&request, attached) {
    Ok(request) => serve(&ctx, request)?,
    Err(error) => Err(error),
  };
  deliver(&ctx, &result)
}

fn serve(ctx: &Ctx<'_>, request: Request) -> Result<SysResult<Reply>> {
  Ok(lock(&*shared(ctx)?).block(request))
}

pub(crate) fn define_globals(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  globals.set("__tick_submit", Function::new(ctx.clone(), submit_call)?)?;
  globals.set("__tick_block", Function::new(ctx.clone(), block_call)?)?;
  globals.set("__tick_invoke", Function::new(ctx.clone(), invoke_call)?)?;
  Ok(())
}

/// Backs `__tick_invoke(name, bytes)`, which a package's JS module calls
/// with its own package's name. Errors are thrown with the errno as `code`:
/// `ENOENT` for a package with no library, `ENOEXEC` for a library that
/// isn't one, `ENOMEM` when it doesn't fit the memory limit, and `EIO` for a
/// reply outside its memory.
///
/// It's a global, so any JavaScript in the process can call any package's
/// library with any bytes, not only that package's module. That grants
/// nothing the process lacks: the library runs as the process, under its
/// limits, and its `block` calls are the process's own.
#[allow(
  clippy::needless_pass_by_value,
  unsafe_code,
  reason = "rquickjs passes JavaScript arguments by value, and lends a typed array's bytes unsafely"
)]
fn invoke_call<'js>(
  ctx: Ctx<'js>,
  library: String,
  request: TypedArray<'js, u8>,
) -> Result<Value<'js>> {
  // SAFETY: the bytes are copied before any JavaScript runs.
  let request = unsafe { request.as_bytes() }
    .map(<[u8]>::to_vec)
    .ok_or_else(|| Exception::throw_type(&ctx, "the request buffer is detached"))?;
  match crate::imported::invoke_library(library, request) {
    Ok(reply) => TypedArray::new(ctx, reply).map(TypedArray::into_value),
    Err(error) => exception(&ctx, &error),
  }
}

fn exception<'js>(ctx: &Ctx<'js>, error: &SysError) -> Result<Value<'js>> {
  let original = serde_json::to_string(error).expect("system error encodes");
  crate::callback(ctx, "exception")?.call((original, error.transaction.is_some()))
}

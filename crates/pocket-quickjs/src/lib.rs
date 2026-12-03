//! `QuickJS` built for `wasm32-wasip1`: the engine that `pocket-wasmtime`
//! compiles in its build script and runs under Wasmtime. It serves the host
//! surface in `pocket_abi::engine`, and has no host build: on any other target
//! this crate is empty.
#![cfg(target_family = "wasm")]

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use llrt_modules::module_builder::ModuleBuilder;

use llrt_modules::package::loader::PackageLoader;
use llrt_modules::package::resolver::PackageResolver;
use rquickjs::function::Func;
use rquickjs::loader::FileResolver;
use rquickjs::{
  AsyncContext, AsyncRuntime, CatchResultExt, Ctx, FromJs, Function, Object, Persistent,
  Value,
};

use pocket_abi::block_on;
use pocket_abi::{
  Completion, Error, Exit, GuestStatus, Kernel, Limits, Runner, Transition,
};

mod allocator;
mod imported;
mod preview1;
mod runtime_module;
mod syscall_module;
mod v1;
mod zlib_module;

pub use imported::ImportedKernel;

const SHIM: &str = include_str!("shim.js");
const PROCESS: &str = include_str!("process.js");

fn file_resolver() -> FileResolver {
  let mut resolver = FileResolver::default();
  resolver.add_path(".");
  resolver
}

#[derive(Debug)]
struct BuiltinResolver;

impl rquickjs::loader::Resolver for BuiltinResolver {
  fn resolve<'js>(
    &mut self,
    _ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> rquickjs::Result<String> {
    syscall_module::BUILTINS
      .iter()
      .find(|(names, _)| names.contains(&name))
      .and_then(|(names, _)| names.iter().find(|name| name.starts_with("node:")))
      .map(|name| (*name).to_owned())
      .ok_or_else(|| rquickjs::Error::new_resolving(base, name))
  }
}

#[derive(Debug)]
struct FsLoader;

impl rquickjs::loader::Loader for FsLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
  ) -> rquickjs::Result<rquickjs::Module<'js>> {
    syscall_module::BUILTINS
      .iter()
      .find(|(names, _)| names.contains(&name))
      .map_or_else(
        || Err(rquickjs::Error::new_loading(name)),
        |(_, source)| rquickjs::Module::declare(ctx.clone(), name, *source),
      )
  }
}

const INTERRUPTED: &str = "interrupted by the host";

struct State {
  limits: Limits,
  interrupted: Arc<AtomicBool>,
  defined: runtime_module::Defined,
  context: AsyncContext,
  runtime: AsyncRuntime,
  started: bool,
  pending: Option<String>,
}

pub struct TickRunner {
  state: State,
}

impl fmt::Debug for TickRunner {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("TickRunner")
      .field("started", &self.state.started)
      .finish_non_exhaustive()
  }
}

impl TickRunner {
  pub fn new(kernel: Box<dyn Kernel + Send>) -> Result<Self, Error> {
    Self::with_limits(kernel, Limits::default())
  }

  pub fn with_limits(
    kernel: Box<dyn Kernel + Send>,
    limits: Limits,
  ) -> Result<Self, Error> {
    let shared: syscall_module::Shared = Arc::new(Mutex::new(kernel));
    let defined = runtime_module::Defined::default();
    let interrupted = Arc::new(AtomicBool::new(false));
    let noted = Arc::clone(&interrupted);

    let (context, runtime) = block_on(async {
      let runtime = if limits.zero_on_free {
        AsyncRuntime::new_with_alloc(allocator::ZeroingAllocator::new())
      } else {
        AsyncRuntime::new_with_alloc(rquickjs::allocator::RustAllocator)
      }
      .map_err(|error| engine(&error))?;
      runtime.set_memory_limit(limits.quickjs_heap_bytes).await;
      runtime.set_max_stack_size(limits.quickjs_stack_bytes).await;
      runtime
        .set_interrupt_handler(Some(Box::new(move || {
          let stop = v1::host_interrupted();
          if stop {
            noted.store(true, Ordering::Relaxed);
          }
          stop
        })))
        .await;
      runtime
        .set_host_promise_rejection_tracker(Some(Box::new(
          |ctx: Ctx<'_>, promise, reason, handled| {
            if let Ok(report) = callback(&ctx, "reject")
              && report.call::<_, ()>((promise, reason, handled)).is_err()
            {
              record_fault(&ctx);
            }
          },
        )))
        .await;
      let (resolver, loader, globals) = modules().build();
      let globals = syscall_module::BUILTINS
        .iter()
        .flat_map(|(names, _)| *names)
        .fold(globals, |globals, name| globals.add_name(*name));
      runtime
        .set_loader(
          (
            BuiltinResolver,
            runtime_module::DefinedResolver(defined.clone()),
            resolver,
            PackageResolver,
            file_resolver(),
          ),
          (
            runtime_module::DefinedLoader(defined.clone()),
            FsLoader,
            loader,
            PackageLoader,
          ),
        )
        .await;

      let context = AsyncContext::full(&runtime)
        .await
        .map_err(|error| engine(&error))?;
      context
        .with(|ctx| {
          javascript(&ctx, syscall_module::install(&ctx, &shared))?;
          javascript(&ctx, globals.attach(&ctx))?;
          javascript(&ctx, syscall_module::define_globals(&ctx))?;
          javascript(&ctx, zlib_module::define_globals(&ctx))?;
          let callbacks = javascript(&ctx, ctx.eval::<Object<'_>, _>(SHIM))?;
          ctx
            .store_userdata(Callbacks(Persistent::save(&ctx, callbacks)))
            .map_err(|_| Error::engine("the engine callbacks are already in use"))?;
          javascript(&ctx, define_format(&ctx))?;
          javascript(&ctx, ctx.eval::<(), _>(PROCESS))
        })
        .await?;

      Ok::<_, Error>((context, runtime))
    })?;

    Ok(Self {
      state: State {
        limits,
        interrupted,
        defined,
        context,
        runtime,
        started: false,
        pending: None,
      },
    })
  }
}

fn evaluate(context: &AsyncContext, source: &str) -> Result<(), Error> {
  block_on(context.with(|ctx| {
    let reset = javascript(&ctx, callback(&ctx, "reset"))?;
    javascript(&ctx, reset.call::<_, ()>(()))?;
    let entrypoint = javascript(&ctx, ctx.eval_promise(source))?;
    let start = javascript(&ctx, callback(&ctx, "start"))?;
    javascript(&ctx, start.call::<_, ()>((entrypoint,)))
  }))
}

impl TickRunner {
  pub fn launch(&mut self, source: &str) {
    self.state.pending = Some(source.to_owned());
    self.state.started = true;
  }

  pub fn step(&mut self, completions: &[Completion]) -> Result<Transition, Error> {
    if !self.state.started {
      return Err(Error::not_started());
    }
    let stepped = self
      .state
      .pending
      .take()
      .map_or(Ok(()), |source| evaluate(&self.state.context, &source))
      .and_then(|()| {
        step_body(
          &self.state.context,
          &self.state.runtime,
          &self.state.limits,
          completions,
        )
      });
    let stepped = if self.take_interrupted() {
      Ok(Transition::Exited(Exit::Failed(INTERRUPTED.to_owned())))
    } else {
      stepped
    };
    if !matches!(stepped, Ok(Transition::Idle { .. })) {
      preview1::close_preopen();
    }
    stepped
  }

  fn take_interrupted(&self) -> bool {
    self.state.interrupted.swap(false, Ordering::Relaxed)
  }
}

/// Takes the pending exception, which only an error the guest can't catch
/// leaves behind (out of memory, an interrupt), and records it as the
/// guest's fault the way `shim.js` does for an error in a timer. The first
/// fault stays. A `null` or `undefined` exception is what an out-of-memory
/// error looks like here, and `step_body` reads it as that.
fn record_fault(ctx: &Ctx<'_>) {
  let error = ctx.catch();
  record(ctx, error);
}

/// Records `error` as the guest's fault; see [`record_fault`].
fn record<'js>(ctx: &Ctx<'js>, error: Value<'js>) {
  if let Ok(fault) = callback(ctx, "fault") {
    let _ = fault.call::<_, ()>((error,));
  }
}

/// Runs every job and spawned future until none is left. A job that
/// throws stops the runtime's own drain, so its exception is recorded as a
/// fault and the drain goes on with the rest.
async fn drain(runtime: &AsyncRuntime, context: &AsyncContext) {
  while let Err(failed) = runtime.idle().await {
    context
      .with(|ctx| {
        let error = failed.into_value(&ctx).unwrap_or_else(|_| ctx.catch());
        record(&ctx, error);
      })
      .await;
  }
}

fn step_body(
  context: &AsyncContext,
  runtime: &AsyncRuntime,
  limits: &Limits,
  completions: &[Completion],
) -> Result<Transition, Error> {
  let status = block_on(async {
    context.with(|ctx| settle(&ctx, completions)).await?;
    loop {
      drain(runtime, context).await;
      if context.with(|ctx| call::<i64>(&ctx, "fire")).await? == 0 {
        break;
      }
    }

    context
      .with(|ctx| {
        let status = call::<Object<'_>>(&ctx, "status")?;
        match javascript(&ctx, status.get::<_, String>("status"))?.as_str() {
          "done" => Ok(GuestStatus::Done {
            output: javascript(&ctx, status.get("output"))?,
          }),
          "failed" => {
            let error = javascript(&ctx, status.get::<_, Value<'_>>("error"))?;
            let transaction = javascript(&ctx, callback(&ctx, "transaction"))?;
            let original =
              javascript(&ctx, transaction.call::<_, Option<String>>((error,)))?;
            match original {
              Some(original) => Ok(GuestStatus::TransactionFailed {
                error: serde_json::from_str(&original)?,
              }),
              None => Ok(GuestStatus::Failed {
                message: javascript(&ctx, status.get("message"))?,
              }),
            }
          }
          "running" => Ok(GuestStatus::Running {
            wake_at: javascript(&ctx, status.get("wakeAt"))?,
            outstanding: javascript(&ctx, status.get("outstanding"))?,
          }),
          _ => Err(Error::engine("invalid engine status")),
        }
      })
      .await
  })?;

  let status = match status {
    GuestStatus::Failed { message } if message == "null" || message == "undefined" => {
      let usage = block_on(runtime.memory_usage());
      let limit = i64::try_from(limits.quickjs_heap_bytes).unwrap_or(i64::MAX);
      let message = if usage.malloc_size.saturating_mul(10) >= limit.saturating_mul(9) {
        "InternalError: out of memory".to_owned()
      } else {
        message
      };
      GuestStatus::Failed { message }
    }
    other => other,
  };

  status.transition(limits.result_bytes)
}

impl Runner for TickRunner {
  fn initialize(&mut self) -> Result<(), Error> {
    Ok(())
  }

  fn collect(&mut self) -> Result<(), Error> {
    block_on(self.state.runtime.run_gc());

    Ok(())
  }

  fn define_module(
    &mut self,
    name: &str,
    source: &str,
    resolves_from: &str,
  ) -> Result<(), Error> {
    self.state.defined.define(
      name,
      runtime_module::Definition {
        source: source.to_owned(),
        resolves_from: resolves_from.to_owned(),
      },
    );

    Ok(())
  }

  fn start(&mut self, source: &str) -> Result<(), Error> {
    self.state.pending = None;
    let evaluated = evaluate(&self.state.context, source);
    if self.take_interrupted() {
      return Err(Error::javascript(INTERRUPTED));
    }
    evaluated?;
    self.state.started = true;
    Ok(())
  }

  fn tick(&mut self, completions: &[Completion]) -> Result<Transition, Error> {
    self.step(completions)
  }
}

fn define_format(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  ctx.globals().set(
    "__tick_format",
    Func::from(|ctx, values| llrt_logging::format_plain(ctx, true, values)),
  )
}

fn modules() -> ModuleBuilder {
  ModuleBuilder::new()
    .with_global(llrt_modules::module::init)
    .with_module(llrt_modules::module::ModuleModule)
    .with_global(llrt_modules::buffer::init)
    .with_module(llrt_modules::buffer::BufferModule)
    .with_global(llrt_modules::events::init)
    .with_module(llrt_modules::events::EventsModule)
    .with_module(llrt_modules::path::PathModule)
    .with_global(llrt_modules::stream_web::init)
    .with_module(llrt_modules::stream_web::StreamWebModule)
    .with_global(llrt_modules::timers::init)
    .with_global(llrt_modules::url::init)
    .with_module(llrt_modules::url::UrlModule)
    .with_global(llrt_modules::util::init)
    .with_module(llrt_modules::util::UtilModule)
}

fn call<'js, T: FromJs<'js>>(ctx: &Ctx<'js>, name: &str) -> Result<T, Error> {
  let function = javascript(ctx, callback(ctx, name))?;
  javascript(ctx, function.call::<_, T>(()))
}

fn settle(ctx: &Ctx<'_>, completions: &[Completion]) -> Result<(), Error> {
  if completions.is_empty() {
    return Ok(());
  }

  let settle = javascript(ctx, callback(ctx, "settle"))?;
  for completion in completions {
    let payload = javascript(ctx, syscall_module::deliver(ctx, &completion.result))?;
    #[allow(clippy::cast_precision_loss)]
    let id = completion.id as f64;
    javascript(ctx, settle.call::<_, ()>((id, payload)))?;
  }

  Ok(())
}

#[derive(rquickjs::JsLifetime)]
struct Callbacks(Persistent<Object<'static>>);

fn callback<'js>(ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Function<'js>> {
  let callbacks = ctx.userdata::<Callbacks>().ok_or_else(|| {
    rquickjs::Exception::throw_message(ctx, "engine callbacks are unavailable")
  })?;
  callbacks.0.clone().restore(ctx)?.get(name)
}

fn javascript<T>(ctx: &Ctx<'_>, result: rquickjs::Result<T>) -> Result<T, Error> {
  result
    .catch(ctx)
    .map_err(|error| Error::javascript(error.to_string()))
}

fn engine(error: &rquickjs::Error) -> Error {
  Error::engine(error.to_string())
}

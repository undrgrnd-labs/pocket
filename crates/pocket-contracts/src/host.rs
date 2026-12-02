use std::fmt;
use std::sync::Arc;

use pocket_abi::{
  Effect, Json, Pid, Reply, Request, SysError, SysResult, ToolDescriptor,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Op;

/// The tools a sandbox's processes can call, and the world behind them.
///
/// A host is what a [`Request::Call`](pocket_abi::Request::Call) reaches. The
/// sandbox checks the call against the tool's [`ToolDescriptor`], admits an
/// effect class for it, records the effect, and hands the call to the host.
/// Without a host, tool calls fail as unsupported and the tool list is
/// empty.
pub trait Host: Send + Sync {
  /// The tools available, read once when the sandbox is built. A tool names
  /// the effect classes it can run as and the one it defaults to.
  fn tools(&self) -> Vec<ToolDescriptor>;

  /// Runs tool `name` for `caller` with `arguments` as `effect`, which is one
  /// of the effects its descriptor lists, and returns its result. One host
  /// may serve several sandboxes, such as a machine and its forks, so a tool
  /// that touches files should reach them through `caller`.
  ///
  /// A call can outlive its sandbox's agent: when the agent is swapped out,
  /// a keeper runs the call to the end and saves its reply for the agent to
  /// find on swap-in, in another sandbox. From then on `caller` refuses
  /// requests with `ESTALE`, since the sandbox it reaches is left behind and
  /// nothing done there would last.
  ///
  /// Under `Effect::Staged` this isn't the action itself but a request for
  /// its receipt: the sandbox puts the call, with the receipt this returns,
  /// in the outbox, and [`publish`](Self::publish) performs the action once
  /// a commit has made the entry durable. Under `Effect::Immediate` the call
  /// does the action now.
  ///
  /// `arguments` are the guest's JSON text, as it sent them, charged to the
  /// calling process's budget for as long as the host holds them: a host
  /// that keeps them past the call should keep them in this
  /// [`VmBuffer`](crate::VmBuffer), and parse them, with
  /// [`Json::parse`](pocket_abi::Json::parse), only as far as it needs.
  fn call(
    &self,
    caller: &Caller,
    name: &str,
    arguments: crate::VmBuffer<Json>,
    effect: Effect,
  ) -> Op<Value>;

  /// Delivers one outbox entry that a commit made durable, for a tool call
  /// that was staged. The sandbox's `deliver` calls it once for each entry
  /// no earlier delivery has completed, and calls it again on a later
  /// delivery if it fails.
  ///
  /// `key` is the same on every attempt at this entry, and no other entry
  /// shares it, so the other side can tell a retry from a new request.
  /// Defaults to `ENOSYS`; failed entries remain pending for retry.
  fn publish(&self, entry: &OutboxEntry, _key: &str) -> Op<()> {
    Op::err(SysError::unsupported(format!(
      "no publisher for staged tool {}",
      entry.tool
    )))
  }
}

/// The process behind a [`Caller`], which a sandbox implements.
pub trait Calling: Send + Sync {
  /// The calling process's pid.
  fn pid(&self) -> Pid;

  /// The calling sandbox's context in its manifests.
  fn context(&self) -> String;

  /// Runs `request` in the calling sandbox as its host, or fails with
  /// `ESTALE` once that sandbox's agent was swapped out.
  fn request(&self, request: Request) -> SysResult<Reply>;
}

/// The process that made a host call.
#[derive(Clone)]
pub struct Caller(Arc<dyn Calling>);

impl Caller {
  /// A caller backed by `calling`.
  pub fn new(calling: Arc<dyn Calling>) -> Self {
    Self(calling)
  }

  /// The calling process's pid.
  pub fn pid(&self) -> Pid {
    self.0.pid()
  }

  /// The calling sandbox's context in its manifests.
  pub fn context(&self) -> String {
    self.0.context()
  }

  /// Runs `request` in the calling sandbox, as the sandbox's own `request`
  /// does: as pid 0, skipping policy, against that sandbox's own files.
  /// Descriptors it opens close when the last clone of this caller is
  /// dropped.
  ///
  /// Fails with `ESTALE`, and does nothing, once the calling sandbox's agent
  /// was swapped out and the call kept running without it: the agent comes
  /// back in another sandbox, so a write here would be lost and a read could
  /// see files the agent has since changed.
  pub fn request(&self, request: Request) -> SysResult<Reply> {
    self.0.request(request)
  }
}

impl fmt::Debug for Caller {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Caller")
      .field("pid", &self.pid())
      .field("context", &self.context())
      .finish()
  }
}

/// A staged effect waiting to be delivered: a tool call or fetch that was
/// admitted as `Staged`, kept with the commit that made it durable until the
/// sandbox's `deliver` has delivered it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxEntry {
  /// Orders the entries in one sandbox, starting at 1. It counts up for
  /// every entry and for other things the sandbox numbers, so it can skip
  /// values.
  pub sequence: u64,
  /// The tool called, or `"fetch"` for a staged fetch.
  pub tool: String,
  /// The call's arguments. For a fetch, an object with `method`, `url`,
  /// `headers` and `body`.
  pub arguments: Json,
  /// What the host returned when the call was staged; `null` for a fetch.
  pub receipt: Json,
  /// The delivery key the entry keeps wherever it goes: set when a
  /// promotion carries it out of the fork that staged it, to the key the
  /// fork delivered it under, or would have, so a retry from the new log
  /// repeats it. `None` for an entry still in the log that staged it, whose
  /// key comes from where it sits.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub key: Option<String>,
}

impl crate::HeapSize for OutboxEntry {
  fn heap_size(&self) -> usize {
    self.tool.heap_size()
      + self.arguments.heap_size()
      + self.receipt.heap_size()
      + self.key.heap_size()
  }
}

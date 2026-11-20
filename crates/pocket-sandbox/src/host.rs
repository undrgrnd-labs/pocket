use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use pocket_abi::{Effect, Pid, Reply, Request, SysResult};
use pocket_contracts::{Caller, Calling};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Process;

struct Called {
  process: Process,
  host: OnceLock<Process>,
}

impl Drop for Called {
  fn drop(&mut self) {
    if let Some(host) = self.host.get() {
      host.release_cwd();
    }
  }
}

impl Calling for Called {
  fn pid(&self) -> Pid {
    self.process.pid()
  }

  fn context(&self) -> String {
    self.process.manifests().context()
  }

  fn request(&self, request: Request) -> SysResult<Reply> {
    if self.host.get().is_none() {
      let host = self.process.host_context()?;
      if let Err(spare) = self.host.set(host) {
        spare.release_cwd();
      }
    }
    let host = self.host.get().expect("set above");
    host.request(request)
  }
}

pub(crate) fn caller(process: Process) -> Caller {
  Caller::new(Arc::new(Called {
    process,
    host: OnceLock::new(),
  }))
}

/// One effect the sandbox admitted: the request that caused it and its class.
/// A generation's [`Manifest`](crate::Manifest) keeps the `Immediate` ones,
/// so they're known after the process that admitted them is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectRecord {
  pub opcode: u16,
  /// The request's name: borrowed when the sandbox records it, owned when
  /// it's read back from a log.
  pub name: Cow<'static, str>,
  pub effect: Effect,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub tool: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub input: Option<Value>,
}

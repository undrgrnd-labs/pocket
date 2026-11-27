use std::sync::{Arc, OnceLock};

use pocket_abi::{Pid, Reply, Request, SysResult};
use pocket_contracts::{Caller, Calling};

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
    self.process.still_here()?;
    if self.host.get().is_none() {
      let host = self.process.host_context()?;
      if let Err(spare) = self.host.set(host) {
        spare.release_cwd();
      }
    }
    let host = self.host.get().expect("set above");
    host.request_for_call(request)
  }
}

pub(crate) fn caller(process: Process) -> Caller {
  Caller::new(Arc::new(Called {
    process,
    host: OnceLock::new(),
  }))
}

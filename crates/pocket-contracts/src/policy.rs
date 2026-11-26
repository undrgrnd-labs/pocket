use pocket_abi::{Request, SysError};

/// What a [`Policy`] decides about one request.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
  /// Let the request run.
  Allow,
  /// Refuse the request: the process gets this error as its reply, and
  /// nothing runs.
  Deny(SysError),
  /// Keep the request from running until the host decides. It stays held
  /// until the sandbox's `release` lets it run or its `reject` fails it, and
  /// shows up in its `held` meanwhile.
  ///
  /// Only an engine that submits calls without waiting for each reply (with
  /// [`Kernel::submit`](pocket_abi::Kernel::submit)) can have a call held. A
  /// held request from a blocking call ([`Kernel::block`](pocket_abi::Kernel::block)
  /// or [`Kernel::begin`](pocket_abi::Kernel::begin)) fails with `EBUSY`.
  Hold,
}

/// A rule about which requests a sandbox's processes may make, such as
/// denying `Spawn` or holding every write for approval.
///
/// A sandbox asks each policy, in the order they were added to its builder,
/// about every request a process submits, other
/// than a cancellation. The first verdict that isn't [`Verdict::Allow`]
/// decides; if every policy allows it, it runs. A policy sees the request
/// before it runs and before the sandbox has classed its effect, in the form
/// that runs: a fetch's method is upper case and its header names lower
/// case, whatever the process wrote. Requests the host makes through the
/// sandbox's `request` skip policies.
///
/// Any `Fn(&Request) -> Verdict` is a policy.
pub trait Policy: Send + Sync {
  /// The verdict on `request`.
  fn check(&self, request: &Request) -> Verdict;
}

impl<F: Fn(&Request) -> Verdict + Send + Sync> Policy for F {
  fn check(&self, request: &Request) -> Verdict {
    self(request)
  }
}

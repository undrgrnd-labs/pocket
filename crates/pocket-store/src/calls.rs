//! Records of the calls a sandbox has issued for its processes and not yet
//! answered, and of the engines' timers.
//!
//! A draft keeps these so that swapping an agent back in can issue its calls
//! again, delivering each reply to the call id its engine is waiting on.
//! Whether a call can be issued twice is decided by the effect class it was
//! admitted under: see [`CallRecord::reissuable`].

use std::borrow::Cow;

use pocket_abi::{CallId, Effect, Pid, Request, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A call the sandbox issued on a process's behalf, kept from the moment the
/// process submits it until its reply is delivered: while it's held for
/// approval, while it runs, and while its reply waits to be taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallRecord {
  /// The process that made the call.
  pub pid: Pid,
  /// The engine's id for the call, which its reply answers.
  pub call: CallId,
  /// The request's name: borrowed when the sandbox records it, owned when
  /// it's read back from a draft.
  pub name: Cow<'static, str>,
  /// The request, for a fetch or a tool call, and for a read or write of a
  /// pipe once it's waiting, which is safe to issue again because it hasn't
  /// moved any bytes. Other requests, such as file system calls on a mount
  /// that does I/O, can't be issued again anyway, so the sandbox keeps no
  /// copy of them.
  pub request: Option<Request>,
  /// The effect class the call was admitted under, once it was: a held call
  /// has none until it's released.
  pub effect: Option<Effect>,
  /// The idempotency key the call carries, if any: a fetch's
  /// `Idempotency-Key` header.
  pub key: Option<String>,
  /// Whether the call is held for approval, so it hasn't run.
  pub held: bool,
}

impl CallRecord {
  /// A record of `request`, which `pid` submitted as `call`, held for
  /// approval if `held`.
  pub fn new(pid: Pid, call: CallId, request: &Request, held: bool) -> Self {
    let copy = matches!(request, Request::Fetch { .. } | Request::Call { .. });
    Self {
      pid,
      call,
      name: request.name().into(),
      request: copy.then(|| request.clone()),
      effect: None,
      key: key(request),
      held,
    }
  }

  /// Whether issuing the call again on swap-in is safe:
  ///
  /// - a held call never ran, so it comes back held, from the draft's held
  ///   calls;
  /// - a `Pure`, `Read` or `Staged` call, or an idempotent `Immediate` one,
  ///   has the same effect however many times it runs;
  /// - a non-idempotent `Immediate` call is reissuable only if it carries an
  ///   idempotency key, which lets the other side see the second attempt is
  ///   the first one again.
  ///
  /// A call the sandbox kept no copy of, or one with no effect class, is
  /// never reissuable.
  pub fn reissuable(&self) -> bool {
    if self.held {
      return true;
    }
    if self.request.is_none() {
      return false;
    }
    match self.effect {
      Some(Effect::Pure | Effect::Read { .. } | Effect::Staged) => true,
      Some(Effect::Immediate { idempotent }) => idempotent || self.key.is_some(),
      None => false,
    }
  }
}

impl CallRecord {
  /// Whether a `Keeper` can keep the call running while
  /// its agent is swapped out: a fetch, or a tool call not admitted as
  /// `Staged`, that's running, not held. Once admitted, such a call only
  /// returns its reply: it changes nothing in the sandbox, so its reply
  /// means the same to the swapped-in agent. A staged tool call adds to the
  /// outbox when it's done, so it isn't kept.
  pub fn keepable(&self) -> bool {
    if self.held || self.effect.is_none() {
      return false;
    }
    match &self.request {
      Some(Request::Fetch { .. }) => true,
      Some(Request::Call { .. }) => self.effect != Some(Effect::Staged),
      _ => false,
    }
  }

  /// Whether the call can be in flight when a draft is taken: it's held,
  /// or it can be [kept](Self::keepable) running, or it can be
  /// [issued again](Self::reissuable) on swap-in.
  pub fn draftable(&self) -> bool {
    self.keepable() || self.reissuable()
  }
}

/// A process's engine is idle until `deadline`, when one of its own timers
/// is due. The engine keeps the timer itself, so a swap-in needn't do
/// anything for it, but whoever swaps an agent out must swap it back in by
/// then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Timer {
  pub pid: Pid,
  /// When the timer is due, on the sandbox's realtime clock: an absolute
  /// time, so it means the same in another process.
  pub deadline: Timestamp,
}

/// The idempotency key `request` carries, if any.
fn key(request: &Request) -> Option<String> {
  let Request::Fetch { headers, .. } = request else {
    return None;
  };
  headers
    .iter()
    .find(|(name, _)| name.eq_ignore_ascii_case("idempotency-key"))
    .map(|(_, value)| value.clone())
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

#[cfg(test)]
mod tests {
  use super::*;
  use pocket_abi::{Body, ResponseMode};

  fn fetch(method: &str, headers: Vec<(String, String)>) -> Request {
    Request::Fetch {
      method: method.to_owned(),
      url: "https://example.com/".to_owned(),
      headers,
      body: Body::Empty,
      response: ResponseMode::Buffered,
      effect: None,
    }
  }

  fn admitted(request: &Request, effect: Effect) -> CallRecord {
    CallRecord {
      effect: Some(effect),
      ..CallRecord::new(1, 7, request, false)
    }
  }

  #[test]
  fn every_class_but_a_non_idempotent_immediate_call_is_reissuable() {
    let request = fetch("GET", Vec::new());
    for effect in [
      Effect::Pure,
      Effect::LIVE_READ,
      Effect::Staged,
      Effect::Immediate { idempotent: true },
    ] {
      assert!(admitted(&request, effect).reissuable(), "{effect:?}");
    }
    assert!(!admitted(&request, Effect::Immediate { idempotent: false }).reissuable());
  }

  #[test]
  fn an_idempotency_key_makes_an_immediate_call_reissuable() {
    let request = fetch(
      "POST",
      vec![("Idempotency-Key".to_owned(), "abc".to_owned())],
    );
    let record = admitted(&request, Effect::Immediate { idempotent: false });
    assert_eq!(record.key.as_deref(), Some("abc"));
    assert!(record.reissuable());
  }

  #[test]
  fn a_held_call_is_reissuable_and_an_unadmitted_one_is_not() {
    let request = fetch("POST", Vec::new());
    assert!(CallRecord::new(1, 7, &request, true).reissuable());
    assert!(!CallRecord::new(1, 7, &request, false).reissuable());
  }

  #[test]
  fn other_requests_keep_no_copy_and_are_never_reissuable() {
    let record = CallRecord::new(1, 7, &Request::Yield, false);
    assert_eq!(record.request, None);
    assert_eq!(record.name, "yield");
    // Held, it would come back from the draft's held calls instead.
    assert!(CallRecord::new(1, 7, &Request::Yield, true).reissuable());
    assert!(
      !CallRecord {
        effect: Some(Effect::Pure),
        ..record
      }
      .reissuable()
    );
  }
}

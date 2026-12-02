//! Records of the calls a sandbox has issued for its processes and not yet
//! answered, and of the engines' timers.
//!
//! A draft keeps these so that swapping an agent back in can issue its calls
//! again, delivering each reply to the call id its engine is waiting on.
//! Whether a call can be issued twice is decided by the effect class it was
//! admitted under: see [`CallRecord::reissuable`].

use std::borrow::Cow;

use pocket_abi::{CallId, Effect, Json, Pid, Request, Timestamp};
use pocket_contracts::HeapSize;
use serde::{Deserialize, Serialize};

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
      held,
    }
  }

  /// Whether issuing the call again on swap-in is safe:
  ///
  /// - a held call never ran, so it comes back held, from the draft's held
  ///   calls;
  /// - a `Pure`, `Read` or `Staged` call, or an idempotent `Immediate` one,
  ///   has the same effect however many times it runs;
  /// - a non-idempotent `Immediate` call never is: there's no telling
  ///   whether it happened. An idempotency key the guest put on it doesn't
  ///   change that, since nothing tells the host the other side honors it; a
  ///   [`Network`](pocket_contracts::Network) that knows it does can classify
  ///   such a request as idempotent instead.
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
      Some(Effect::Immediate { idempotent }) => idempotent,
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

/// An `Immediate` effect the sandbox admitted: the request that caused it
/// and its class. The sandbox keeps these until a generation takes them in,
/// and a generation's [`Manifest`](crate::Manifest) keeps them after that, so
/// they're known after the process that admitted them is gone. Effects of
/// the other classes aren't recorded: an abort or a restore undoes them, or
/// a commit delivers them from the outbox.
///
/// A record doesn't hold the call's arguments, only their
/// [`Arguments`] digest, so a log of many large calls stays small. Records
/// written before that held them whole, as `input`, which is now ignored.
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
  /// The size and digest of a tool call's arguments.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub arguments: Option<Arguments>,
  /// How many times in a row this effect was admitted. Repeats that nothing
  /// tells apart, such as a run of writes to an `Immediate` mount, share one
  /// record (see [`EffectRecord::absorb`]).
  #[serde(default = "one", skip_serializing_if = "is_one")]
  pub count: u64,
}

fn one() -> u64 {
  1
}

#[allow(
  clippy::trivially_copy_pass_by_ref,
  reason = "serde's skip_serializing_if passes a reference"
)]
fn is_one(count: &u64) -> bool {
  *count == 1
}

impl EffectRecord {
  /// A record of one effect of class `effect`, admitted for `request`.
  pub fn new(request: &Request, effect: Effect) -> Self {
    let (tool, arguments) = match request {
      Request::Call {
        name, arguments, ..
      } => (Some(name.clone()), Some(Arguments::of(arguments))),
      _ => (None, None),
    };
    Self {
      opcode: request.opcode(),
      name: request.name().into(),
      effect,
      tool,
      arguments,
      count: 1,
    }
  }

  /// Adds `next` to this record's count if it records the same effect, for
  /// a log that keeps one record for a run of them. Returns whether it did.
  pub fn absorb(&mut self, next: &Self) -> bool {
    let same = self.opcode == next.opcode
      && self.name == next.name
      && self.effect == next.effect
      && self.tool == next.tool
      && self.arguments == next.arguments;
    if same {
      self.count = self.count.saturating_add(next.count);
    }
    same
  }

  /// Appends `record` to `log`, oldest first, [absorbed](Self::absorb) into
  /// the last record if that records the same effect.
  pub fn append(log: &mut Vec<Self>, record: Self) {
    if !log.last_mut().is_some_and(|last| last.absorb(&record)) {
      log.push(record);
    }
  }
}

/// What an [`EffectRecord`] keeps of a tool call's arguments: how long they
/// are as JSON text and that text's SHA-256, so a host that logs the calls
/// it serves can tell which one the record means. The text is the
/// arguments' [`Json`] text, as the host receives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arguments {
  /// The length of the arguments as compact JSON text, in bytes.
  pub bytes: u64,
  /// The SHA-256 of that text, in lowercase hex.
  pub sha256: String,
}

impl Arguments {
  /// The digest of `arguments`.
  pub fn of(arguments: &Json) -> Self {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let text = arguments.text();
    let sha256 =
      Sha256::digest(text)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
          let _ = write!(hex, "{byte:02x}");
          hex
        });
    Self {
      bytes: text.len() as u64,
      sha256,
    }
  }
}

impl HeapSize for CallRecord {
  fn heap_size(&self) -> usize {
    self.name.heap_size() + self.request.heap_size()
  }
}

impl HeapSize for EffectRecord {
  fn heap_size(&self) -> usize {
    self.name.heap_size()
      + self.tool.heap_size()
      + self
        .arguments
        .as_ref()
        .map_or(0, |arguments| arguments.sha256.heap_size())
  }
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
  fn a_record_keeps_a_digest_of_the_arguments_and_absorbs_repeats() {
    let call = |text: &str| Request::Call {
      name: "notes.post".to_owned(),
      arguments: serde_json::json!({ "text": text }).into(),
      effect: None,
    };
    let effect = Effect::Immediate { idempotent: false };
    let record = EffectRecord::new(&call("hi"), effect);
    let arguments = record.arguments.clone().expect("a digest");
    assert_eq!(arguments.bytes, br#"{"text":"hi"}"#.len() as u64);
    assert_eq!(
      arguments.sha256,
      "e7b995efa755c5ff3b84d2188b58cb4ae916a59470eb3761df8a814f11763500"
    );
    let text = serde_json::to_string(&record).expect("json");
    assert!(!text.contains("count"), "{text}");

    let mut log = Vec::new();
    EffectRecord::append(&mut log, record.clone());
    EffectRecord::append(&mut log, record.clone());
    EffectRecord::append(&mut log, EffectRecord::new(&call("bye"), effect));
    EffectRecord::append(&mut log, record.clone());
    let counts: Vec<u64> = log.iter().map(|record| record.count).collect();
    assert_eq!(counts, [2, 1, 1]);
  }

  #[test]
  fn records_written_with_whole_inputs_still_read() {
    let old = serde_json::json!({
      "opcode": 0x0500,
      "name": "call",
      "effect": { "class": "immediate", "idempotent": false },
      "tool": "notes.post",
      "input": { "text": "x".repeat(64) },
    });
    let record: EffectRecord = serde_json::from_value(old).expect("read");
    assert_eq!(record.tool.as_deref(), Some("notes.post"));
    assert_eq!(record.arguments, None);
    assert_eq!(record.count, 1);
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
  fn a_guest_idempotency_key_does_not_make_an_immediate_call_reissuable() {
    let request = fetch(
      "POST",
      vec![("Idempotency-Key".to_owned(), "abc".to_owned())],
    );
    let record = admitted(&request, Effect::Immediate { idempotent: false });
    assert!(!record.reissuable());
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

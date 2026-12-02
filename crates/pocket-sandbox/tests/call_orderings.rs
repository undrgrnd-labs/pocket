//! Random orderings of what an engine, the host and tool calls do to a
//! sandbox's calls, across drafts and swaps, checked against a model of
//! what the engine has seen.
//!
//! Each run submits staged, `Immediate` and file-writing tool calls, some
//! answered at once and some later, some held for approval, and pipe reads
//! and writes; it polls, cancels, releases and rejects, answers tool calls
//! at any point, drafts, carries on, keeps or abandons the sandbox and
//! swaps the draft in to a new one. The model is the engine: the calls it
//! waits for and what it has seen, rolled back to the draft's when it's
//! swapped in. After every step:
//!
//! - every reply the engine gets answers a call it's waiting for, once;
//! - a staged call's outbox entry is there at most once, and only for a
//!   call the engine still waits for or saw succeed;
//! - an `Immediate` call runs at most once, whatever the swaps;
//! - a file a tool call wrote is there if the engine saw the call succeed;
//! - the bytes the engine read from the pipe are a prefix of those it
//!   wrote;
//! - a sandbox the agent left refuses the engine, the host and approvals.
//!
//! At the end every call is answered and taken, every staged call the
//! engine saw succeed is in the outbox once, and the calls hold nothing
//! against the budget.
//!
//! `CALL_ORDERINGS_RUNS` sets how many seeds run (default 400), and
//! `CALL_ORDERINGS_SEED` runs one seed alone.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::task::Context;

use futures_channel::oneshot;
use futures_util::FutureExt;
use pocket_abi::{
  CallId, Completion, Effect, Errno, Fd, Kernel, MountCaps, Reply, Request, SysError,
  SysResult, ToolDescriptor,
};
use pocket_sandbox::{
  Caller, Draft, Host, Keeper, MemoryManifests, ProcessImage, Sandbox, Verdict,
};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

const STEPS: usize = 80;

/// xorshift64*: small, and the same everywhere.
struct Rng(u64);

impl Rng {
  fn new(seed: u64) -> Self {
    Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
  }

  fn next(&mut self) -> u64 {
    self.0 ^= self.0 >> 12;
    self.0 ^= self.0 << 25;
    self.0 ^= self.0 >> 27;
    self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
  }

  fn below(&mut self, n: usize) -> usize {
    usize::try_from(self.next() % n as u64).expect("below n")
  }

  fn chance(&mut self, percent: u64) -> bool {
    self.next() % 100 < percent
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
  /// `post`: staged, so it adds to the outbox when it's answered.
  Post,
  /// `send`: `Immediate` and not idempotent, so never issued again.
  Send,
  /// `note`: writes `/notes/<tag>` through its caller when answered.
  Note,
}

impl Tool {
  fn name(self) -> &'static str {
    match self {
      Self::Post => "post",
      Self::Send => "send",
      Self::Note => "note",
    }
  }
}

/// A tool call the host answers later, when the run says so.
struct Later {
  tool: Tool,
  tag: u64,
  caller: Caller,
  reply: oneshot::Sender<SysResult<Value>>,
}

#[derive(Default)]
struct DeskState {
  later: Vec<Later>,
  /// How many times the host ran each `send`.
  sends: BTreeMap<u64, usize>,
}

/// The host: `post`, `send` and `note`, each answered at once or later as
/// its arguments say.
#[derive(Default, Clone)]
struct Desk(Arc<Mutex<DeskState>>);

fn note(caller: &Caller, tag: u64) -> SysResult<Value> {
  caller
    .request(Request::write_file(
      format!("/notes/{tag}"),
      tag.to_string(),
    ))
    .map(|_| json!({ "wrote": tag }))
}

impl Host for Desk {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![
      ToolDescriptor::new("post", [Effect::Staged]),
      ToolDescriptor::new("send", [Effect::Immediate { idempotent: false }]),
      ToolDescriptor::new("note", [Effect::Pure]),
    ]
  }

  fn call(
    &self,
    caller: &Caller,
    name: &str,
    arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    let tag = arguments["tag"].as_u64().expect("a tag");
    let tool = match name {
      "post" => Tool::Post,
      "send" => Tool::Send,
      _ => Tool::Note,
    };
    let mut state = self.0.lock().unwrap();
    if tool == Tool::Send {
      *state.sends.entry(tag).or_default() += 1;
    }
    if arguments["later"] != json!(true) {
      drop(state);
      return Op::Ready(match tool {
        Tool::Note => note(caller, tag),
        _ => Ok(json!({ "tag": tag })),
      });
    }
    let (reply, receiver) = oneshot::channel();
    state.later.push(Later {
      tool,
      tag,
      caller: caller.clone(),
      reply,
    });
    Op::Later(
      async move {
        receiver
          .await
          .unwrap_or_else(|_| Err(SysError::new(Errno::Ecanceled, "the host dropped it")))
      }
      .boxed(),
    )
  }
}

impl Desk {
  /// Answers the `index`th call waiting for the host, if any.
  fn answer(&self, index: usize) -> bool {
    let later = {
      let mut state = self.0.lock().unwrap();
      if state.later.is_empty() {
        return false;
      }
      let index = index % state.later.len();
      state.later.remove(index)
    };
    let result = match later.tool {
      Tool::Note => note(&later.caller, later.tag),
      _ => Ok(json!({ "tag": later.tag })),
    };
    let _ = later.reply.send(result);
    true
  }

  fn sends(&self) -> BTreeMap<u64, usize> {
    self.0.lock().unwrap().sends.clone()
  }
}

fn held_when_asked(request: &Request) -> Verdict {
  match request {
    Request::Call { arguments, .. }
      if arguments.to_value().expect("JSON")["hold"] == json!(true) =>
    {
      Verdict::Hold
    }
    _ => Verdict::Allow,
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
  Tool(Tool, u64),
  Read,
  Write(u8),
}

/// The engine as the run sees it: what it waits for, and what it has seen.
/// A swap-in rolls it back to what it was at the draft, as restoring its
/// image would.
#[derive(Debug, Clone, Default)]
struct Engine {
  next: CallId,
  waiting: BTreeMap<CallId, Kind>,
  succeeded: BTreeSet<(u64, u8)>,
  written: Vec<u8>,
  read: Vec<u8>,
}

impl Engine {
  fn id(&mut self) -> CallId {
    self.next += 1;
    self.next
  }

  fn reading(&self) -> bool {
    self.waiting.values().any(|kind| *kind == Kind::Read)
  }

  fn writing(&self) -> bool {
    self
      .waiting
      .values()
      .any(|kind| matches!(kind, Kind::Write(_)))
  }

  fn ok(&self, tool: Tool, tag: u64) -> bool {
    self.succeeded.contains(&(tag, tool as u8))
  }
}

enum Phase {
  Here,
  /// A draft was taken; the engine hasn't moved on.
  Drafted(Box<Draft>, Engine),
  /// The agent was swapped out of `old`; the draft waits to be swapped in.
  Out {
    old: Sandbox,
    draft: Box<Draft>,
    engine: Engine,
    keeper: Option<Keeper>,
  },
}

struct Run {
  rng: Rng,
  store: MemoryStore,
  manifests: MemoryManifests,
  desk: Desk,
  sandbox: Sandbox,
  engine: Engine,
  phase: Phase,
  pipe: (Fd, Fd),
  next_tag: u64,
  /// Sandboxes the agent left, which must refuse what's asked of them.
  left: Vec<Sandbox>,
  /// The tags of the posts commits took out of the outbox.
  committed: Vec<u64>,
  trace: String,
}

fn build(store: &MemoryStore, manifests: &MemoryManifests, desk: &Desk) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(desk.clone())
    .policy(held_when_asked)
    .build()
    .unwrap()
}

fn stale<T: std::fmt::Debug>(what: &str, result: SysResult<T>) -> Result<(), String> {
  match result {
    Err(error) if error.errno == Errno::Estale => Ok(()),
    other => Err(format!("{what} on a sandbox the agent left gave {other:?}")),
  }
}

impl Run {
  fn new(seed: u64) -> Self {
    let store = MemoryStore::new(MountCaps::VERSIONED);
    let manifests = MemoryManifests::new("orderings");
    let desk = Desk::default();
    let sandbox = build(&store, &manifests, &desk);
    sandbox
      .request(Request::Mkdir {
        path: "/notes".into(),
        recursive: false,
        mode: 0o755,
      })
      .unwrap();
    let pipe = match sandbox.root().request(Request::Pipe).unwrap() {
      Reply::Pipe { read, write } => (read, write),
      other => panic!("{other:?}"),
    };
    Self {
      rng: Rng::new(seed),
      store,
      manifests,
      desk,
      sandbox,
      engine: Engine::default(),
      phase: Phase::Here,
      pipe,
      next_tag: 0,
      left: Vec::new(),
      committed: Vec::new(),
      trace: String::new(),
    }
  }

  fn note(&mut self, step: &str) {
    let _ = writeln!(self.trace, "{step}");
  }

  /// Takes the replies that are ready, as the engine does.
  fn take(&mut self, completions: Vec<Completion>) -> Result<(), String> {
    for Completion { id, result } in completions {
      let kind = self.engine.waiting.remove(&id).ok_or_else(|| {
        format!("a reply to call {id}, which the engine isn't waiting for")
      })?;
      self.note(&format!("  took {id} {kind:?}: {}", short(&result)));
      self.settle(kind, result)?;
    }
    Ok(())
  }

  fn settle(&mut self, kind: Kind, result: SysResult<Reply>) -> Result<(), String> {
    match (kind, result) {
      (Kind::Tool(tool, tag), Ok(_)) => {
        self.engine.succeeded.insert((tag, tool as u8));
      }
      (Kind::Read, Ok(Reply::Bytes(bytes))) => self.engine.read.extend(bytes),
      (Kind::Write(byte), Ok(_)) => self.engine.written.push(byte),
      (Kind::Read, Ok(other)) => {
        return Err(format!("a pipe call got {other:?}"));
      }
      (_, Err(_)) => {}
    }
    Ok(())
  }

  fn submit(&mut self, kind: Kind, request: Request) -> Result<(), String> {
    let id = self.engine.id();
    self.note(&format!("submit {id} {kind:?}"));
    let Some(result) = self.sandbox.root().submit(id, request) else {
      self.engine.waiting.insert(id, kind);
      return Ok(());
    };
    self.note(&format!("  at once: {}", short(&result)));
    self.settle(kind, result)
  }

  fn tool(&mut self) -> Result<(), String> {
    let tool = [Tool::Post, Tool::Send, Tool::Note][self.rng.below(3)];
    self.next_tag += 1;
    let tag = self.next_tag;
    let later = self.rng.chance(50);
    let hold = self.rng.chance(30);
    self.submit(
      Kind::Tool(tool, tag),
      Request::Call {
        name: tool.name().into(),
        arguments: json!({ "tag": tag, "later": later, "hold": hold }).into(),
        effect: None,
      },
    )
  }

  fn engine_step(&mut self) -> Result<(), String> {
    match self.rng.below(10) {
      0..=3 => self.tool(),
      4 if !self.engine.reading() => self.submit(
        Kind::Read,
        Request::Read {
          fd: self.pipe.0,
          offset: None,
          len: 3,
        },
      ),
      5 if !self.engine.writing() => {
        let byte = u8::try_from(self.rng.below(250)).expect("a byte");
        self.submit(
          Kind::Write(byte),
          Request::Write {
            fd: self.pipe.1,
            offset: None,
            data: vec![byte],
          },
        )
      }
      6 => {
        let ids: Vec<CallId> = self.engine.waiting.keys().copied().collect();
        if ids.is_empty() {
          return Ok(());
        }
        let target = ids[self.rng.below(ids.len())];
        let id = self.engine.id();
        self.note(&format!("cancel {target}"));
        let _ = self
          .sandbox
          .root()
          .submit(id, Request::Cancel { call: target });
        Ok(())
      }
      _ => {
        self.note("poll");
        let ready = self.sandbox.root().ready();
        self.take(ready)
      }
    }
  }

  fn host_step(&mut self) -> Result<(), String> {
    match self.rng.below(4) {
      0 | 1 => {
        let index = self.rng.below(8);
        if self.desk.answer(index) {
          self.note("host answers a call");
        }
        Ok(())
      }
      _ => {
        let held = self.sandbox.held();
        if held.is_empty() {
          return Ok(());
        }
        let held = &held[self.rng.below(held.len())];
        let drafted = !matches!(self.phase, Phase::Here);
        let result = if self.rng.chance(70) {
          self.note(&format!("release {}", held.call));
          self.sandbox.release(held)
        } else {
          self.note(&format!("reject {}", held.call));
          self.sandbox.reject(held, SysError::denied("no"))
        };
        match (drafted, result) {
          (false, Ok(())) => Ok(()),
          (true, Err(error)) if error.errno == Errno::Estale => Ok(()),
          (drafted, result) => Err(format!(
            "an approval {} a draft gave {result:?}",
            if drafted { "after" } else { "without" }
          )),
        }
      }
    }
  }

  fn commit(&mut self) -> Result<(), String> {
    self.note("commit");
    let manifest = self
      .sandbox
      .commit()
      .map_err(|error| format!("commit: {error}"))?;
    self.committed.extend(posts(&manifest.outbox));
    Ok(())
  }

  /// Every post in a generation or the outbox, by tag.
  fn posted(&self) -> Vec<u64> {
    let mut posted = self.committed.clone();
    posted.extend(posts(&self.sandbox.outbox()));
    posted
  }

  fn draft(&mut self) -> Result<(), String> {
    if self.sandbox.draftable().is_err() {
      return Ok(());
    }
    self.note("draft");
    let draft = self
      .sandbox
      .draft(vec![ProcessImage::root("engine")])
      .map_err(|error| format!("draft: {error}"))?;
    self.phase = Phase::Drafted(Box::new(draft), self.engine.clone());
    Ok(())
  }

  fn swap_out(&mut self, draft: Box<Draft>, engine: Engine) {
    let old = self.sandbox.clone();
    let keeper = if self.rng.chance(50) {
      self.note("keep");
      Some(old.keep(&draft))
    } else {
      self.note("abandon");
      old.abandon();
      None
    };
    self.phase = Phase::Out {
      old,
      draft,
      engine,
      keeper,
    };
  }

  fn swap_in(
    &mut self,
    draft: &Draft,
    engine: Engine,
    keeper: Option<&Keeper>,
  ) -> Result<(), String> {
    self.note("swap in");
    let sandbox = build(&self.store, &self.manifests, &self.desk);
    sandbox
      .swap_in(draft)
      .map_err(|error| format!("swap in: {error}"))?;
    sandbox
      .resume(draft, keeper)
      .map_err(|error| format!("resume: {error}"))?;
    let old = std::mem::replace(&mut self.sandbox, sandbox);
    self.left.push(old);
    self.engine = engine;
    Ok(())
  }

  fn poll_keeper(keeper: &Keeper) {
    let mut keeping = keeper.clone();
    let waker = futures_util::task::noop_waker();
    let _ = keeping.poll_unpin(&mut Context::from_waker(&waker));
  }

  /// Checks that the sandboxes the agent left refuse what's asked of them.
  fn check_left(&mut self) -> Result<(), String> {
    let Some(old) = self.left.last().cloned() else {
      return Ok(());
    };
    self.note("ask a sandbox the agent left");
    let id = self.engine.id();
    let submitted = old.root().submit(
      id,
      Request::Call {
        name: "post".into(),
        arguments: json!({ "tag": 0, "later": false, "hold": false }).into(),
        effect: None,
      },
    );
    stale("a submit", submitted.ok_or("a submit waited")?)?;
    stale("a request", old.request(Request::write_file("/late", "x")))?;
    if let Some(held) = old.held().first() {
      stale("a release", old.release(held))?;
    }
    Ok(())
  }

  fn step(&mut self) -> Result<(), String> {
    match std::mem::replace(&mut self.phase, Phase::Here) {
      Phase::Here => match self.rng.below(12) {
        0..=5 => self.engine_step(),
        6..=8 => self.host_step(),
        9 => self.draft(),
        10 if self.rng.chance(50) => self.check_left(),
        10 => self.commit(),
        _ => {
          let index = self.rng.below(8);
          self.desk.answer(index);
          Ok(())
        }
      },
      Phase::Drafted(draft, engine) => match self.rng.below(8) {
        0 | 1 => {
          self.swap_out(draft, engine);
          Ok(())
        }
        2 => {
          self.note("carry on");
          self
            .sandbox
            .carry_on()
            .map_err(|error| format!("carry on: {error}"))?;
          // A canceled draft's effects go into a generation before the next
          // draft can take its place.
          self.commit()
        }
        3 => {
          // The engine moves on, so the draft won't be swapped in.
          self.note("the engine carries on");
          self.tool()
        }
        _ => {
          self.phase = Phase::Drafted(draft, engine);
          self.host_step()
        }
      },
      Phase::Out {
        old,
        draft,
        engine,
        keeper,
      } => match self.rng.below(5) {
        0 => {
          if let Some(keeper) = &keeper {
            self.note("poll the keeper");
            Self::poll_keeper(keeper);
          }
          self.phase = Phase::Out {
            old,
            draft,
            engine,
            keeper,
          };
          Ok(())
        }
        1 => {
          let index = self.rng.below(8);
          if self.desk.answer(index) {
            self.note("host answers a call");
          }
          self.phase = Phase::Out {
            old,
            draft,
            engine,
            keeper,
          };
          Ok(())
        }
        _ => {
          drop(old);
          self.swap_in(&draft, engine, keeper.as_ref())
        }
      },
    }
  }

  /// Checks what must hold after every step.
  fn check(&self) -> Result<(), String> {
    for (tag, count) in self.desk.sends() {
      if count > 1 {
        return Err(format!("send {tag} ran {count} times"));
      }
    }
    if matches!(self.phase, Phase::Out { .. }) {
      // The sandbox the agent left; the swap-in is checked instead.
      return Ok(());
    }
    let mut posted = BTreeMap::<u64, usize>::new();
    for tag in self.posted() {
      *posted.entry(tag).or_default() += 1;
    }
    for (&tag, &count) in &posted {
      if count > 1 {
        return Err(format!(
          "post {tag} is in the outbox or a generation {count} times"
        ));
      }
      let waiting = self
        .engine
        .waiting
        .values()
        .any(|kind| *kind == Kind::Tool(Tool::Post, tag));
      if !waiting && !self.engine.ok(Tool::Post, tag) {
        return Err(format!(
          "post {tag} is in the outbox, but the engine neither waits for it nor saw it succeed"
        ));
      }
    }
    for &(tag, tool) in &self.engine.succeeded {
      if tool == Tool::Note as u8
        && self.sandbox.read_file(&format!("/notes/{tag}")).is_err()
      {
        return Err(format!("note {tag} succeeded, but its file isn't there"));
      }
    }
    if !self.engine.written.starts_with(&self.engine.read) {
      return Err(format!(
        "read {:?} from the pipe, but wrote {:?}",
        self.engine.read, self.engine.written
      ));
    }
    Ok(())
  }

  /// Brings the agent home, answers and approves everything, and takes
  /// every reply.
  fn finish(&mut self) -> Result<(), String> {
    self.note("finish");
    match std::mem::replace(&mut self.phase, Phase::Here) {
      Phase::Here => {}
      Phase::Drafted(..) => {
        self
          .sandbox
          .carry_on()
          .map_err(|error| format!("carry on: {error}"))?;
      }
      Phase::Out {
        draft,
        engine,
        keeper,
        ..
      } => self.swap_in(&draft, engine, keeper.as_ref())?,
    }
    for _ in 0..200 {
      if self.engine.waiting.is_empty() {
        break;
      }
      while self.desk.answer(0) {}
      for held in self.sandbox.held() {
        self
          .sandbox
          .release(&held)
          .map_err(|error| format!("release at the end: {error}"))?;
      }
      if self.engine.reading() && !self.engine.writing() {
        self.submit(
          Kind::Write(255),
          Request::Write {
            fd: self.pipe.1,
            offset: None,
            data: vec![255],
          },
        )?;
      }
      let ready = self.sandbox.root().ready();
      self.take(ready)?;
      self.check()?;
    }
    if !self.engine.waiting.is_empty() {
      return Err(format!("calls never answered: {:?}", self.engine.waiting));
    }
    // The engine has drained the pipe of what it wrote, or reads it now.
    let in_flight = self.sandbox.in_flight();
    if !in_flight.is_empty() {
      return Err(format!("calls left in flight: {in_flight:?}"));
    }
    let bytes = self.sandbox.root().call_bytes();
    if bytes != 0 {
      return Err(format!("the calls still hold {bytes} bytes"));
    }
    let outbox = self.posted();
    for &(tag, tool) in &self.engine.succeeded {
      if tool == Tool::Post as u8 && !outbox.contains(&tag) {
        return Err(format!("post {tag} succeeded, but isn't in the outbox"));
      }
    }
    for tag in outbox {
      if !self.engine.ok(Tool::Post, tag) {
        return Err(format!("post {tag} is in the outbox, but didn't succeed"));
      }
    }
    for (tag, count) in self.desk.sends() {
      if self.engine.ok(Tool::Send, tag) && count != 1 {
        return Err(format!("send {tag} succeeded but ran {count} times"));
      }
    }
    Ok(())
  }

  fn run(&mut self) -> Result<(), String> {
    for _ in 0..STEPS {
      self.step()?;
      self.check()?;
    }
    self.finish()
  }
}

fn posts(entries: &[pocket_sandbox::OutboxEntry]) -> Vec<u64> {
  entries
    .iter()
    .filter(|entry| entry.tool == "post")
    .map(|entry| {
      entry.arguments.to_value().expect("JSON")["tag"]
        .as_u64()
        .expect("a tag")
    })
    .collect()
}

fn short(result: &SysResult<Reply>) -> String {
  match result {
    Ok(reply) => {
      let text = format!("{reply:?}");
      text.chars().take(40).collect()
    }
    Err(error) => format!("{:?}", error.errno),
  }
}

fn seeds() -> Vec<u64> {
  if let Ok(seed) = std::env::var("CALL_ORDERINGS_SEED") {
    return vec![seed.parse().expect("a seed")];
  }
  let runs = std::env::var("CALL_ORDERINGS_RUNS")
    .ok()
    .and_then(|runs| runs.parse().ok())
    .unwrap_or(400);
  (1..=runs).collect()
}

#[test]
fn every_ordering_of_calls_drafts_and_swaps_keeps_each_reply_and_effect_once() {
  let mut failures = Vec::new();
  for seed in seeds() {
    let mut run = Run::new(seed);
    if let Err(error) = run.run() {
      failures.push((seed, error, run.trace));
    }
  }
  if let Some((seed, error, trace)) = failures.first() {
    panic!(
      "{} of the runs failed; the first, seed {seed}: {error}\n{trace}",
      failures.len()
    );
  }
}

//! Every `HeapSize` charge covers what the allocator really hands out for
//! the value, measured by a global allocator that asks malloc how big each
//! block it returned is. The values are random and are made the way the
//! sandbox gets them: decoded from a guest's header, read back from a
//! record, or built up a push at a time.

#![allow(unsafe_code)]
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::c_void;

use pocket_abi::buffers::{decode, encode};
use pocket_abi::{
  AttrTarget, Body, DirEntry, Effect, Errno, Json, Kind, Metadata, MountCaps, MountInfo,
  PathRef, RecoveryAction, RecoveryIssue, Reply, Request, SysError, ToolDescriptor,
  TransactionOutcome,
};
use pocket_contracts::{FetchRequest, FetchResponse, HeapSize, OutboxEntry};
use pocket_store::{Arguments, CallRecord, EffectRecord, HeldCall};
use serde_json::{Map, Value};

unsafe extern "C" {
  #[cfg(target_os = "macos")]
  fn malloc_size(pointer: *const c_void) -> usize;
  #[cfg(target_os = "macos")]
  fn malloc_good_size(size: usize) -> usize;
  #[cfg(target_os = "linux")]
  fn malloc_usable_size(pointer: *mut c_void) -> usize;
}

/// Past this, macOS may hand out a larger region it kept from an earlier
/// free, which says nothing about the request, so a block this big is
/// counted at the size a fresh request for it gets.
#[cfg(target_os = "macos")]
const LARGE: usize = 128 << 10;

/// How big the block at `pointer`, which was asked for `requested` bytes,
/// really is.
fn block(pointer: *mut u8, requested: usize) -> isize {
  #[cfg(target_os = "macos")]
  // SAFETY: `pointer` is a live block from the system allocator, and
  // `malloc_good_size` only computes.
  let size = unsafe {
    if requested > LARGE {
      malloc_good_size(requested)
    } else {
      malloc_size(pointer.cast())
    }
  };
  #[cfg(target_os = "linux")]
  // SAFETY: `pointer` is a live block from the system allocator.
  let size = glibc(unsafe { malloc_usable_size(pointer.cast()) }, requested);
  size.cast_signed()
}

/// glibc's smallest chunk. A chunk it reuses, or grows or shrinks in
/// place, keeps any remainder smaller than this rather than splitting it
/// off, so a block can be up to 16 bytes bigger than the request needs,
/// depending on what was freed before rather than on the request.
#[cfg(target_os = "linux")]
const MINSIZE: usize = 32;

/// What glibc's block of `usable` bytes, asked for `requested`, counts as:
/// what a fresh chunk for the request gives, unless the block is bigger
/// by a whole chunk or more, which glibc would have split off.
#[cfg(target_os = "linux")]
fn glibc(usable: usize, requested: usize) -> usize {
  let fresh = (requested + 8).next_multiple_of(16).max(MINSIZE) - 8;
  if usable >= fresh && usable - fresh < MINSIZE {
    fresh
  } else {
    usable
  }
}

thread_local! {
  static COUNTING: Cell<bool> = const { Cell::new(false) };
  static HELD: Cell<isize> = const { Cell::new(0) };
}

fn counting() -> bool {
  COUNTING.with(Cell::get)
}

fn add(bytes: isize) {
  HELD.with(|held| held.set(held.get() + bytes));
}

/// The system allocator, counting the blocks the thread being measured holds.
struct Counting;

// SAFETY: every call goes to `System`; the counts only read block sizes.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    // SAFETY: the caller's contract, passed on.
    let pointer = unsafe { System.alloc(layout) };
    if counting() && !pointer.is_null() {
      add(block(pointer, layout.size()));
    }
    pointer
  }

  unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
    if counting() {
      add(-block(pointer, layout.size()));
    }
    // SAFETY: the caller's contract, passed on.
    unsafe { System.dealloc(pointer, layout) }
  }

  unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    let before = if counting() {
      block(pointer, layout.size())
    } else {
      0
    };
    // SAFETY: the caller's contract, passed on.
    let moved = unsafe { System.realloc(pointer, layout, size) };
    if counting() && !moved.is_null() {
      add(block(moved, size) - before);
    }
    moved
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Builds a value and checks that its charge covers the blocks it holds.
fn check<T: HeapSize>(what: &str, build: impl FnOnce() -> T) {
  HELD.with(|held| held.set(0));
  COUNTING.with(|on| on.set(true));
  let value = build();
  COUNTING.with(|on| on.set(false));
  let held = HELD.with(Cell::get);
  let charge = value.heap_size();
  assert!(
    charge.cast_signed() >= held,
    "{what} holds {held} bytes but is charged {charge}"
  );
  drop(value);
}

/// A small, seeded generator, so a failure repeats.
struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 << 13;
    self.0 ^= self.0 >> 7;
    self.0 ^= self.0 << 17;
    self.0
  }

  fn below(&mut self, bound: usize) -> usize {
    usize::try_from(self.next() % bound as u64).expect("below a usize")
  }

  /// A length that is usually short and sometimes crosses the allocator's
  /// larger classes.
  fn len(&mut self) -> usize {
    match self.below(20) {
      0 => self.below(40_000),
      1..=3 => self.below(3000),
      _ => self.below(80),
    }
  }

  fn text(&mut self) -> String {
    let len = self.len();
    (0..len)
      .map(|_| match self.below(40) {
        0 => '"',
        1 => '\\',
        2 => 'é',
        3 => '\u{1F600}',
        _ => char::from(b"abcdefghijklmnopqrstuvwxyz"[self.below(26)]),
      })
      .collect()
  }

  fn bytes(&mut self) -> Vec<u8> {
    let len = self.len();
    (0..len).map(|_| self.next().to_le_bytes()[0]).collect()
  }

  fn pairs(&mut self) -> Vec<(String, String)> {
    let count = self.below(40);
    (0..count).map(|_| (self.text(), self.text())).collect()
  }

  fn strings(&mut self) -> Vec<String> {
    let count = self.below(40);
    (0..count).map(|_| self.text()).collect()
  }

  fn value(&mut self, depth: usize) -> Value {
    let choice = if depth == 0 {
      self.below(4)
    } else {
      self.below(6)
    };
    match choice {
      0 => Value::Null,
      1 => Value::Bool(self.next().is_multiple_of(2)),
      2 => Value::from(self.next() >> 12),
      3 => Value::String(self.text()),
      4 => {
        let most = if depth == 4 && self.below(4) == 0 {
          2000
        } else {
          8
        };
        let count = self.below(most);
        Value::Array((0..count).map(|_| self.value(depth - 1)).collect())
      }
      _ => {
        let most = if depth == 4 && self.below(4) == 0 {
          2000
        } else {
          8
        };
        let count = self.below(most);
        let mut map = Map::new();
        for _ in 0..count {
          let key = self.text();
          map.insert(key, self.value(depth - 1));
        }
        Value::Object(map)
      }
    }
  }

  fn json(&mut self) -> Json {
    Json::from_value(&self.value(4))
  }

  fn path(&mut self) -> PathRef {
    PathRef::new(self.text())
  }

  fn error(&mut self, depth: usize) -> SysError {
    let mut error = SysError::new(Errno::Eio, self.text());
    if depth > 0 && self.next().is_multiple_of(2) {
      let recovery = (0..=self.below(4))
        .map(|_| RecoveryIssue {
          action: match self.below(3) {
            0 => RecoveryAction::AdoptMount { path: self.text() },
            1 => RecoveryAction::MarkChildOutbox {
              context: self.text(),
              generation: 1,
              sequence: 2,
            },
            _ => RecoveryAction::Flush,
          },
          error: self.error(depth - 1),
        })
        .collect();
      error.transaction = Some(Box::new(TransactionOutcome::Linked {
        context: self.text(),
        generation: 3,
        recovery,
      }));
    }
    error
  }

  fn request(&mut self) -> Request {
    match self.below(12) {
      0 => Request::Call {
        name: self.text(),
        arguments: self.json(),
        effect: None,
      },
      1 => Request::Control {
        path: self.path(),
        name: self.text(),
        value: (self.next().is_multiple_of(2)).then(|| self.json()),
      },
      2 => Request::Fetch {
        method: "POST".into(),
        url: self.text(),
        headers: self.pairs(),
        body: Body::Bytes(self.bytes()),
        response: pocket_abi::ResponseMode::default(),
        effect: None,
      },
      3 => Request::Spawn {
        program: self.text(),
        args: self.strings(),
        env: self.pairs(),
        cwd: Some(self.text()),
        stdio: [pocket_abi::Stdio::Inherit; 3],
        fds: vec![(3, 4); self.below(40)],
      },
      4 => Request::WriteFile {
        path: self.path(),
        data: self.bytes(),
        flags: pocket_abi::OpenFlags::create_truncate(),
        mode: 0o644,
        atomic: false,
      },
      5 => Request::Write {
        fd: 3,
        offset: None,
        data: self.bytes(),
      },
      6 => Request::Rename {
        from: self.path(),
        to: self.path(),
        mode: pocket_abi::RenameMode::default(),
      },
      7 => Request::Symlink {
        target: self.text(),
        path: self.path(),
      },
      8 => Request::Poll {
        interests: vec![(3, pocket_abi::Interest::Readable); self.below(400)],
        deadline: None,
      },
      9 => Request::Readdir {
        path: self.path(),
        cursor: Some(self.text()),
        limit: 10,
      },
      10 => Request::SetAttr {
        target: AttrTarget::Path {
          path: self.path(),
          follow: true,
        },
        mode: None,
        atime: None,
        mtime: None,
        size: None,
      },
      _ => Request::Link {
        existing: self.path(),
        new: self.path(),
      },
    }
  }

  fn tool(&mut self) -> ToolDescriptor {
    let mut tool = ToolDescriptor::new(self.text(), [Effect::Pure, Effect::Staged]);
    tool.description = self.text();
    tool.input_schema = self.value(3);
    tool.output_schema = self.value(3);
    tool
  }

  fn reply(&mut self) -> Reply {
    match self.below(9) {
      0 => Reply::Metadata(metadata(&self.text())),
      1 => Reply::Entries {
        entries: (0..self.below(200))
          .map(|_| DirEntry {
            name: self.text(),
            kind: Kind::File,
          })
          .collect(),
        next: Some(self.text()),
      },
      2 => Reply::Path(self.text()),
      3 => Reply::Bytes(self.bytes()),
      4 => Reply::Mounts(
        (0..self.below(20))
          .map(|_| MountInfo {
            path: self.text(),
            caps: MountCaps::VERSIONED,
            features: pocket_abi::MountFeatures::default(),
          })
          .collect(),
      ),
      5 => Reply::Response {
        status: 200,
        headers: self.pairs(),
        body: self.bytes(),
      },
      6 => Reply::Strings(self.strings()),
      7 => Reply::Json(self.json()),
      _ => Reply::Tools((0..self.below(6)).map(|_| self.tool()).collect()),
    }
  }
}

fn metadata(version: &str) -> Metadata {
  serde_json::from_value::<Metadata>(serde_json::json!({
    "kind": "file", "size": 0, "mode": 0, "ino": 0, "dev": 0, "nlink": 1,
    "uid": 0, "gid": 0,
    "modified": { "seconds": 0, "nanos": 0 },
    "changed": { "seconds": 0, "nanos": 0 },
    "accessed": null,
    "version": version,
  }))
  .expect("metadata")
}

/// A round trip through the encoding engines and the sandbox share.
fn decoded<T: serde::Serialize + serde::de::DeserializeOwned>(
  value: &T,
) -> impl FnOnce() -> T {
  let (header, buffers) = encode(value).expect("encodes");
  move || decode(&header, buffers).expect("decodes")
}

/// A round trip through JSON, as a record is read back.
fn read<T: serde::Serialize + serde::de::DeserializeOwned>(
  value: &T,
) -> impl FnOnce() -> T {
  let text = serde_json::to_string(value).expect("encodes");
  move || serde_json::from_str(&text).expect("decodes")
}

const RUNS: u64 = 100;

#[test]
fn strings_and_byte_vectors_are_charged_what_they_hold() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let text = rng.text();
    check("a pushed string", || {
      let mut built = String::new();
      for c in text.chars() {
        built.push(c);
      }
      built
    });
    check("a copied string", || text.clone());
    check("an owned cow", || Cow::<str>::Owned(text.clone()));
    let bytes = rng.bytes();
    check("pushed bytes", || {
      let mut built = Vec::new();
      for &byte in &bytes {
        built.push(byte);
      }
      built
    });
    check("a boxed string", || Box::new(text.clone()));
    let strings = rng.strings();
    check("pushed strings", || {
      let mut built = Vec::new();
      for text in &strings {
        built.push(text.clone());
      }
      built
    });
    check("pairs", || rng.pairs());
  }
}

#[test]
fn maps_are_charged_at_least_their_nodes() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let count = rng.below(if seed % 5 == 0 { 5000 } else { 60 });
    let keys: Vec<String> = (0..count).map(|_| rng.text()).collect();
    check("a map of strings", || {
      keys
        .iter()
        .map(|key| (key.clone(), key.clone()))
        .collect::<BTreeMap<_, _>>()
    });
    check("a map of numbers", || {
      keys
        .iter()
        .enumerate()
        .map(|(index, key)| (index as u64, key.len() as u64 ^ index as u64))
        .collect::<BTreeMap<_, _>>()
    });
  }
}

#[test]
fn json_is_charged_at_least_its_heap_however_it_arrives() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let value = rng.value(4);
    let text = serde_json::to_string(&value).expect("encodes");
    check("parsed json", || {
      serde_json::from_str::<Value>(&text).expect("decodes")
    });
    check("cloned json", || value.clone());
    check("boxed json", || Box::new(value.clone()));
    check("held json", || {
      serde_json::from_str::<Json>(&text).expect("decodes")
    });
    check("json from a value", || Json::from_value(&value));
  }
}

#[test]
fn errors_are_charged_with_their_transactions() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let error = rng.error(2);
    check("an error", || error.clone());
    check("a read error", read(&error));
  }
}

#[test]
fn guest_requests_are_charged_at_least_their_heap() {
  for seed in 1..=RUNS * 2 {
    let mut rng = Rng(seed);
    let request = rng.request();
    check("a decoded request", decoded(&request));
    check("a copied request", || request.clone());
  }
}

#[test]
fn replies_are_charged_at_least_their_heap() {
  for seed in 1..=RUNS * 2 {
    let mut rng = Rng(seed);
    let reply = rng.reply();
    check("a reply", || reply.clone());
    check("a decoded reply", decoded(&reply));
  }
}

#[test]
fn host_values_are_charged_at_least_their_heap() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let entry = OutboxEntry {
      sequence: seed,
      tool: rng.text(),
      arguments: rng.json(),
      receipt: rng.json(),
      key: Some(rng.text()),
    };
    check("an outbox entry", || entry.clone());
    check("a read outbox entry", read(&entry));
    let (method, url, headers, body) = (rng.text(), rng.text(), rng.pairs(), rng.bytes());
    check("a fetch request", || FetchRequest {
      method: method.clone(),
      url: url.clone(),
      headers: headers.clone(),
      body: body.clone(),
    });
    check("a fetch response", || {
      let mut built = FetchResponse::default();
      for pair in &headers {
        built.headers.push(pair.clone());
      }
      for chunk in body.chunks(512) {
        built.body.extend_from_slice(chunk);
      }
      built
    });
    let tool = rng.tool();
    check("a tool", || tool.clone());
    check("a read tool", read(&tool));
    let version = rng.text();
    check("metadata", || metadata(&version));
  }
}

#[test]
fn stored_records_are_charged_at_least_their_heap() {
  for seed in 1..=RUNS {
    let mut rng = Rng(seed);
    let request = rng.request();
    let held = HeldCall {
      pid: 1,
      call: seed,
      ticket: seed,
      request: request.clone(),
    };
    check("a held call", || held.clone());
    check("a read held call", read(&held));
    let call = CallRecord::new(1, seed, &request, false);
    check("a call record", || call.clone());
    check("a read call record", read(&call));
    let arguments = rng.json();
    let effect = EffectRecord {
      opcode: 1,
      name: Cow::Owned(rng.text()),
      effect: Effect::Staged,
      tool: Some(rng.text()),
      arguments: Some(Arguments::of(&arguments)),
      count: 1,
    };
    check("an effect record", || effect.clone());
    check("a read effect record", read(&effect));
  }
}

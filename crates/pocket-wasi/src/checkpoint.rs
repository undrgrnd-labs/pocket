//! What the WASI layer keeps so a command blocked in an import can be
//! unwound out of `_start` with Asyncify, saved, and rewound into the same
//! import later, in this instance or a fresh one.
//!
//! An import may make several kernel calls before the one that blocks: a
//! `poll_oneoff` reads the clock before it sleeps, and an `fd_read` with
//! several vectors may fill the first before it waits on the second. The
//! calls already answered have moved bytes or read the clock, so they can't
//! be made again. Each import therefore keeps a journal of the replies it
//! got. When a rewind runs the import again, from the top, its calls are
//! answered from the journal in order, and only the call that blocked goes
//! to the kernel again. That call moved nothing while it waited (see
//! [`Pending`]), so issuing it again is the same as carrying on waiting.

use std::collections::VecDeque;

use pocket_abi::{Fd, Kind, Reply, Request, SysError, SysResult, Timestamp};
use pocket_contracts::HeapSize;
use serde::{Deserialize, Serialize};

use crate::{Append, Cursor, Paging};

/// Where a command is in an unwind or a rewind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Phase {
  /// Running normally, or not started.
  #[default]
  Running,
  /// An import has started Asyncify's unwind, and the stack is coming down
  /// to `_start`.
  Unwinding,
  /// Out of `_start`, with the stack saved in the Asyncify buffer.
  Unwound,
  /// Asyncify's rewind has started, and the stack is going back up to the
  /// import that unwound.
  Rewinding,
}

/// The most fuel an unwind may use, from the import's call to
/// `asyncify_start_unwind` to the return of `asyncify_stop_unwind`. A real
/// unwind runs a few instructions a frame and saves locals into a buffer of
/// `BUFFER_PAGES` pages, which bounds the frames, so it takes a few hundred
/// for a small stack and far less than this for any. A module whose
/// controls only pretend to unwind, and keep `_start` running, runs out of
/// it and fails rather than running forever while its driver waits for the
/// unwind to end.
pub(crate) const UNWIND_FUEL: u64 = 1 << 24;

/// The most kernel calls one import's journal keeps.
pub(crate) const MAX_JOURNAL: usize = 1024;

/// The most bytes the replies in one import's journal may take in memory.
pub(crate) const MAX_JOURNAL_BYTES: usize = 1 << 20;

/// What Binaryen's `asyncify_get_state` returns while unwinding.
pub(crate) const ASYNCIFY_UNWINDING: i32 = 1;

/// One kernel call an import made and the reply it got.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
  /// The request's [opcode](Request::opcode), so a replay can check that
  /// the import asks for the same thing again.
  pub(crate) opcode: u16,
  pub(crate) result: SysResult<Reply>,
}

/// The call an import is blocked in, as much of it as deciding whether it
/// can be unwound needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pending {
  /// A read or write of a descriptor: safe to drop and issue again if the
  /// descriptor is a pipe, since a pipe read waits only while the pipe is
  /// empty and a pipe write only while it's full.
  Transfer { fd: Fd, name: &'static str },
  /// A sleep until a time on the monotonic clock.
  Sleep { until: Timestamp },
  /// A wait for descriptors to be ready, which moves nothing.
  Poll,
  /// Anything else, which this layer doesn't know to be safe to drop.
  Other { name: &'static str },
}

impl Pending {
  pub(crate) fn of(request: &Request) -> Self {
    match request {
      Request::Read { fd, .. } | Request::Write { fd, .. } => Self::Transfer {
        fd: *fd,
        name: request.name(),
      },
      Request::Sleep { until } => Self::Sleep { until: *until },
      Request::Poll { .. } => Self::Poll,
      _ => Self::Other {
        name: request.name(),
      },
    }
  }

  /// Why the call can't be unwound, given what `fd` is for a transfer, or
  /// `None` if it can.
  pub(crate) fn refusal(self, kind: Option<Kind>) -> Option<String> {
    match self {
      Self::Transfer { fd, name } => match kind {
        Some(Kind::Pipe | Kind::Stream) => None,
        _ => Some(format!(
          "the command is blocked in a {name} of descriptor {fd}, which isn't a \
           pipe, so it may have started and can't be issued again"
        )),
      },
      Self::Sleep { .. } | Self::Poll => None,
      Self::Other { name } => Some(format!(
        "the command is blocked in a {name}, which can't be issued again; it can \
         unwind once it blocks in a pipe read or write or a sleep"
      )),
    }
  }
}

/// Asyncify's data buffer: a header of two `i32`s, the next free byte and
/// the end, and then the saved stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Buffer {
  pub(crate) start: u32,
  pub(crate) end: u32,
}

/// The checkpoint state [`Wasi`](crate::Wasi) carries.
#[derive(Debug, Default)]
pub(crate) struct Checkpoint {
  pub(crate) buffer: Option<Buffer>,
  pub(crate) phase: Phase,
  /// The replies the current import has had, oldest first, up to
  /// [`MAX_JOURNAL`] of them in [`MAX_JOURNAL_BYTES`].
  journal: Vec<Entry>,
  /// The bytes the journal's replies take in memory. Once the current
  /// import has had more replies than the journal keeps, the journal is let
  /// go and this is past [`MAX_JOURNAL_BYTES`] for the rest of the import,
  /// which then can't be unwound.
  journal_bytes: usize,
  /// The replies a rewound import gets back, before it calls the kernel.
  replay: VecDeque<Entry>,
  /// The call the import is blocked in.
  pub(crate) pending: Option<Pending>,
  /// For an import unwound in a sleep, when the sleep ends on the realtime
  /// clock: the monotonic clock means nothing in another sandbox.
  pub(crate) wake_at: Option<Timestamp>,
  /// Whether to keep a journal: only commands that can be unwound need one.
  pub(crate) journaled: bool,
  /// The fuel set aside while an unwind runs on [`UNWIND_FUEL`], given back
  /// once it's out of `_start`.
  pub(crate) unwind_reserve: u64,
  /// Set while one of Asyncify's control exports runs. Binaryen's only move
  /// the stack in and out of the buffer, so a module whose control calls an
  /// import isn't Binaryen's, and the import traps; see
  /// [`control`](crate::control).
  pub(crate) control: bool,
  /// Set while an import runs. The only wasm an import calls is a control
  /// export, which may not call imports, so an import that finds this set
  /// was reached from inside another import, and traps. Wasmtime runs each
  /// call into wasm from the host on a fiber of its own, with a fresh stack
  /// limit, so nothing else would stop a module that recursed this way from
  /// nesting fibers until the host ran out of memory.
  pub(crate) in_import: bool,
}

impl Checkpoint {
  pub(crate) fn rewinding(&self) -> bool {
    self.phase == Phase::Rewinding
  }

  /// The buffer to unwind into, once an import has decided to unwind.
  pub(crate) fn unwinding(&self) -> Option<Buffer> {
    self.buffer.filter(|_| self.phase == Phase::Unwinding)
  }

  /// Starts an import call: a rewound one replays its journal, and any
  /// other starts a fresh one.
  pub(crate) fn enter(&mut self, rewound: bool) {
    self.pending = None;
    self.journal_bytes = 0;
    if rewound {
      self.phase = Phase::Running;
      self.replay = std::mem::take(&mut self.journal).into();
    } else {
      self.journal.clear();
      self.replay.clear();
      self.wake_at = None;
    }
  }

  /// The saved reply to a call with `opcode`, while a rewound import
  /// replays its journal. The reply goes back in the journal, in case the
  /// import is unwound again before it returns. A different call than the
  /// one journaled means the import didn't run the same way again, which
  /// fails the call.
  pub(crate) fn replayed(&mut self, opcode: u16) -> Option<SysResult<Reply>> {
    let entry = self.replay.pop_front()?;
    if entry.opcode == opcode {
      let result = entry.result.clone();
      self.keep(entry);
      return Some(result);
    }
    self.replay.clear();
    Some(Err(SysError::io(format!(
      "the rewound import made call {opcode:#06x} where it had made {:#06x}",
      entry.opcode
    ))))
  }

  /// Whether the current import has had more replies than its journal
  /// keeps, so it can't be unwound.
  pub(crate) fn overflowed(&self) -> bool {
    self.journal_bytes > MAX_JOURNAL_BYTES
  }

  /// Journals the reply to a call with `opcode`, if the command keeps a
  /// journal and it has room.
  pub(crate) fn record(&mut self, opcode: u16, result: &SysResult<Reply>) {
    if self.journaled && !self.overflowed() {
      self.keep(Entry {
        opcode,
        result: result.clone(),
      });
    }
  }

  /// Adds `entry` to the journal, or, past [`MAX_JOURNAL`] entries or
  /// [`MAX_JOURNAL_BYTES`], lets the journal go and marks the import as one
  /// that can't be unwound.
  fn keep(&mut self, entry: Entry) {
    if self.overflowed() {
      return;
    }
    self.journal_bytes = self
      .journal_bytes
      .saturating_add(size_of::<Entry>())
      .saturating_add(entry.result.heap_size());
    if self.journal.len() >= MAX_JOURNAL || self.overflowed() {
      self.journal_bytes = usize::MAX;
      self.journal = Vec::new();
      return;
    }
    self.journal.push(entry);
  }
}

/// The WASI layer's own state in a command's image: the descriptor
/// bookkeeping the kernel doesn't keep, and the import call that was
/// unwound.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WasiState {
  /// The kernel descriptor that the guest sees as its one preopen, `/`.
  pub(crate) preopen: Option<Fd>,
  /// The arguments and environment, once the guest has asked for them, so
  /// it sees the same ones after a restore.
  pub(crate) args: Option<Vec<String>>,
  pub(crate) environ: Option<Vec<String>>,
  /// The descriptors in append mode, and how they got there.
  pub(crate) append: Vec<(Fd, Append)>,
  /// The page of each directory an `fd_readdir` is partway through.
  #[serde(default)]
  pub(crate) pages: Vec<(Fd, Paging)>,
  /// Whole directory listings, `.` and `..` first, as images from before
  /// `fd_readdir` paged kept them. A restore reads them as pages that
  /// start past `..` and have nothing after them; nothing writes them now.
  #[serde(default, skip_serializing)]
  pub(crate) listings: Vec<(Fd, Vec<(String, Kind)>)>,
  /// The replies the unwound import had had.
  pub(crate) journal: Vec<Entry>,
  /// When an unwound sleep ends, on the realtime clock.
  pub(crate) wake_at: Option<Timestamp>,
}

impl crate::Wasi {
  pub(crate) fn state(&self) -> WasiState {
    let mut append: Vec<_> = self.append.iter().map(|(fd, how)| (*fd, *how)).collect();
    append.sort_unstable_by_key(|(fd, _)| *fd);
    let mut pages: Vec<_> = self
      .listings
      .iter()
      .map(|(fd, paging)| (*fd, paging.clone()))
      .collect();
    pages.sort_unstable_by_key(|(fd, _)| *fd);
    WasiState {
      preopen: self.preopen,
      args: self.args.clone(),
      environ: self.environ.clone(),
      append,
      pages,
      listings: Vec::new(),
      journal: self.checkpoint.journal.clone(),
      wake_at: self.checkpoint.wake_at,
    }
  }

  /// Puts back what [`state`](Self::state) saved, as of an unwound import.
  pub(crate) fn restore(&mut self, state: WasiState) {
    self.preopen = state.preopen;
    self.args = state.args;
    self.environ = state.environ;
    self.append = state.append.into_iter().collect();
    self.listings.clear();
    let old = state.listings.into_iter().map(|(fd, listing)| {
      let paging = Paging {
        entries: listing.into_iter().skip(2).collect(),
        cursor: Cursor::End,
        ..Paging::default()
      };
      (fd, paging)
    });
    for (fd, paging) in old.chain(state.pages) {
      self.keep_paging(fd, paging);
    }
    self.checkpoint.journal = state.journal;
    self.checkpoint.replay.clear();
    self.checkpoint.pending = None;
    self.checkpoint.wake_at = state.wake_at;
    self.checkpoint.phase = Phase::Unwound;
  }
}

#[cfg(test)]
mod tests {
  use pocket_abi::{Kind, Reply};

  use super::{Checkpoint, MAX_JOURNAL, MAX_JOURNAL_BYTES, WasiState};
  use crate::{Cursor, Wasi};

  fn journaling() -> Checkpoint {
    let mut checkpoint = Checkpoint {
      journaled: true,
      ..Checkpoint::default()
    };
    checkpoint.enter(false);
    checkpoint
  }

  #[test]
  fn a_journal_past_its_count_is_let_go_and_marks_the_import() {
    let mut checkpoint = journaling();
    for _ in 0..MAX_JOURNAL {
      checkpoint.record(0x0401, &Ok(Reply::Unit));
    }
    assert!(!checkpoint.overflowed());
    assert_eq!(checkpoint.journal.len(), MAX_JOURNAL);
    for _ in 0..1_000_000 {
      checkpoint.record(0x0401, &Ok(Reply::Unit));
    }
    assert!(checkpoint.overflowed());
    assert_eq!(checkpoint.journal.len(), 0);
    assert_eq!(checkpoint.journal.capacity(), 0, "its memory is let go");

    checkpoint.enter(false);
    assert!(!checkpoint.overflowed(), "the next import starts afresh");
  }

  #[test]
  fn a_journal_past_its_bytes_is_let_go() {
    let mut checkpoint = journaling();
    let reply = Ok(Reply::Bytes(vec![0; MAX_JOURNAL_BYTES / 2]));
    checkpoint.record(0x0501, &reply);
    assert!(!checkpoint.overflowed());
    checkpoint.record(0x0501, &reply);
    assert!(checkpoint.overflowed());
    assert_eq!(checkpoint.journal.len(), 0);
  }

  #[test]
  fn an_image_from_before_paging_restores_its_listings_as_pages() {
    let old = r#"{
      "preopen": 3, "args": null, "environ": null, "append": [],
      "listings": [[5, [[".", "directory"], ["..", "directory"], ["a", "file"]]]],
      "journal": [], "wakeAt": null
    }"#;
    let state: WasiState = serde_json::from_str(old).expect("an old state");
    let mut wasi = Wasi::detached();
    wasi.restore(state);
    let paging = &wasi.listings[&5];
    assert_eq!(paging.at, 2);
    assert_eq!(paging.entries, [("a".to_owned(), Kind::File)]);
    assert_eq!(paging.cursor, Cursor::End);

    // And it saves them as pages, which read back the same.
    let saved = serde_json::to_string(&wasi.state()).expect("encodes");
    assert!(!saved.contains("listings"), "{saved}");
    let mut again = Wasi::detached();
    again.restore(serde_json::from_str(&saved).expect("a new state"));
    assert_eq!(again.listings, wasi.listings);
  }
}

/// Some of what one sandbox lets its guests hold on the host at once. A
/// guest that reaches a limit gets `EAGAIN` from the call that would pass it,
/// and can retry once something finishes.
///
/// These bound particular resources, not the sandbox's total use of host
/// memory. Most are per process, so a sandbox can hold up to
/// [`processes`](Self::processes) times as much, and some things aren't
/// counted at all: [`call_bytes`](Self::call_bytes) counts the data of
/// writes and fetch bodies and of replies, not other requests' arguments or
/// a tool call's JSON, and pipe buffers and open files are bounded by their
/// own fixed caps rather than here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
  /// Calls in flight per process, held ones included. A call is in flight
  /// from the moment its process submits it until its reply is taken.
  pub calls: usize,
  /// Bytes of guest data that a process's calls in flight keep: what pending
  /// writes and fetch bodies hold on the host after the guest let go of its
  /// own copy, and each reply from when it's ready until it's taken. A file
  /// read, a `ReadFile` and a spawn's image set their room aside before they
  /// read, and fail with `EAGAIN` if there isn't any; a fetch's response and
  /// a directory page are counted once the sandbox has them. One call that
  /// carries more than this still goes ahead when the process has nothing
  /// else in flight, since it may finish at once; so the most a process
  /// holds is the larger of this and its biggest call. One batch of replies
  /// ([`Process::ready`](crate::Process::ready),
  /// [`Process::wait`](crate::Process::wait)) holds no more than this either,
  /// or one reply if that's larger.
  ///
  /// It also caps what one guest `ReadFile` returns: a larger file fails
  /// with `EFBIG`, and the guest can read it in parts instead.
  pub call_bytes: usize,
  /// Processes the sandbox has at once, the root, running children and
  /// children nobody has waited for yet. The host's own context doesn't
  /// count. A spawn past it fails with `EAGAIN`.
  pub processes: usize,
  /// Bytes of standard output, and of standard error, that the sandbox
  /// keeps for [`Sandbox::stdout`](crate::Sandbox::stdout) and
  /// [`Sandbox::stderr`](crate::Sandbox::stderr) to return. Past it the
  /// oldest bytes are dropped, so the host sees the most recent output;
  /// taking the output ([`Sandbox::take_stdout`](crate::Sandbox::take_stdout))
  /// empties the buffer and so makes room.
  pub stdio_bytes: usize,
  /// Operations on blocking mounts, such as host directories, that the
  /// sandbox has queued or running on the threads every sandbox shares. One
  /// past it waits for an earlier one to finish, so a busy sandbox slows
  /// itself and not the others. An operation keeps its place until its work
  /// is done, even when the call it was for is canceled.
  pub blocking: usize,
  /// Bytes of files that were deleted while still open that one checkpoint
  /// or draft may carry. Such a file has no name to commit it under, so a
  /// checkpoint or draft copies its contents into the manifest or draft
  /// itself, and holds them in memory while it does. Past this the
  /// checkpoint or draft fails with `EFBIG`, however large the files say
  /// they are, until the guest closes them.
  pub orphan_bytes: usize,
}

impl Default for Limits {
  fn default() -> Self {
    Self {
      calls: 1024,
      call_bytes: 64 << 20,
      processes: 256,
      stdio_bytes: 16 << 20,
      blocking: 16,
      orphan_bytes: 64 << 20,
    }
  }
}

use super::files::{endpoint, null, too_many_files};
use super::{
  DEFAULT_PATH, Inner, MAX_FDS, Process, SCRIPT_DEPTH, STDIN, Slot, State, Target,
  WASM_MAGIC,
};
use crate::pipe::{Waiter, pipe};
use crate::process::{Executable, Image, Launched, too_many};
use crate::vfs::Loc;
use pocket_abi::{
  Clock, Errno, ExitStatus, Fd, Interest, Kind, MAX_SCRIPT_BYTES, MAX_WASM_BYTES, Pid,
  Reply, Signal, Stdio, SysError, SysResult, Timestamp, lock,
};
use pocket_contracts::VmBuffer;
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::Poll;

/// How many bytes of an executable are read first: enough for the Wasm magic
/// or a `#!`, which say how large it may be.
const HEAD: u32 = 4;

pub(super) struct Spawn<'a> {
  /// The submitted call this is, if it is one, whose share of the call
  /// budget the program's image takes while it's read.
  pub(super) call: Option<Slot>,
  pub(super) program: &'a str,
  pub(super) args: &'a [String],
  pub(super) env: &'a [(String, String)],
  pub(super) cwd: Option<&'a str>,
  pub(super) stdio: &'a [Stdio; 3],
  pub(super) fds: &'a [(Fd, Fd)],
}

fn shebang(bytes: &[u8]) -> Option<(String, Option<String>)> {
  let line = bytes.strip_prefix(b"#!")?;
  let end = line
    .iter()
    .position(|byte| *byte == b'\n')
    .unwrap_or(line.len());
  let line = std::str::from_utf8(&line[..end]).ok()?.trim();
  let (interpreter, argument) = match line.split_once(char::is_whitespace) {
    Some((interpreter, argument)) => (interpreter, Some(argument.trim())),
    None => (line, None),
  };
  if interpreter.is_empty() {
    return None;
  }
  let argument = argument.filter(|argument| !argument.is_empty());
  match argument {
    Some(argument) if interpreter.rsplit('/').next() == Some("env") => {
      // `env -S` only asks env to split the rest of the line into words,
      // which is what we do anyway.
      let argument = match argument.split_once(char::is_whitespace) {
        Some(("-S" | "--split-string", rest)) => rest.trim(),
        _ => argument,
      };
      let (program, rest) = match argument.split_once(char::is_whitespace) {
        Some((program, rest)) => (program, Some(rest.trim().to_owned())),
        None => (argument, None),
      };
      Some((program.to_owned(), rest.filter(|rest| !rest.is_empty())))
    }
    _ => Some((interpreter.to_owned(), argument.map(str::to_owned))),
  }
}

fn search_path<'a>(
  env: &'a [(String, String)],
  inherited: &'a [(String, String)],
) -> String {
  env
    .iter()
    .chain(inherited)
    .find(|(name, _)| name == "PATH")
    .map_or_else(|| DEFAULT_PATH.to_owned(), |(_, value)| value.clone())
}

impl Inner {
  pub(super) fn finish(
    &self,
    code: i32,
    signal: Option<Signal>,
    admission: super::capture::Admission,
  ) {
    let (files, cwd, code) = {
      let mut state = self.state();
      if state.finished {
        return;
      }
      state.finished = true;
      let files: Vec<_> = std::mem::take(&mut state.fds).into_values().collect();
      let code = if signal.is_some() {
        code
      } else {
        state.exit.unwrap_or(code)
      };
      (files, state.cwd, code)
    };
    drop(files);
    // Nothing will take the replies of the calls still in flight, and each
    // call's future holds this process, so they go now; otherwise neither
    // would ever be freed, nor the pipe ends and files the calls hold.
    let futures = {
      let mut pending = lock(&self.pending);
      pending.closed = true;
      pending.timer = None;
      pending.calls.clear()
    };
    drop(futures);
    self.world.vfs.fs(cwd).forget(cwd.node);
    lock(&self.world.processes).remove(&self.pid);
    let mut table = lock(&self.world.table);
    let waiters = table.exited(self.pid, ExitStatus { code, signal });
    drop(admission);
    drop(table);
    for waiter in waiters {
      waiter.wake();
    }
  }

  async fn locate(&self, program: &str, path: &str) -> SysResult<(Loc, String)> {
    if program.is_empty() {
      return Err(SysError::not_found("''"));
    }
    let cwd = self.base(None)?;
    if program.contains('/') {
      let loc = self.world.vfs.resolve(cwd, program, true).await?;
      return Ok((loc, program.to_owned()));
    }
    for dir in path.split(':').filter(|dir| !dir.is_empty()) {
      let candidate = format!("{}/{program}", dir.trim_end_matches('/'));
      match self.world.vfs.resolve(cwd, &candidate, true).await {
        Ok(loc) if self.world.vfs.stat(loc).await?.kind == Kind::File => {
          return Ok((loc, candidate));
        }
        Ok(_) => {}
        Err(error) if matches!(error.errno, Errno::Enoent | Errno::Enotdir) => {}
        Err(error) => return Err(error),
      }
    }
    Err(SysError::not_found(program))
  }

  async fn executable(
    &self,
    mut argv: Vec<String>,
    path: &str,
    call: Option<Slot>,
  ) -> SysResult<(Executable, Vec<String>)> {
    let mut program = argv[0].clone();
    for _ in 0..SCRIPT_DEPTH {
      let (loc, located) = self.locate(&program, path).await?;
      let metadata = self.world.vfs.stat(loc).await?;
      if metadata.kind != Kind::File || metadata.mode & 0o111 == 0 {
        return Err(SysError::denied(format!("{located}: permission denied")));
      }
      if !self.world.vfs.executable(loc) {
        return Err(SysError::denied(format!(
          "{located}: permission denied, its mount doesn't allow exec"
        )));
      }
      // The first bytes say what the file is, and so how big it may be,
      // before the rest is read: the image stays in memory until the child
      // runs, and a file that's neither Wasm nor a script isn't read at all.
      let head = self.world.vfs.fs(loc).read(loc.node, 0, HEAD).await?;
      let max = if head.starts_with(WASM_MAGIC) {
        MAX_WASM_BYTES
      } else if head.starts_with(b"#!") {
        MAX_SCRIPT_BYTES
      } else {
        return Err(SysError::new(
          Errno::Enoexec,
          format!("{located}: exec format error"),
        ));
      };
      let too_big = || {
        SysError::new(
          Errno::Efbig,
          format!("{located}: too large to exec, past the limit of {max} bytes"),
        )
      };
      if metadata.size > max as u64 {
        return Err(too_big());
      }
      // The image stays in memory until the child runs, so it takes its
      // place among what the process's calls hold.
      self.reserve(call, max.min(usize::try_from(metadata.size).unwrap_or(max)))?;
      let bytes = self
        .read_up_to(loc, metadata.size, max)
        .await
        .map_err(|error| match error.errno {
          Errno::Efbig => too_big(),
          _ => error,
        })?;
      if bytes.starts_with(WASM_MAGIC) {
        // Before anything compiles it: a guest's own module mustn't reach
        // the compiler, or its compile cache.
        if !self.world.allows_wasm(&bytes) {
          return Err(SysError::denied(format!(
            "{located}: not a Wasm program the host provided"
          )));
        }
        let executable = Executable {
          path: located,
          image: Image::Wasm(bytes),
        };
        return Ok((executable, argv));
      }
      // The file may have changed since its first bytes were read.
      if bytes.len() > MAX_SCRIPT_BYTES {
        return Err(SysError::new(
          Errno::Efbig,
          format!(
            "{located}: too large to exec, past the limit of {MAX_SCRIPT_BYTES} bytes"
          ),
        ));
      }
      let (interpreter, argument) = shebang(&bytes).ok_or_else(|| {
        SysError::new(Errno::Enoexec, format!("{located}: exec format error"))
      })?;
      let mut next = vec![interpreter.clone()];
      next.extend(argument);
      next.push(located.clone());
      next.extend(argv.drain(1..));
      argv = next;
      match self.locate(&interpreter, path).await {
        Ok(_) => program = interpreter,
        Err(error) if error.errno == Errno::Enoent => {
          let source = String::from_utf8(bytes).map_err(|_| {
            SysError::new(
              Errno::Enoexec,
              format!("{located}: the script is not UTF-8"),
            )
          })?;
          let executable = Executable {
            path: located,
            image: Image::Script {
              interpreter,
              source,
            },
          };
          return Ok((executable, argv));
        }
        Err(error) => return Err(error),
      }
    }
    Err(SysError::new(
      Errno::Eloop,
      format!("{}: too many levels of interpreters", argv[0]),
    ))
  }

  /// Refuses a spawn that would pass a limit, before the image is read, so
  /// a refused spawn costs nothing. Returns the process limit, which the
  /// table checks again when it adds the child.
  fn refuse_early(&self, spawn: &Spawn<'_>) -> SysResult<usize> {
    let limit = self.world.limits.processes;
    if lock(&self.world.table).full(limit) {
      return Err(too_many(limit));
    }
    // The child's table is built from these, so they're held to the same
    // cap as any process's table.
    if spawn.fds.len() > MAX_FDS {
      return Err(too_many_files());
    }
    Ok(limit)
  }

  pub(super) async fn spawn(self: Arc<Self>, spawn: Spawn<'_>) -> SysResult<Reply> {
    let launcher = self
      .world
      .launcher
      .clone()
      .ok_or_else(|| SysError::unsupported("spawn without a launcher"))?;
    let limit = self.refuse_early(&spawn)?;
    let (umask, environ) = {
      let state = self.state();
      (state.umask, Vec::clone(&state.environ))
    };
    let path = search_path(spawn.env, &environ);
    let mut argv = vec![spawn.program.to_owned()];
    argv.extend(spawn.args.iter().cloned());
    let (executable, argv) = self.executable(argv, &path, spawn.call).await?;
    // The child keeps its arguments and environment for as long as it
    // lives, so they're charged to the sandbox's budget for that long.
    let argv = VmBuffer::new(&self.world.budget, argv)?;
    let env = VmBuffer::new(&self.world.budget, spawn.env.to_vec())?;
    let cwd = match spawn.cwd {
      Some(dir) => self.world.vfs.directory(self.base(None)?, dir).await?,
      None => self.state().cwd,
    };

    let mut fds = BTreeMap::new();
    let mut ends = Vec::new();
    for (index, stdio) in (0..).zip(spawn.stdio) {
      let file = match stdio {
        Stdio::Inherit => self.state().fds.get(&index).cloned(),
        Stdio::Null => Some(null()),
        Stdio::Pipe => {
          let (read, write) = pipe();
          let (mine, theirs) = if index == STDIN {
            (write, read)
          } else {
            (read, write)
          };
          ends.push((index, mine));
          Some(endpoint(theirs))
        }
        Stdio::Fd(fd) => Some(self.file(*fd)?),
      };
      if let Some(file) = file {
        fds.insert(index, file);
      }
    }
    for (child, parent) in spawn.fds {
      fds.insert(*child, self.file(*parent)?);
    }
    if fds.len() > MAX_FDS {
      return Err(too_many_files());
    }

    self.world.vfs.fs(cwd).open(cwd.node).await?;
    // The parent's ends of the pipes go in its table before the child
    // launches, since afterwards it's too late to refuse.
    let mut pipes = [None; 3];
    let mut mine = Vec::new();
    for (index, end) in ends {
      match self.allocate(endpoint(end), None) {
        Ok(fd) => {
          pipes[index as usize] = Some(fd);
          mine.push(fd);
        }
        Err(error) => {
          self.close_all(&mine);
          self.world.vfs.fs(cwd).forget(cwd.node);
          return Err(error);
        }
      }
    }
    let inserted = lock(&self.world.table).insert(self.pid, limit);
    let pid = match inserted {
      Ok(pid) => pid,
      Err(error) => {
        self.close_all(&mine);
        self.world.vfs.fs(cwd).forget(cwd.node);
        return Err(error);
      }
    };
    let child = Process::owned(Arc::new(Inner {
      world: Arc::clone(&self.world),
      pid,
      state: Mutex::new(State {
        cwd,
        umask,
        args: argv,
        environ: env,
        fds,
        exit: None,
        finished: false,
      }),
      pending: Mutex::new(self.world.pending()),
      driver: Mutex::default(),
      cut: Arc::default(),
      owner: Mutex::default(),
    }));
    self.world.register(&child.inner);
    if let Err(error) = launcher.launch(executable, Launched::new(child)) {
      lock(&self.world.table).remove(pid);
      self.close_all(&mine);
      return Err(error);
    }
    Ok(Reply::Spawned { pid, pipes })
  }

  pub(super) async fn reap(&self, pid: Option<Pid>, no_hang: bool) -> SysResult<Reply> {
    let mut reaper = Reaper {
      table: &self.world.table,
      parent: self.pid,
      key: None,
    };
    let waited = poll_fn(|context| {
      lock(&self.world.table).reap(self.pid, pid, no_hang, &mut reaper.key, context)
    })
    .await?;
    Ok(Reply::Waited(waited))
  }

  pub(super) async fn poll(
    &self,
    interests: &[(Fd, Interest)],
    deadline: Option<Timestamp>,
  ) -> SysResult<Reply> {
    let targets = interests
      .iter()
      .map(|(fd, interest)| Ok((*fd, *interest, self.target(*fd)?)))
      .collect::<SysResult<Vec<_>>>()?;
    let clock = self.world.clock.function();
    // One place in a pipe's wait list for each interest in a pipe, which
    // the poll gives up when it's done or dropped.
    let mut waiters: Vec<Option<Waiter<'_>>> = targets
      .iter()
      .map(|(_, _, target)| match target {
        Target::Pipe(end) => Some(end.waiter()),
        _ => None,
      })
      .collect();
    poll_fn(|context| {
      let ready: Vec<(Fd, Interest)> = targets
        .iter()
        .zip(&mut waiters)
        .filter_map(|((fd, interest, target), waiter)| {
          let ready = match (target, waiter) {
            (Target::Pipe(end), Some(waiter)) => end.ready(*interest, waiter, context),
            _ => true,
          };
          ready.then_some((*fd, *interest))
        })
        .collect();
      if !ready.is_empty() {
        return Poll::Ready(Ok(Reply::Ready(ready)));
      }
      if let Some(deadline) = deadline {
        if let Some(clock) = self.world.clock.virtual_time() {
          clock.advance_to(deadline);
        }
        if clock(Clock::Monotonic) >= deadline {
          return Poll::Ready(Ok(Reply::Ready(ready)));
        }
      }
      Poll::Pending
    })
    .await
  }
}

/// A parent's place among the waiters for its children to exit, given up
/// when it's dropped.
struct Reaper<'a> {
  table: &'a Mutex<crate::process::Table>,
  parent: Pid,
  key: Option<u64>,
}

impl Drop for Reaper<'_> {
  fn drop(&mut self) {
    if let Some(key) = self.key {
      lock(self.table).stop_waiting(self.parent, key);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::{DEFAULT_PATH, search_path, shebang};

  fn parsed(line: &str) -> Option<(String, Option<String>)> {
    shebang(line.as_bytes())
  }

  #[allow(clippy::unnecessary_wraps, reason = "to compare with shebang's result")]
  fn pair(program: &str, argument: Option<&str>) -> Option<(String, Option<String>)> {
    Some((program.to_owned(), argument.map(str::to_owned)))
  }

  #[test]
  fn a_shebang_names_an_interpreter_and_one_argument() {
    assert_eq!(parsed("#!/bin/sh\necho"), pair("/bin/sh", None));
    assert_eq!(parsed("#!/bin/sh -e\necho"), pair("/bin/sh", Some("-e")));
    // The argument is everything after the interpreter, not one word.
    assert_eq!(
      parsed("#!/usr/bin/awk -f -v x=1\n"),
      pair("/usr/bin/awk", Some("-f -v x=1"))
    );
  }

  #[test]
  fn a_shebang_tolerates_spaces_a_carriage_return_and_a_missing_newline() {
    assert_eq!(
      parsed("#!   /bin/sh   -e   \n"),
      pair("/bin/sh", Some("-e"))
    );
    assert_eq!(parsed("#!/bin/sh\r\necho"), pair("/bin/sh", None));
    assert_eq!(parsed("#!/bin/sh -e"), pair("/bin/sh", Some("-e")));
  }

  #[test]
  fn an_empty_shebang_names_nothing() {
    for source in ["#!", "#!\n", "#!   \n", "#!\t\r\necho hi", "#! \nnode"] {
      assert_eq!(parsed(source), None, "{source:?}");
    }
  }

  #[test]
  fn text_that_is_not_a_shebang_is_refused() {
    assert_eq!(shebang(b""), None);
    assert_eq!(shebang(b"#"), None);
    assert_eq!(parsed("echo hi\n#!/bin/sh"), None);
    assert_eq!(parsed(" #!/bin/sh"), None);
    assert_eq!(shebang(b"#!/bin/\xff\n"), None);
    // Only the first line is read, so binary after it is fine.
    assert_eq!(shebang(b"#!/bin/sh\n\xff\xfe"), pair("/bin/sh", None));
  }

  #[test]
  fn env_looks_the_program_up_instead_of_being_the_interpreter() {
    assert_eq!(parsed("#!/usr/bin/env node\n"), pair("node", None));
    assert_eq!(parsed("#!/bin/env node\n"), pair("node", None));
    assert_eq!(
      parsed("#!/usr/bin/env node --no-warnings --x=1\n"),
      pair("node", Some("--no-warnings --x=1"))
    );
    // Only a program named exactly `env` gets this.
    assert_eq!(
      parsed("#!/usr/bin/environ node\n"),
      pair("/usr/bin/environ", Some("node"))
    );
  }

  #[test]
  fn env_with_no_program_is_the_interpreter() {
    assert_eq!(parsed("#!/usr/bin/env\n"), pair("/usr/bin/env", None));
    assert_eq!(parsed("#!/usr/bin/env   \n"), pair("/usr/bin/env", None));
  }

  #[test]
  fn env_split_string_is_skipped() {
    assert_eq!(parsed("#!/usr/bin/env -S node\n"), pair("node", None));
    assert_eq!(
      parsed("#!/usr/bin/env -S node --no-warnings -x\n"),
      pair("node", Some("--no-warnings -x"))
    );
    assert_eq!(
      parsed("#!/usr/bin/env --split-string   node   -x\n"),
      pair("node", Some("-x"))
    );
    // `-S` is only special as env's first word.
    assert_eq!(parsed("#!/usr/bin/env node -S\n"), pair("node", Some("-S")));
  }

  fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
      .iter()
      .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
      .collect()
  }

  #[test]
  fn the_search_path_comes_from_the_spawn_then_the_parent_then_the_default() {
    let spawn = vars(&[("HOME", "/h"), ("PATH", "/spawn")]);
    let parent = vars(&[("PATH", "/parent")]);
    assert_eq!(search_path(&spawn, &parent), "/spawn");
    assert_eq!(search_path(&vars(&[("HOME", "/h")]), &parent), "/parent");
    assert_eq!(search_path(&[], &[]), DEFAULT_PATH);
    assert_eq!(search_path(&spawn, &[]), "/spawn");
  }

  #[test]
  fn the_search_path_takes_the_first_of_repeated_names_and_matches_the_name_exactly() {
    let spawn = vars(&[("PATH", "/first"), ("PATH", "/second")]);
    assert_eq!(search_path(&spawn, &[]), "/first");
    let near = vars(&[("path", "/lower"), ("PATHS", "/plural"), ("MYPATH", "/x")]);
    assert_eq!(search_path(&near, &[]), DEFAULT_PATH);
  }

  #[test]
  fn an_empty_path_is_kept_rather_than_replaced_by_the_default() {
    assert_eq!(search_path(&vars(&[("PATH", "")]), &[]), "");
  }
}

//! Saving the root process's kernel state in a draft or checkpoint, and
//! putting it back on restore. See [`crate::kernel`] for the format.

use pocket_contracts::VmBuffer;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use pocket_abi::{Errno, Fd, Kind, OpenFlags, SysError, SysResult, TimeSet, lock};
use pocket_vfs::Attr;

use super::{Inner, OpenFile, Opened, STDERR, STDIN, STDOUT, Shared, Target};
use crate::clock::Entropy;
use crate::pipe::{self, End};
use crate::process::Table;
use crate::vfs::Loc;
use pocket_store::{
  Descriptor, FileState, KERNEL_STATE_VERSION, KernelState, NodeRef, Orphan, PipeState,
  ProcessState, RuntimeState, Side, TargetState,
};

/// Why a process's kernel state can't be saved now.
fn busy(message: impl Into<String>) -> SysError {
  SysError::new(Errno::Ebusy, message)
}

/// The kernel state being captured: ids for each open file, pipe, end and
/// orphan seen so far, by their address or location.
#[derive(Default)]
struct Capture {
  files: HashMap<usize, u64>,
  pipes: HashMap<usize, PipeState>,
  /// Each pipe end seen, by address, with its id, its pipe's address and
  /// its side.
  ends: HashMap<usize, (u64, usize, Side)>,
  orphans: HashMap<Loc, u64>,
  state: Vec<FileState>,
  orphaned: Vec<Orphan>,
}

impl Inner {
  /// The mount `loc` is on, by path.
  fn mount_path(&self, loc: Loc) -> String {
    self
      .world
      .vfs
      .mounted()
      .into_iter()
      .nth(loc.mount)
      .map(|(path, _)| path)
      .unwrap_or_default()
  }

  /// The absolute path of directory `loc`.
  async fn dir_path(&self, loc: Loc) -> SysResult<String> {
    Ok(format!("/{}", self.world.vfs.path_of(loc).await?.join("/")))
  }

  /// Which standard stream `end`'s pipe is, if it's one of the sandbox's.
  fn stdio(&self, end: &End) -> Option<Fd> {
    if !end.terminal() {
      return None;
    }
    let terminal = &self.world.terminal;
    if end.pipe_id() == terminal.stdout.pipe_id() {
      Some(STDOUT)
    } else if end.pipe_id() == terminal.stderr.pipe_id() {
      Some(STDERR)
    } else {
      Some(STDIN)
    }
  }

  /// Saves this process's kernel state: see [`KernelState`]. Refuses with
  /// `EBUSY` if something it refers to can't be named again after a
  /// restore: a pipe with an end outside this process, a working directory
  /// that was removed, or a file on a mount whose node ids don't survive a
  /// restore that was renamed or opened through a link.
  pub(super) async fn capture_kernel(&self) -> SysResult<KernelState> {
    let (cwd, umask, args, environ, exit, finished, fds) = {
      let state = self.state();
      (
        state.cwd,
        state.umask,
        Vec::clone(&state.args),
        Vec::clone(&state.environ),
        state.exit,
        state.finished,
        state.fds.clone(),
      )
    };
    self.world.vfs.checkpoint_location(cwd)?;
    let cwd = self
      .dir_path(cwd)
      .await
      .map_err(|error| busy(format!("the working directory can't be named: {error}")))?;
    let mut capture = Capture::default();
    let mut descriptors = Vec::with_capacity(fds.len());
    for (fd, file) in &fds {
      let address = Arc::as_ptr(file) as usize;
      let id = if let Some(id) = capture.files.get(&address) {
        *id
      } else {
        let id = capture.files.len() as u64;
        capture.files.insert(address, id);
        let state = self.capture_file(id, file, &mut capture).await?;
        capture.state.push(state);
        id
      };
      descriptors.push(Descriptor { fd: *fd, file: id });
    }
    self.check_pipes(&capture)?;
    let mut pipes: Vec<PipeState> = capture.pipes.into_values().collect();
    pipes.sort_by_key(|pipe| pipe.id);
    Ok(KernelState {
      version: KERNEL_STATE_VERSION,
      runtime: Some({
        let (entropy, sequence) = {
          let common = self.common();
          (common.entropy.snapshot(), common.sequence)
        };
        RuntimeState {
          entropy,
          clock: self.world.clock.snapshot(),
          table: lock(&self.world.table).snapshot(),
          sequence,
        }
      }),
      processes: vec![ProcessState {
        pid: self.pid,
        cwd,
        umask,
        args,
        environ,
        exit,
        finished,
        fds: descriptors,
      }],
      files: capture.state,
      pipes,
      orphans: capture.orphaned,
    })
  }

  pub(super) fn checkpointable(&self) -> SysResult<()> {
    self.unlocked()?;
    let (cwd, fds) = {
      let state = self.state();
      (state.cwd, state.fds.clone())
    };
    let vfs = &self.world.vfs;
    vfs.checkpoint_location(cwd)?;
    for file in fds.values() {
      let target = lock(file).target.clone();
      if let Target::Node(loc) = target {
        vfs.checkpoint_location(loc)?;
      }
    }
    Ok(())
  }

  async fn capture_file(
    &self,
    id: u64,
    file: &Shared<OpenFile>,
    capture: &mut Capture,
  ) -> SysResult<FileState> {
    let (target, offset, flags, name) = {
      let file = lock(file);
      (
        file.target.clone(),
        file.offset,
        file.flags,
        file.name.clone(),
      )
    };
    let mut host = None;
    let target = match target {
      Target::Null => TargetState::Null,
      Target::Severed => TargetState::Severed,
      Target::Pipe(end) => {
        let stdio = self.stdio(&end);
        host = stdio;
        let pipe = end.pipe_id();
        let next = capture.pipes.len() as u64;
        let pipe_id = capture
          .pipes
          .entry(pipe)
          .or_insert_with(|| {
            let (bytes, readers, writers) = end.snapshot();
            PipeState {
              id: next,
              bytes,
              readers,
              writers,
              stdio,
            }
          })
          .id;
        let side = match end.side() {
          pipe::Side::Read => Side::Read,
          pipe::Side::Write => Side::Write,
        };
        let address = Arc::as_ptr(&end) as usize;
        let next = capture.ends.len() as u64;
        let end_id = capture.ends.entry(address).or_insert((next, pipe, side)).0;
        TargetState::Pipe {
          pipe: pipe_id,
          end: end_id,
          side,
        }
      }
      Target::Node(loc) => {
        TargetState::Node(self.capture_node(loc, name, capture).await?)
      }
    };
    Ok(FileState {
      id,
      target,
      offset,
      flags,
      host,
    })
  }

  async fn capture_node(
    &self,
    loc: Loc,
    name: Option<(Loc, String)>,
    capture: &mut Capture,
  ) -> SysResult<NodeRef> {
    let vfs = &self.world.vfs;
    vfs.checkpoint_location(loc)?;
    let mount = self.mount_path(loc);
    let metadata = vfs.stat(loc).await?;
    let mut node = NodeRef {
      mount: mount.clone(),
      node: loc.node,
      path: None,
      orphan: None,
    };
    if metadata.nlink == 0 && metadata.kind == Kind::File {
      let next = capture.orphans.len() as u64;
      let id = *capture.orphans.entry(loc).or_insert(next);
      if id == next {
        // Orphans are copied into the record whole, so what they all hold
        // together is bounded, and read no further than that bound.
        let held: usize = capture
          .orphaned
          .iter()
          .map(|orphan| orphan.bytes.len())
          .sum();
        let room = self.world.limits.orphan_bytes.saturating_sub(held);
        let bytes = self
          .read_up_to(loc, metadata.size, room)
          .await
          .map_err(|error| {
            if error.errno == Errno::Efbig {
              SysError::new(
                Errno::Efbig,
                format!(
                  "open files that were deleted hold more than {} bytes, which is \
                   more than a checkpoint or draft carries; close them first",
                  self.world.limits.orphan_bytes
                ),
              )
            } else {
              error
            }
          })?;
        capture.orphaned.push(Orphan {
          id,
          mount,
          mode: metadata.mode,
          modified: metadata.modified,
          bytes,
        });
      }
      node.orphan = Some(id);
      return Ok(node);
    }
    let directory = if metadata.kind == Kind::Directory {
      Some(
        self
          .dir_path(loc)
          .await
          .map_err(|error| busy(format!("an open directory can't be named: {error}")))?,
      )
    } else {
      None
    };
    if vfs.fs(loc).stable_ids() {
      return Ok(node);
    }
    node.path = Some(if let Some(path) = directory {
      path
    } else {
      let unnamed = || {
        busy(format!(
          "an open file on {mount} was renamed or opened through a link, and that \
           mount's node ids don't survive a restore, so it can't be named again"
        ))
      };
      let (dir, name) = name.ok_or_else(unnamed)?;
      if vfs.fs(dir).lookup(dir.node, &name).await.ok() != Some(loc.node) {
        return Err(unnamed());
      }
      let dir = self.dir_path(dir).await?;
      format!("{}/{name}", dir.trim_end_matches('/'))
    });
    Ok(node)
  }

  /// Checks that every end of every pipe that isn't a standard stream is in
  /// this process's descriptor table, so the counts a restore makes are the
  /// counts there were. The host holds the other ends of the standard
  /// streams, and a restore uses the new sandbox's.
  fn check_pipes(&self, capture: &Capture) -> SysResult<()> {
    for (address, pipe) in &capture.pipes {
      if pipe.stdio.is_some() {
        continue;
      }
      let held = |wanted: Side| {
        capture
          .ends
          .values()
          .filter(|(_, owner, side)| owner == address && *side == wanted)
          .count()
      };
      let (readers, writers) = (held(Side::Read), held(Side::Write));
      if readers != pipe.readers || writers != pipe.writers {
        return Err(busy(format!(
          "a pipe has {} readers and {} writers, but process {} holds {readers} \
           and {writers}: the rest are outside it",
          pipe.readers, pipe.writers, self.pid
        )));
      }
    }
    Ok(())
  }

  /// The index of the mount at `path`.
  fn mount_index(&self, path: &str) -> SysResult<usize> {
    self
      .world
      .vfs
      .mounted()
      .iter()
      .position(|(mounted, _)| mounted == path)
      .ok_or_else(|| SysError::invalid(format!("{path} isn't mounted here")))
  }

  fn saved_table(
    &self,
    kernel: &KernelState,
    process: &ProcessState,
  ) -> SysResult<Option<Table>> {
    kernel
      .runtime
      .as_ref()
      .map(|runtime| {
        if runtime.clock.realtime.nanos >= 1_000_000_000
          || runtime.clock.monotonic.nanos >= 1_000_000_000
        {
          return Err(SysError::invalid(
            "saved clock has invalid fractional seconds",
          ));
        }
        if runtime.table.entries.len().saturating_sub(1) > self.world.limits.processes {
          return Err(SysError::again(
            "saved process table exceeds the sandbox process limit",
          ));
        }
        if runtime.clock.virtual_time && runtime.clock.realtime != runtime.clock.monotonic
        {
          return Err(SysError::invalid(
            "a virtual clock must save the same time for both clocks",
          ));
        }
        Table::restore(&runtime.table, self.pid, process.finished)
      })
      .transpose()
  }

  pub(super) fn validate_kernel<'a>(
    &self,
    kernel: &'a KernelState,
  ) -> SysResult<(&'a ProcessState, Option<Table>)> {
    if !(1..=KERNEL_STATE_VERSION).contains(&kernel.version) {
      return Err(SysError::unsupported(format!(
        "kernel state version {} (this build reads versions 1 through {KERNEL_STATE_VERSION})",
        kernel.version
      )));
    }
    if kernel.version >= 2 && kernel.runtime.is_none() {
      return Err(SysError::invalid(
        "kernel state has no shared runtime state",
      ));
    }
    let Some(process) = kernel
      .processes
      .iter()
      .find(|process| process.pid == self.pid)
    else {
      return Err(SysError::invalid("kernel state has no root process"));
    };
    if kernel.processes.len() != 1 {
      return Err(SysError::unsupported(
        "kernel state contains unsupported child engines",
      ));
    }
    if process.finished && !process.fds.is_empty() {
      return Err(SysError::invalid(
        "a finished process still holds descriptors",
      ));
    }
    Ok((process, self.saved_table(kernel, process)?))
  }

  /// Puts this process back as `kernel` saved it, in a sandbox freshly built
  /// with the files it was saved with: its descriptors and the open files
  /// and pipes behind them, files deleted while open, its working directory,
  /// umask, arguments, environment and exit status, and, from version 2, the
  /// shared random generator, clock, process table and effect sequence.
  /// Refuses a version this build doesn't know with `ENOSYS`, before it
  /// changes anything.
  pub(super) async fn restore_kernel(
    self: &Arc<Self>,
    kernel: &KernelState,
  ) -> SysResult<()> {
    let (process, table) = self.validate_kernel(kernel)?;
    let vfs = &self.world.vfs;
    let cwd = vfs.directory(vfs.root(), &process.cwd).await?;
    vfs.checkpoint_location(cwd)?;
    let mut orphans = HashMap::new();
    for orphan in &kernel.orphans {
      let index = self.mount_index(&orphan.mount)?;
      orphans.insert(orphan.id, self.recreate(index, orphan).await?);
    }
    let files = self.restore_files(kernel, &orphans).await;
    // The orphans' own opens: each open file opened them again.
    for loc in orphans.values() {
      vfs.fs(*loc).forget(loc.node);
    }
    let files = files?;

    let mut fds = BTreeMap::new();
    for descriptor in &process.fds {
      let file = files.get(&descriptor.file).ok_or_else(|| {
        SysError::invalid(format!(
          "no open file {} in the kernel state",
          descriptor.file
        ))
      })?;
      fds.insert(descriptor.fd, Arc::clone(file));
    }
    if !process.finished {
      vfs.fs(cwd).open(cwd.node).await?;
    }
    let (previous, replaced, was_finished) = {
      let mut state = self.state();
      let was_finished = state.finished;
      state.umask = process.umask;
      // What the image brought back is here already, so it's kept whatever
      // the limit.
      state.args = VmBuffer::kept(&self.world.budget, process.args.clone());
      state.environ = VmBuffer::kept(&self.world.budget, process.environ.clone());
      state.exit = process.exit;
      state.finished = process.finished;
      (
        std::mem::replace(&mut state.cwd, cwd),
        std::mem::replace(&mut state.fds, fds),
        was_finished,
      )
    };
    if !was_finished {
      vfs.fs(previous).forget(previous.node);
    }
    drop(replaced);
    if process.finished {
      lock(&self.world.processes).remove(&self.pid);
    } else {
      self.world.register(self);
    }
    if let (Some(runtime), Some(table)) = (&kernel.runtime, table) {
      self.world.clock.restore(&runtime.clock);
      lock(&self.world.table).replace(table);
      let mut common = self.common();
      common.entropy = Entropy::restore(&runtime.entropy);
      common.sequence = common.sequence.max(runtime.sequence);
    }
    Ok(())
  }

  /// The open files `kernel` saved, by id, with the pipes behind them.
  /// `orphans` are the nameless nodes [`recreate`](Self::recreate) made.
  async fn restore_files(
    &self,
    kernel: &KernelState,
    orphans: &HashMap<u64, Loc>,
  ) -> SysResult<HashMap<u64, Shared<OpenFile>>> {
    // The fresh sandbox's standard streams, which the host's context shares.
    let stdio: BTreeMap<Fd, Shared<OpenFile>> = self
      .state()
      .fds
      .iter()
      .filter(|(fd, _)| [STDIN, STDOUT, STDERR].contains(fd))
      .map(|(fd, file)| (*fd, Arc::clone(file)))
      .collect();
    let mut ends = Ends::new(kernel, &stdio)?;
    let mut files = HashMap::new();
    for state in &kernel.files {
      let file = match (state.host, &state.target) {
        (Some(fd), TargetState::Pipe { pipe, end, side }) if stdio.contains_key(&fd) => {
          // Counted as this pipe's end, so a later one makes another.
          ends.get(*pipe, *end, *side)?;
          let file = Arc::clone(&stdio[&fd]);
          {
            let mut open = lock(&file);
            open.offset = state.offset;
            open.flags = state.flags;
          }
          file
        }
        (_, TargetState::Pipe { pipe, end, side }) => {
          let end = ends.get(*pipe, *end, *side)?;
          open_file(Target::Pipe(end), state.offset, state.flags, None)
        }
        (_, TargetState::Null) => {
          open_file(Target::Null, state.offset, state.flags, None)
        }
        (_, TargetState::Severed) => {
          open_file(Target::Severed, state.offset, state.flags, None)
        }
        (_, TargetState::Node(node)) => {
          let loc = if let Some(orphan) = node.orphan {
            *orphans.get(&orphan).ok_or_else(|| {
              SysError::invalid(format!("no orphan {orphan} in the kernel state"))
            })?
          } else {
            self.find(self.mount_index(&node.mount)?, node).await?
          };
          self.world.vfs.checkpoint_location(loc)?;
          let fs = self.world.vfs.fs(loc);
          fs.open(loc.node).await?;
          open_file(
            Target::Node(loc),
            state.offset,
            state.flags,
            Some(Opened(Arc::clone(fs))),
          )
        }
      };
      files.insert(state.id, file);
    }
    Ok(files)
  }

  /// The node `node` names on mount `index`: by id on a mount whose ids
  /// survive a restore, by path otherwise.
  async fn find(&self, index: usize, node: &NodeRef) -> SysResult<Loc> {
    let vfs = &self.world.vfs;
    if let Some(path) = &node.path {
      return vfs.resolve(vfs.root(), path, false).await;
    }
    let loc = Loc {
      mount: index,
      node: node.node,
    };
    vfs.fs(loc).getattr(loc.node).await.map_err(|error| {
      SysError::new(
        error.errno,
        format!(
          "node {} on {} is gone: {}",
          node.node, node.mount, error.message
        ),
      )
    })?;
    Ok(loc)
  }

  /// Makes a nameless node with `orphan`'s contents on mount `index`, held
  /// open once until the open files that use it have opened it too.
  async fn recreate(&self, index: usize, orphan: &Orphan) -> SysResult<Loc> {
    let vfs = &self.world.vfs;
    let root = vfs
      .mounted()
      .into_iter()
      .nth(index)
      .map(|(_, fs)| fs)
      .ok_or_else(|| SysError::invalid(format!("no mount {index}")))?;
    let dir = root.root();
    vfs.checkpoint_location(Loc {
      mount: index,
      node: dir,
    })?;
    let name = format!(
      ".pocket-orphan-{}-{}",
      orphan.id,
      pocket_store::random_id()?
    );
    let node = root
      .create(dir, &name, Kind::File, orphan.mode, true)
      .await?;
    root.open(node).await?;
    let loc = Loc { mount: index, node };
    let filled = async {
      let bytes = VmBuffer::kept(&self.world.budget, orphan.bytes.clone());
      self.write_all(loc, 0, bytes).await?;
      root
        .setattr(
          node,
          Attr {
            mode: Some(orphan.mode),
            mtime: Some(TimeSet::At(orphan.modified)),
            ..Attr::default()
          },
        )
        .await
    }
    .await;
    root
      .unlink(dir, &name, pocket_abi::RemoveKind::File)
      .await?;
    filled?;
    Ok(loc)
  }
}

/// A pipe's read end and write end, either of which may be missing.
type Pair = (Option<Arc<End>>, Option<Arc<End>>);

/// The pipe ends a restore makes, one per saved end: each pipe's own ends
/// first, then [more](End::another) for a side with more than one.
struct Ends {
  templates: HashMap<u64, Pair>,
  made: HashMap<u64, Arc<End>>,
  used: HashSet<(u64, Side)>,
}

impl Ends {
  /// Makes each pipe in `kernel`, with its bytes in it. A standard stream
  /// is the fresh sandbox's own pipe, from `stdio`.
  fn new(
    kernel: &KernelState,
    stdio: &BTreeMap<Fd, Shared<OpenFile>>,
  ) -> SysResult<Self> {
    let mut templates = HashMap::new();
    for state in &kernel.pipes {
      let ends = if let Some(fd) = state.stdio {
        let end = stdio
          .get(&fd)
          .and_then(|file| match &lock(file).target {
            Target::Pipe(end) => Some(Arc::clone(end)),
            _ => None,
          })
          .ok_or_else(|| {
            SysError::invalid(format!("standard stream {fd} isn't a pipe here"))
          })?;
        end.fill(&state.bytes);
        match end.side() {
          pipe::Side::Read => (Some(end), None),
          pipe::Side::Write => (None, Some(end)),
        }
      } else {
        let (read, write) = pipe::pipe();
        write.fill(&state.bytes);
        (Some(read), Some(write))
      };
      templates.insert(state.id, ends);
    }
    Ok(Self {
      templates,
      made: HashMap::new(),
      used: HashSet::new(),
    })
  }

  /// The end saved as `end`, on `side` of pipe `pipe`.
  fn get(&mut self, pipe: u64, end: u64, side: Side) -> SysResult<Arc<End>> {
    if let Some(made) = self.made.get(&end) {
      return Ok(Arc::clone(made));
    }
    let (read, write) = self
      .templates
      .get(&pipe)
      .ok_or_else(|| SysError::invalid(format!("no pipe {pipe} in the kernel state")))?;
    let template = match side {
      Side::Read => read,
      Side::Write => write,
    }
    .as_ref()
    .ok_or_else(|| SysError::invalid(format!("pipe {pipe} has no such end here")))?;
    let made = if self.used.insert((pipe, side)) {
      Arc::clone(template)
    } else {
      template.another()
    };
    self.made.insert(end, Arc::clone(&made));
    Ok(made)
  }
}

fn open_file(
  target: Target,
  offset: u64,
  flags: OpenFlags,
  opened: Option<Opened>,
) -> Shared<OpenFile> {
  Arc::new(Mutex::new(OpenFile {
    locks: None,
    target,
    offset,
    flags,
    opened,
    name: None,
  }))
}

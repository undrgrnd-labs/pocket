use super::effects::FETCH_TOOL;
use super::{
  Builder, Common, GuestWasm, Inner, OpenFile, Pending, Process, STDERR, STDIN, STDOUT,
  Sandbox, State, Target, Terminal, World, check_out, held_calls,
};
use crate::Budget;
use crate::Host;
use crate::Network;
use crate::Policy;
use crate::clock::{ClockFn, Entropy, ManualClock, RuntimeClock};
use crate::limits::Limits;
use crate::pipe::{self, End, Retained};
use crate::process::{HOST, Launcher, Table};
use crate::vfs::{Loc, Vfs};
use pocket_abi::block_on;
use pocket_abi::{
  Clock, Fd, Library, OpenFlags, RecoveryAction, RecoveryIssue, SysError, SysResult,
  Timestamp, TransactionOutcome,
};
use pocket_contracts::VmBuffer;
use pocket_store::{Manifest, Manifests, MemoryManifests};
use pocket_vfs::{BlockingPool, Objects, Offload, Txn, WallClock};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// A new process's file creation mask.
const UMASK: u32 = 0o022;

impl Builder {
  /// Stores persistent engine images separately from transient scheduler parking.
  pub fn image_store(mut self, store: Arc<dyn Objects>) -> Self {
    self.image_store = Some(store);
    self
  }

  /// Uses `fs` as the root filesystem, mounted at `/`. The default is an
  /// empty in-memory one.
  pub fn root(mut self, fs: impl Txn + 'static) -> Self {
    self.root = Arc::new(fs);
    self
  }

  /// Mounts `fs` at `path`, which shows `fs`'s tree in place of whatever the
  /// path would otherwise name. [`build`](Self::build) fails if the path
  /// isn't absolute or has a `..`, or if something is already mounted there,
  /// the root included.
  pub fn mount(mut self, path: &str, fs: impl Txn + 'static) -> Self {
    self.mounts.push((path.to_owned(), Arc::new(fs)));
    self
  }

  /// Mounts a filesystem that other sandboxes may share, as
  /// [`mount`](Self::mount) does.
  pub fn mount_shared(mut self, path: &str, fs: Arc<dyn Txn>) -> Self {
    self.mounts.push((path.to_owned(), fs));
    self
  }

  /// Names the binding at `path` so recovery refuses a different one.
  pub fn mount_identity(mut self, path: &str, identity: impl Into<String>) -> Self {
    self
      .mount_identities
      .insert(path.to_owned(), identity.into());
    self
  }

  /// Lets processes exec files from the mount at `path`, `/` for the root.
  /// Every mount is `noexec` until it's named here: a spawn of a file on
  /// any other mount fails with `EACCES`, whatever its mode says, as does a
  /// script whose interpreter is on one. [`build`](Self::build) fails if
  /// nothing is mounted at `path`.
  pub fn exec(mut self, path: &str) -> Self {
    self.exec_mounts.insert(path.to_owned());
    self
  }

  /// Commits to `manifests`, a log that may already have generations. If it
  /// has a head, [`build`](Self::build) checks every mount out at that
  /// generation's version and brings back the root's held calls. It doesn't
  /// restore a checkpoint's engine or kernel state: see
  /// [`Sandbox::restore_process`]. The default is a new in-memory log named
  /// `default`.
  pub fn manifests(mut self, manifests: impl Manifests + 'static) -> Self {
    self.manifests = Some(Arc::new(manifests));
    self
  }

  /// Like [`manifests`](Self::manifests), with a log other owners share.
  pub fn manifests_shared(mut self, manifests: Arc<dyn Manifests>) -> Self {
    self.manifests = Some(manifests);
    self
  }

  /// Adds a policy that other sandboxes may share.
  pub fn policy_shared(mut self, policy: Arc<dyn Policy>) -> Self {
    self.policies.push(policy);
    self
  }

  /// Uses a network that other sandboxes may share.
  pub fn network_shared(mut self, network: Arc<dyn Network>) -> Self {
    self.network = Some(network);
    self
  }

  /// Uses a host that other sandboxes may share.
  pub fn host_shared(mut self, host: Arc<dyn Host>) -> Self {
    self.host = Some(host);
    self
  }

  /// Adds a policy, asked after the ones added before it: see [`Policy`].
  pub fn policy(mut self, policy: impl Policy + 'static) -> Self {
    self.policies.push(Arc::new(policy));
    self
  }

  /// Sends the processes' fetches to `network`, replacing any set before.
  pub fn network(mut self, network: impl Network + 'static) -> Self {
    self.network = Some(Arc::new(network));
    self
  }

  /// Serves the processes' tool calls with `host`, replacing any set before.
  /// Its tools are listed once, when the sandbox is built.
  pub fn host(mut self, host: impl Host + 'static) -> Self {
    self.host = Some(Arc::new(host));
    self
  }

  /// The root process's arguments, replacing any set before.
  pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
    self.args = args.into_iter().map(Into::into).collect();
    self
  }

  /// Adds an environment variable to the root process, and to the host's own
  /// context, which starts from the same environment. A variable set twice
  /// appears twice, in the order set.
  pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
    self.environ.push((name.into(), value.into()));
    self
  }

  /// The root process's working directory, `/` by default. It must be a
  /// directory when [`build`](Self::build) runs, or the build fails.
  pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
    self.cwd = cwd.into();
    self
  }

  /// Reads the time from `clock` instead of the system's, and ends any
  /// [virtual time](Self::virtual_time).
  pub fn clock(mut self, clock: ClockFn) -> Self {
    self.clock = clock;
    self.virtual_time = None;
    self
  }

  /// Makes time virtual: a clock that starts at `start` and moves only when
  /// the sandbox has to wait for it, so a sleep or a timer takes no real
  /// time. [`Process::wait`] and [`Process::delay_until`] jump it forward.
  pub fn virtual_time(mut self, start: Timestamp) -> Self {
    let clock = ManualClock::new(start);
    self.clock = clock.function();
    self.virtual_time = Some(clock);
    self
  }

  /// Makes the `Random` request deterministic: bytes come from a generator
  /// seeded with `seed`, so a run repeats. The default is system entropy.
  pub fn seed(mut self, seed: u64) -> Self {
    self.entropy = Entropy::Seeded(seed);
    self
  }

  /// Refuses every `Immediate` effect with `EACCES`, for the host and every
  /// process alike: writes to mounts that can't roll back, and tool calls and
  /// fetches that act on the world at once. Staged effects still go to the
  /// outbox, so everything a contained sandbox does can be committed or
  /// thrown away.
  pub fn contained(mut self) -> Self {
    self.contained = true;
    self
  }

  /// Sets what guests may hold on the host at once; see [`Limits`].
  pub fn limits(mut self, limits: Limits) -> Self {
    self.limits = limits;
    self
  }

  /// Lets a process exec Wasm that `wasm` is a copy of, wherever the
  /// process found it. Without this (or [`allow_guest_wasm`](Self::allow_guest_wasm)),
  /// a process can exec no Wasm at all: only images the host named here are
  /// compiled and run, never ones a process wrote itself. Scripts are
  /// unaffected, as they run on an engine the host chose.
  pub fn trust_wasm(self, wasm: &[u8]) -> Self {
    self.trust_digest(pocket_vfs::object_id(wasm))
  }

  /// As [`trust_wasm`](Self::trust_wasm), naming the image by its digest, as
  /// [`object_id`](pocket_vfs::object_id) writes it.
  pub fn trust_digest(mut self, digest: impl Into<String>) -> Self {
    if let GuestWasm::Provided(digests) = &mut self.wasm {
      Arc::make_mut(digests).insert(digest.into());
    }
    self
  }

  /// As [`trust_digest`](Self::trust_digest) for a set that other sandboxes
  /// share, so a host that builds many sandboxes keeps one copy.
  pub fn trust_digests_shared(mut self, digests: Arc<BTreeSet<String>>) -> Self {
    self.wasm = GuestWasm::Provided(digests);
    self
  }

  /// Lets a process exec any Wasm it can read with an exec bit, including
  /// an image it wrote itself, which is then compiled by the host. It still
  /// has to be a program the engine admits, but that check runs after the
  /// compile. Off by default: see [`trust_wasm`](Self::trust_wasm).
  pub fn allow_guest_wasm(mut self) -> Self {
    self.wasm = GuestWasm::Any;
    self
  }

  /// Makes `library` available to the sandbox's processes as package `name`.
  pub fn library(mut self, name: impl Into<String>, library: Library) -> Self {
    self.libraries.insert(name.into(), library);
    self
  }

  /// Starts spawned children with `launcher`. Without one, `Spawn` fails as
  /// unsupported.
  pub fn launcher(mut self, launcher: impl Launcher + 'static) -> Self {
    self.launcher = Some(Arc::new(launcher));
    self
  }

  /// Builds the sandbox. It fails if a mount can't be mounted, if the log's
  /// head can't be checked out, or if the working directory isn't a
  /// directory.
  pub fn build(mut self) -> SysResult<Sandbox> {
    let manifests = self.take_manifests();
    self.build_at(manifests, None)
  }

  fn take_manifests(&mut self) -> Arc<dyn Manifests> {
    self
      .manifests
      .take()
      .unwrap_or_else(|| Arc::new(MemoryManifests::default()))
  }

  /// Prepares an imported sandbox before publishing its first generation.
  pub fn build_imported(
    mut self,
    manifest: Manifest,
    prepare: impl FnOnce(&Sandbox) -> SysResult<()>,
  ) -> SysResult<Sandbox> {
    let manifests = self.take_manifests();
    let versions = manifest
      .mounts
      .iter()
      .filter_map(|mount| Some((mount.path.clone(), mount.version.clone()?)))
      .collect();
    manifests.staged(versions).wait()?;
    let result = (|| {
      let sandbox = self.build_at(Arc::clone(&manifests), Some(&manifest))?;
      prepare(&sandbox)?;
      let generation = manifest.generation;
      manifests.swap(None, manifest).wait()?;
      manifests.based_on(generation).wait().map_err(|error| {
        let errno = error.errno;
        TransactionOutcome::Committed {
          context: manifests.context(),
          generation,
          recovery: vec![RecoveryIssue {
            action: RecoveryAction::ProtectBase,
            error,
          }],
        }
        .into_error(errno)
      })?;
      Ok(sandbox)
    })();
    let _ = manifests.unstaged().wait();
    result
  }

  #[allow(clippy::too_many_lines)]
  fn build_at(
    self,
    manifests: Arc<dyn Manifests>,
    initial: Option<&Manifest>,
  ) -> SysResult<Sandbox> {
    let tools = self
      .host
      .as_ref()
      .map(|host| host.tools())
      .unwrap_or_default();
    let mut names = BTreeSet::new();
    for tool in &tools {
      if tool.name == FETCH_TOOL {
        return Err(SysError::invalid(format!(
          "tool name {:?} is reserved for network delivery",
          tool.name
        )));
      }
      if !names.insert(&tool.name) {
        return Err(SysError::invalid(format!(
          "duplicate tool name {:?}",
          tool.name
        )));
      }
    }
    let runtime_clock = RuntimeClock::new(self.clock, self.virtual_time);
    let realtime: WallClock = {
      let clock = runtime_clock.function();
      Arc::new(move || clock(Clock::Realtime))
    };
    // Every blocking mount of this sandbox takes its turn in the one share
    // of the threads that all sandboxes run on.
    let pool = BlockingPool::shared().limited(self.limits.blocking);
    let offload = |fs: Arc<dyn Txn>| -> Arc<dyn Txn> {
      fs.set_clock(Arc::clone(&realtime));
      if fs.blocking() {
        Arc::new(Offload::shared(fs, pool.clone()))
      } else {
        fs
      }
    };
    let mut vfs = Vfs::new(offload(self.root));
    if self.contained {
      vfs.contain();
    }
    for (path, fs) in self.mounts {
      vfs.mount(&path, offload(fs))?;
    }
    for (path, identity) in self.mount_identities {
      vfs.mount_identity(&path, identity)?;
    }
    for path in self.exec_mounts {
      vfs.allow_exec(&path)?;
    }
    let stored = if initial.is_none() {
      manifests.head().wait()?
    } else {
      None
    };
    if let Some(head) = &stored {
      manifests.based_on(head.generation).wait()?;
    }
    let head = initial.or(stored.as_ref());
    if let Some(head) = head {
      block_on(check_out(&vfs, head))?;
    }
    let recovered = if initial.is_none() && self.recover_filesystem {
      block_on(super::writeback::recover(&vfs, &*manifests, head))?
    } else {
      Vec::new()
    };
    let cwd = block_on(vfs.directory(vfs.root(), &self.cwd))?;
    vfs.fs(cwd).open(cwd.node).wait()?;

    let (terminal, fds) = terminal(self.limits.stdio_bytes);
    let top = vfs.root();
    vfs.fs(top).open(top.node).wait()?;

    let (table, pid) = Table::root();
    let budget = Budget::new("sandbox", self.limits.sandbox_bytes);
    let inner = Arc::new(Inner {
      world: Arc::new(World {
        capture: Arc::default(),
        persistence: futures_util::lock::Mutex::new(()),
        writeback: self.writeback,
        writeback_worker: Mutex::new(None),
        writeback_error: Mutex::new(None),
        dirty_bytes: std::sync::atomic::AtomicU64::new(0),
        filesystem_recovered: Mutex::new(recovered),
        vfs,
        network: self.network,
        host: self.host,
        manifests,
        image_store: self.image_store,
        policies: self.policies,
        tools,
        clock: runtime_clock,
        launcher: self.launcher,
        libraries: self.libraries,
        wasm: self.wasm,
        granted: Mutex::new(
          head
            .map(|head| head.trusted_wasm.iter().cloned().collect())
            .unwrap_or_default(),
        ),
        terminal,
        limits: self.limits,
        budget: budget.clone(),
        common: Mutex::new(Common {
          entropy: self.entropy,
          effects: Vec::new(),
          taken: 0,
          sealed: 0,
          interrupted: false,
          outbox: Vec::new(),
          sequence: 0,
          drafted: None,
          committed: BTreeMap::new(),
          unknown: Vec::new(),
        }),
        table: Mutex::new(table),
        processes: Mutex::default(),
      }),
      pid,
      state: Mutex::new(State {
        cwd,
        umask: UMASK,
        args: VmBuffer::kept(&budget, self.args),
        environ: VmBuffer::kept(&budget, self.environ),
        fds: fds.clone(),
        exit: None,
        finished: false,
      }),
      pending: Mutex::new({
        let mut pending = Pending::new(budget.child("process", self.limits.call_bytes));
        pending.hold(pid, held_calls(head));
        pending
      }),
      driver: Mutex::default(),
      cut: Arc::default(),
      owner: Mutex::default(),
    });
    inner.world.register(&inner);
    *pocket_abi::lock(&inner.world.writeback_worker) =
      super::writeback::start(&inner, self.writeback_ticks)?;
    let host = host(&inner, top, fds);
    Ok(Sandbox {
      root: Process::owned(inner),
      host: Process::owned(host),
    })
  }
}

/// The host's own context, pid 0: a process that never runs an engine, with
/// the root's environment, its own descriptors and cwd.
fn host(
  root: &Arc<Inner>,
  cwd: Loc,
  fds: BTreeMap<Fd, Arc<Mutex<OpenFile>>>,
) -> Arc<Inner> {
  Arc::new(Inner {
    world: Arc::clone(&root.world),
    pid: HOST,
    state: Mutex::new(State {
      cwd,
      umask: UMASK,
      args: VmBuffer::kept(&root.world.budget, Vec::new()),
      environ: VmBuffer::kept(&root.world.budget, Vec::clone(&root.state().environ)),
      fds,
      exit: None,
      finished: false,
    }),
    pending: Mutex::default(),
    driver: Mutex::default(),
    cut: Arc::default(),
    owner: Mutex::default(),
  })
}

fn retained(limit: usize) -> Arc<Mutex<Retained>> {
  Arc::new(Mutex::new(Retained::new(limit)))
}

/// Descriptors 0, 1 and 2 on the sandbox's terminal, which the root process
/// and the host's context share, and the host's ends of them. Each is a plain
/// kernel pipe: see [`Terminal`] for why.
fn terminal(retain: usize) -> (Terminal, BTreeMap<Fd, Arc<Mutex<OpenFile>>>) {
  let open = |end: Arc<End>, flags| {
    Arc::new(Mutex::new(OpenFile {
      locks: None,
      target: Target::Pipe(end),
      offset: 0,
      flags,
      opened: None,
      name: None,
    }))
  };
  let output = OpenFlags {
    write: true,
    append: true,
    ..OpenFlags::default()
  };
  // The sandbox has no input: the host closes stdin's write end at once.
  let (input, _) = pipe::terminal(None);
  let (stdout, out) = pipe::terminal(Some(retained(retain)));
  let (stderr, err) = pipe::terminal(Some(retained(retain)));
  let fds = BTreeMap::from([
    (STDIN, open(input, OpenFlags::read_only())),
    (STDOUT, open(out, output)),
    (STDERR, open(err, output)),
  ]);
  (Terminal { stdout, stderr }, fds)
}

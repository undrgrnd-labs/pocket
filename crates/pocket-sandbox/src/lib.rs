//! The sandbox kernel: what an engine's requests are served by.
//!
//! An engine, such as the `QuickJS` engine or a WASI program, never touches the
//! host. It sends [`Request`](pocket_abi::Request)s through the
//! [`Kernel`](pocket_abi::Kernel) trait that [`pocket_abi`] defines, and this
//! crate implements it. The layers go `pocket-abi` (the request and reply
//! types), `pocket-vfs` (the filesystem contract), [`pocket_store`] (what a
//! commit or a draft saves, and where), this crate, and then whatever drives
//! engines against a sandbox, such as the scheduler.
//!
//! A [`Sandbox`] is built with [`Builder`]. It holds:
//!
//! - **Mounts.** A [`Vfs`] of [`Txn`](pocket_vfs::Txn) filesystems at paths,
//!   with the root first. Every operation on a file goes to the mount that
//!   owns its path.
//! - **Processes.** The root process, pid 1, is the [`Process`] an engine
//!   runs against. A [`Launcher`] starts the children it spawns, and each
//!   child is another [`Process`] with its own descriptors, working
//!   directory and calls in flight, sharing the mounts and pipes. The host
//!   has a context of its own, pid 0, for [`Sandbox::request`].
//! - **Policy.** Each [`Policy`] sees every request a process submits, other
//!   than a cancellation, and can allow it, deny it or hold it until the host
//!   approves it.
//! - **Effects.** Fetches, tool calls and writes to mounts are each classed
//!   as an [`Effect`](pocket_abi::Effect). A [`Network`] serves fetches and
//!   a [`Host`] serves tool calls. A `Staged` fetch or tool call is saved in
//!   an outbox, and delivered once a commit has made it durable
//!   ([`Sandbox::deliver`]); an `Immediate` one acts at once and can't be
//!   undone, so the sandbox records it until a generation takes it in.
//!
//! # Durability
//!
//! [`Sandbox::commit`] makes the mounts' staged files, the outbox and the held
//! calls into a [`Manifest`], the next generation in the sandbox's
//! [`Manifests`] log. [`MemoryManifests`] keeps a log in memory and
//! [`DirManifests`], made by a [`DirStore`], keeps one in a directory.
//! [`Sandbox::checkpoint`] commits the same and adds the engine's image and
//! the root process's [`KernelState`], so execution can resume from it.
//! [`Sandbox::abort`] rolls the files back to the last commit.
//!
//! A [`Draft`] is a checkpoint that makes no generation: it lets an agent
//! leave memory and come back ([`Sandbox::draft`], [`Sandbox::swap_in`],
//! [`Sandbox::resume`]). A [`Keeper`] keeps its calls to the outside world
//! running while it's away.
//!
//! # Where things are
//!
//! - [`Sandbox`], [`Process`], [`Builder`] and [`Keeper`] are the kernel.
//! - [`Manifest`], [`Draft`], [`Manifests`], [`MemoryManifests`] and
//!   [`Retention`] describe and store what a commit or a draft saves. They,
//!   the store types and [`KernelState`] come from [`pocket_store`], and are
//!   here too so a host needs only this crate.
//! - [`DirStore`], [`DirManifests`] and [`Collected`] keep objects, manifest
//!   logs, drafts and leases in a host directory, and delete the objects
//!   nothing reaches any more.
//! - [`KernelState`] and the types it holds describe a process's descriptors,
//!   open files and pipes, for a draft or checkpoint.
//! - [`Vfs`] resolves paths over the mounts.
//! - [`Policy`], [`Network`], [`Host`] and [`Launcher`] are the traits a host
//!   implements; [`Cutoff`] and [`ManualClock`] are about stopping a process
//!   and telling time, and [`Limits`] bounds what guests hold on the host.

mod clock;
mod cutoff;
mod host;
mod limits;
mod pipe;
mod process;
mod sandbox;
#[cfg(feature = "testing")]
pub mod testing;
mod vfs;
mod wait;

pub use clock::ManualClock;
pub use cutoff::Cutoff;
pub use limits::Limits;
pub use pocket_contracts::{
  Budget, Caller, Calling, Charge, FetchRequest, FetchResponse, HeapSize, Host, Network,
  OutboxEntry, Policy, Verdict, VmBuffer, VmBytes, method_effect,
};
pub use pocket_store::{
  Arguments, CallRecord, ClockState, Collected, Delivery, Descriptor, Draft,
  DurableStore, EffectRecord, EntropyState, FileState, FsDraft, HeldCall,
  KERNEL_STATE_VERSION, KernelState, Log, Manifest, Manifests, MemoryManifests,
  MountReads, MountRecovery, MountVersion, NodeRef, Orphan, PipeState, ProcessEntry,
  ProcessImage, ProcessState, ProcessTableState, Promotion, Reachable, Retention,
  RuntimeState, SavedReply, Side, Stored, TargetState,
};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use pocket_store::{DirManifests, DirStore};
pub use process::{Executable, Image, Launched, Launcher, signaled};
pub use sandbox::{
  Builder, Capture, Keeper, OUTCOME_UNKNOWN, Process, ProcessDriver, Run, Sandbox,
  SandboxId, WritebackPolicy, WritebackTicks,
};
pub use vfs::Vfs;

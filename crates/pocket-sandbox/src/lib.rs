//! The sandbox kernel: what an engine's requests are served by.
//!
//! An engine, such as the `QuickJS` engine or a WASI program, never touches the
//! host. It sends [`Request`](pocket_abi::Request)s through the
//! [`Kernel`](pocket_abi::Kernel) trait that [`pocket_abi`] defines, and this
//! crate implements it. The layers go `pocket-abi` (the request and reply
//! types), `pocket-vfs` (the filesystem contract), this crate, and then
//! whatever drives engines against a sandbox, such as the scheduler.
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
//!   as an [`Effect`](pocket_abi::Effect), which the sandbox records. A [`Network`] serves fetches and a [`Host`] serves tool
//!   calls. A `Staged` fetch or tool call is saved in an outbox, and
//!   delivered once a commit has made it durable ([`Sandbox::deliver`]); an
//!   `Immediate` one acts at once and can't be undone.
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
//!   [`Retention`] describe and store what a commit or a draft saves.
//! - [`DirStore`], [`DirManifests`] and [`Collected`] keep objects, manifest
//!   logs, drafts and leases in a host directory, and delete the objects
//!   nothing reaches any more.
//! - [`KernelState`] and the types it holds describe a process's descriptors,
//!   open files and pipes, for a draft or checkpoint.
//! - [`Vfs`] resolves paths over the mounts.
//! - [`Policy`], [`Network`], [`Host`] and [`Launcher`] are the traits a host
//!   implements; [`Cutoff`] and [`ManualClock`] are about stopping a process
//!   and telling time, and [`Limits`] bounds what guests hold on the host.

mod calls;
mod clock;
mod cutoff;
// DirStore keeps a store in a directory on the host, which the browser
// doesn't have.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod disk;
mod host;
mod kernel;
mod limits;
mod manifest;
mod pipe;
mod process;
mod reach;
mod sandbox;
mod store;
#[cfg(feature = "testing")]
pub mod testing;
mod vfs;

pub use calls::CallRecord;
pub use clock::ManualClock;
pub use cutoff::Cutoff;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use disk::{DirManifests, DirStore};
pub use host::EffectRecord;
pub use kernel::{
  ClockState, Descriptor, EntropyState, FileState, KERNEL_STATE_VERSION, KernelState,
  NodeRef, Orphan, PipeState, ProcessEntry, ProcessState, ProcessTableState,
  RuntimeState, Side, TargetState,
};
pub use limits::Limits;
pub use manifest::{
  Delivery, Draft, FsDraft, HeldCall, Manifest, Manifests, MemoryManifests, MountReads,
  MountVersion, ProcessImage, Promotion, Retention, SavedReply,
};
pub use pocket_contracts::{
  Budget, Caller, Calling, Charge, FetchRequest, FetchResponse, Host, Network,
  OutboxEntry, Policy, Verdict, method_effect,
};
pub use process::{Executable, Image, Launched, Launcher, signaled};
pub use reach::{Reachable, Stored};
pub use sandbox::{
  Builder, Capture, Keeper, OUTCOME_UNKNOWN, Process, ProcessDriver, Run, Sandbox,
  SandboxId, WritebackPolicy, WritebackTicks,
};
pub use store::{Collected, DurableStore, Log};
pub use vfs::{MountRecovery, Vfs};

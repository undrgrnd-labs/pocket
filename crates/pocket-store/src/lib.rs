//! What a pocket sandbox saves, and where.
//!
//! A sandbox's commit makes a [`Manifest`]: the versions of its mounts, the
//! effects it admitted, the outbox of staged calls not yet delivered and the
//! calls held for the host's approval. Manifests go into a [`Manifests`] log,
//! one generation after another. A [`Draft`] saves the same without making a
//! generation, together with the process images, the [`CallRecord`]s of the
//! calls in flight and the root process's [`KernelState`], so an agent can
//! leave memory and come back.
//!
//! [`MemoryManifests`] keeps a log in memory. A [`DirStore`] keeps objects,
//! logs, drafts and leases in a host directory, makes a [`DirManifests`] for
//! each log, and collects the objects nothing reaches any more
//! ([`Collected`]). [`DurableStore`] and [`Log`] are what a sandbox needs of
//! a store and of a log in one; [`Reachable`] and [`Stored`] say which
//! objects a generation or a draft keeps.
//!
//! This crate only describes and keeps what's saved: the sandbox kernel, in
//! `pocket-sandbox`, decides what goes into each.

mod calls;
// DirStore keeps a store in a directory on the host, which the browser
// doesn't have.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod disk;
mod kernel;
mod manifest;
mod reach;
mod store;
#[cfg(all(
  any(test, feature = "testing"),
  not(all(target_family = "wasm", target_os = "unknown"))
))]
pub mod testing;

pub use calls::{Arguments, CallRecord, EffectRecord, Timer};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use disk::{DirManifests, DirStore};
pub use kernel::{
  ClockState, Descriptor, EntropyState, FileState, KERNEL_STATE_VERSION, KernelState,
  NodeRef, Orphan, PipeState, ProcessEntry, ProcessState, ProcessTableState,
  RuntimeState, Side, TargetState, base64,
};
pub use manifest::{
  Delivery, Draft, FsDraft, HeldCall, Manifest, Manifests, MemoryManifests, MountReads,
  MountRecovery, MountVersion, ProcessImage, Promotion, Retention, SavedReply,
  delivery_key, random_id,
};
pub use reach::{Reachable, Stored};
pub use store::{Collected, DurableStore, Log};

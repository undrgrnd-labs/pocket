//! The filesystem contract a sandbox mounts, and the filesystems that
//! implement it.
//!
//! [`FileSystem`] and [`Txn`] are what the kernel calls: a filesystem is a
//! tree of nodes, and a `Txn` adds versions, so a commit can save the tree
//! and a restore can bring it back. [`Op`] is how a call returns either now or
//! later, and [`Objects`] is the content-addressed store that durable
//! filesystems and parked engines save to.
//!
//! The backends are [`Memory`] (an in-memory tree with versions, kept in a
//! [`MemoryStore`] that can save them to an [`Objects`] store), [`BlobFs`]
//! (a filesystem over a flat key-value [`Blobs`] store, such as an object
//! bucket), [`HostDir`] (a directory on the host, reached through
//! `cap-std`) and [`Offload`], which moves a blocking filesystem's calls onto
//! a [`BlockingPool`]. The layering is pocket-abi, then this crate, then
//! pocket-sandbox, which mounts filesystems and serves the kernel's calls
//! with them.

mod blob;
mod blocking;
mod budget;
mod fs;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod host_dir;
mod locks;
mod memory;
mod objects;
pub mod pages;
mod txn;

pub use blob::{BlobFs, Blobs};
pub use blocking::{BlockingJob, BlockingPool, Offload};
pub use budget::{MemoryBudget, MemoryReservation, PersistenceLimit};
pub use fs::{Attr, FILE_READ_CHUNK, FileSystem, NodeId, Page, WallClock, span, stale};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use host_dir::HostDir;
pub use locks::{FileLock, FileLockView, MAX_FILE_LOCK_REGIONS};
pub use memory::{ADDRESSED, Memory, MemoryStore};
pub use objects::{MemoryObjects, Objects, check_id, object_id};
pub use pages::PageTable;
pub use pocket_contracts::Op;
pub use txn::{ReadSet, Staged, Txn, Version};

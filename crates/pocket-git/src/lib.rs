//! A git repository as a sandbox filesystem.
//!
//! [`GitStore`] is a bare repository on the host; [`Git`] is a working tree
//! from it that a sandbox mounts. A version is a commit, so a sandbox commit
//! is a git commit, and everything a sandbox writes is plain git that any git
//! tool can read. The repository can be local or the clone of any remote:
//! nothing here talks to a hosting service.
//!
//! ```no_run
//! use pocket_git::GitStore;
//! use pocket_sandbox::Sandbox;
//!
//! # fn main() -> pocket_abi::SysResult<()> {
//! let store = GitStore::open("/srv/repos/project.git")?;
//! let sandbox = Sandbox::builder()
//!   .mount("/repo", store.branch("refs/heads/main")?)
//!   .build()?;
//! // ... the sandbox edits /repo ...
//! sandbox.commit()?; // a git commit on top of main's tip
//! # Ok(())
//! # }
//! ```
//!
//! # What it promises
//!
//! - **Lazy loading.** A working tree reads a directory's tree object the
//!   first time something looks inside it, and a file's blob the first time
//!   it's read. Mounting a large repository and reading one file reads only
//!   the objects on that file's path.
//! - **POSIX while it runs.** Inode numbers, hard links, permission bits,
//!   timestamps, empty directories and files that outlive their names all
//!   behave as on any filesystem until a commit.
//! - **Git on commit.** Staging writes blobs for the changed files, rebuilds
//!   the trees above them and reuses every untouched tree's id, then records a
//!   commit whose parent is the version the tree started from. Git keeps less
//!   than POSIX: only the executable bit of a file's mode survives, times
//!   become the commit's time, hard links become separate entries, and empty
//!   directories are dropped.
//! - **Merging, not overwriting.** When two sandboxes commit from the same
//!   version, the second one's change is merged into the first one's with
//!   git's three-way merge ([`pocket_abi::Conflicts::Merge`]): edits to
//!   different lines of one file both land, and only overlapping edits fail,
//!   with `ESTALE` naming the paths.
//! - **Landing on a branch.** [`GitStore::land`], or the `git.land` control
//!   from inside a sandbox, merges a committed version onto a reference such
//!   as `refs/heads/main` and moves the reference only if nobody else moved it
//!   first.
//! - **Swapping out and back in.** A draft stages the tree as a commit like
//!   any other, and a swap-in restores it ([`pocket_vfs::Txn::restore`]) on
//!   top of the version the sandbox started from, with every path that
//!   differs counted as written, so the next commit's parent is still that
//!   version. Nothing here deletes objects, so the draft's commit is there
//!   until it's swapped in. Like every version a sandbox commits and nobody
//!   lands, no reference names it: only a `git gc` run on the repository by
//!   hand, with an expiry shorter than the draft's age, could prune it.
//!
//! Submodules show as empty directories and are kept as they are.

mod store;
mod tree;

pub use store::{Author, Change, GitStore};
pub use tree::{CAPS, Git};

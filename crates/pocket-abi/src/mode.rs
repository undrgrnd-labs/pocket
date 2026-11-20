//! The file modes pocket uses by name.

/// The bits `chmod` can set: permissions plus setuid, setgid and sticky.
pub const PERMS: u32 = 0o7777;
/// A file with nothing else said: read-write for its owner, read-only for
/// everyone else.
pub const FILE: u32 = 0o644;
/// An executable file, or any file anyone may execute.
pub const EXECUTABLE: u32 = 0o755;
/// A directory with nothing else said.
pub const DIR: u32 = 0o755;
/// A symlink, whose own mode nothing reads.
pub const SYMLINK: u32 = 0o777;
/// What a guest asks for when it creates a file without naming a mode, before
/// the umask takes bits away.
pub const CREATE_FILE: u32 = 0o666;
/// What a guest asks for when it creates a directory without naming a mode.
pub const CREATE_DIR: u32 = 0o777;

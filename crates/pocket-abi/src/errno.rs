use std::path::Path;

use serde::{Deserialize, Serialize};

/// The POSIX error codes a call can fail with. They serialize as their C
/// names, such as `"ENOENT"`, and [`wasi`](Errno::wasi) gives their WASI
/// preview1 numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Errno {
  Enoent,
  Eexist,
  Enotdir,
  Eisdir,
  Enotempty,
  Eloop,
  Enametoolong,
  Ebadf,
  Einval,
  Espipe,
  Epipe,
  Eacces,
  Erofs,
  Exdev,
  Ebusy,
  Estale,
  Efbig,
  Edquot,
  /// Too many open descriptors: the process is at its descriptor cap.
  Emfile,
  Etimedout,
  Econnrefused,
  Econnreset,
  Ehostunreach,
  Ecanceled,
  Echild,
  Esrch,
  Enoexec,
  /// Out of memory: a memory limit refused the allocation.
  Enomem,
  Enosys,
  Eio,
  /// Try again: a limit is reached, and the call can succeed once
  /// something finishes.
  Eagain,
}

impl Errno {
  pub fn name(self) -> &'static str {
    match self {
      Self::Enoent => "ENOENT",
      Self::Eexist => "EEXIST",
      Self::Enotdir => "ENOTDIR",
      Self::Eisdir => "EISDIR",
      Self::Enotempty => "ENOTEMPTY",
      Self::Eloop => "ELOOP",
      Self::Enametoolong => "ENAMETOOLONG",
      Self::Ebadf => "EBADF",
      Self::Einval => "EINVAL",
      Self::Espipe => "ESPIPE",
      Self::Epipe => "EPIPE",
      Self::Eacces => "EACCES",
      Self::Erofs => "EROFS",
      Self::Exdev => "EXDEV",
      Self::Ebusy => "EBUSY",
      Self::Estale => "ESTALE",
      Self::Efbig => "EFBIG",
      Self::Edquot => "EDQUOT",
      Self::Emfile => "EMFILE",
      Self::Etimedout => "ETIMEDOUT",
      Self::Econnrefused => "ECONNREFUSED",
      Self::Econnreset => "ECONNRESET",
      Self::Ehostunreach => "EHOSTUNREACH",
      Self::Ecanceled => "ECANCELED",
      Self::Echild => "ECHILD",
      Self::Esrch => "ESRCH",
      Self::Enoexec => "ENOEXEC",
      Self::Enomem => "ENOMEM",
      Self::Enosys => "ENOSYS",
      Self::Eio => "EIO",
      Self::Eagain => "EAGAIN",
    }
  }

  /// The errno's number in WASI preview1, which a WASI guest sees.
  pub const fn wasi(self) -> u16 {
    match self {
      Self::Eacces => 2,
      Self::Eagain => 6,
      Self::Ebadf => 8,
      Self::Ebusy => 10,
      Self::Ecanceled => 11,
      Self::Echild => 12,
      Self::Econnrefused => 14,
      Self::Econnreset => 15,
      Self::Edquot => 19,
      Self::Eexist => 20,
      Self::Efbig => 22,
      Self::Ehostunreach => 23,
      Self::Einval => 28,
      Self::Eio => 29,
      Self::Eisdir => 31,
      Self::Eloop => 32,
      Self::Emfile => 33,
      Self::Enametoolong => 37,
      Self::Enoent => 44,
      Self::Enoexec => 45,
      Self::Enomem => 48,
      Self::Enosys => 52,
      Self::Enotdir => 54,
      Self::Enotempty => 55,
      Self::Epipe => 64,
      Self::Erofs => 69,
      Self::Espipe => 70,
      Self::Esrch => 71,
      Self::Estale => 72,
      Self::Etimedout => 73,
      Self::Exdev => 75,
    }
  }
}

/// A call that failed: an [`Errno`] for the program to act on, and a message
/// for a person to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{}: {message}", errno.name())]
pub struct SysError {
  pub errno: Errno,
  pub message: String,
  /// Present when the failed call already advanced a transaction.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub transaction: Option<Box<crate::TransactionOutcome>>,
}

impl SysError {
  pub fn new(errno: Errno, message: impl Into<String>) -> Self {
    Self {
      errno,
      message: message.into(),
      transaction: None,
    }
  }

  pub fn unsupported(what: impl std::fmt::Display) -> Self {
    Self::new(Errno::Enosys, format!("{what} is not supported"))
  }

  pub fn not_found(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Enoent, format!("{path}: no such file or directory"))
  }

  pub fn exists(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Eexist, format!("{path}: file exists"))
  }

  pub fn not_directory(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Enotdir, format!("{path}: not a directory"))
  }

  pub fn is_directory(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Eisdir, format!("{path}: is a directory"))
  }

  pub fn not_empty(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Enotempty, format!("{path}: directory not empty"))
  }

  pub fn invalid(message: impl Into<String>) -> Self {
    Self::new(Errno::Einval, message)
  }

  pub fn bad_fd(fd: u32) -> Self {
    Self::new(Errno::Ebadf, format!("{fd}: bad file descriptor"))
  }

  pub fn read_only(path: impl std::fmt::Display) -> Self {
    Self::new(Errno::Erofs, format!("{path}: read-only file system"))
  }

  pub fn denied(message: impl Into<String>) -> Self {
    Self::new(Errno::Eacces, message)
  }

  /// A limit is reached and the call can be tried again once something
  /// finishes: `EAGAIN`.
  pub fn again(message: impl Into<String>) -> Self {
    Self::new(Errno::Eagain, message)
  }

  pub fn io(message: impl Into<String>) -> Self {
    Self::new(Errno::Eio, message)
  }

  /// The failure of a host file operation on `path`: the [`Errno`] for the
  /// error's kind, or `EIO` for a kind with no counterpart, and a message
  /// that names the path.
  pub fn from_io(path: &Path, error: &std::io::Error) -> Self {
    use std::io::ErrorKind;
    let errno = match error.kind() {
      ErrorKind::NotFound => Errno::Enoent,
      ErrorKind::AlreadyExists => Errno::Eexist,
      ErrorKind::PermissionDenied => Errno::Eacces,
      ErrorKind::NotADirectory => Errno::Enotdir,
      ErrorKind::IsADirectory => Errno::Eisdir,
      ErrorKind::DirectoryNotEmpty => Errno::Enotempty,
      ErrorKind::InvalidFilename => Errno::Enametoolong,
      ErrorKind::InvalidInput => Errno::Einval,
      ErrorKind::CrossesDevices => Errno::Exdev,
      ErrorKind::ReadOnlyFilesystem => Errno::Erofs,
      ErrorKind::FileTooLarge => Errno::Efbig,
      ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Errno::Edquot,
      ErrorKind::Unsupported => Errno::Enosys,
      _ => Errno::Eio,
    };
    Self::new(errno, format!("{}: {error}", path.display()))
  }
}

pub type SysResult<T> = Result<T, SysError>;

#[cfg(test)]
mod tests {
  use std::io::{Error, ErrorKind};

  use super::*;

  #[test]
  fn io_errors_map_to_the_errno_of_their_kind() {
    let errno = |kind| SysError::from_io(Path::new("/a"), &Error::from(kind)).errno;
    assert_eq!(errno(ErrorKind::NotFound), Errno::Enoent);
    assert_eq!(errno(ErrorKind::PermissionDenied), Errno::Eacces);
    assert_eq!(errno(ErrorKind::NotADirectory), Errno::Enotdir);
    assert_eq!(errno(ErrorKind::StorageFull), Errno::Edquot);
    assert_eq!(errno(ErrorKind::QuotaExceeded), Errno::Edquot);
    assert_eq!(errno(ErrorKind::FileTooLarge), Errno::Efbig);
    assert_eq!(errno(ErrorKind::InvalidFilename), Errno::Enametoolong);
    assert_eq!(errno(ErrorKind::Other), Errno::Eio);
  }

  #[test]
  fn an_io_error_names_its_path() {
    let error = SysError::from_io(Path::new("/a/b"), &Error::from(ErrorKind::NotFound));
    assert!(error.message.starts_with("/a/b: "), "{error}");
  }
}

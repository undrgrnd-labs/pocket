use std::path::Path;

use serde::{Deserialize, Serialize};

/// Declares [`Errno`] from one table: each code's variant, its C name and
/// its WASI preview1 number, so the three can't drift apart.
macro_rules! errnos {
  ($($(#[$doc:meta])* $variant:ident = $name:literal, $wasi:literal;)*) => {
    /// The POSIX error codes a call can fail with. They serialize as their C
    /// names, such as `"ENOENT"`, and [`wasi`](Errno::wasi) gives their WASI
    /// preview1 numbers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum Errno {
      $($(#[$doc])* #[serde(rename = $name)] $variant,)*
    }

    impl Errno {
      pub fn name(self) -> &'static str {
        match self {
          $(Self::$variant => $name,)*
        }
      }

      /// The errno's number in WASI preview1, which a WASI guest sees.
      pub const fn wasi(self) -> u16 {
        match self {
          $(Self::$variant => $wasi,)*
        }
      }
    }
  };
}

errnos! {
  Enoent = "ENOENT", 44;
  Eexist = "EEXIST", 20;
  Enotdir = "ENOTDIR", 54;
  Eisdir = "EISDIR", 31;
  Enotempty = "ENOTEMPTY", 55;
  Eloop = "ELOOP", 32;
  Enametoolong = "ENAMETOOLONG", 37;
  Ebadf = "EBADF", 8;
  Einval = "EINVAL", 28;
  Espipe = "ESPIPE", 70;
  Epipe = "EPIPE", 64;
  Eacces = "EACCES", 2;
  Erofs = "EROFS", 69;
  Exdev = "EXDEV", 75;
  Ebusy = "EBUSY", 10;
  Estale = "ESTALE", 72;
  Efbig = "EFBIG", 22;
  Edquot = "EDQUOT", 19;
  /// Too many open descriptors: the process is at its descriptor cap.
  Emfile = "EMFILE", 33;
  Etimedout = "ETIMEDOUT", 73;
  Econnrefused = "ECONNREFUSED", 14;
  Econnreset = "ECONNRESET", 15;
  Ehostunreach = "EHOSTUNREACH", 23;
  Ecanceled = "ECANCELED", 11;
  Echild = "ECHILD", 12;
  Esrch = "ESRCH", 71;
  Enoexec = "ENOEXEC", 45;
  /// Out of memory: a memory limit refused the allocation.
  Enomem = "ENOMEM", 48;
  Enosys = "ENOSYS", 52;
  Eio = "EIO", 29;
  /// Try again: a limit is reached, and the call can succeed once
  /// something finishes.
  Eagain = "EAGAIN", 6;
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

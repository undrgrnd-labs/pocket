//! The one way [`DirStore`](super::DirStore) reads and writes the JSON
//! records it keeps in files, whichever version of pocket wrote them.
//!
//! Each kind of record ([`Kind`]) has a version: a field such as `format`,
//! or, for a kind that began without one, its absence. [`read`] gives either
//! a [`Record`] this version reads, or [`Read::Newer`] for one past the
//! versions it knows. A newer version that adds something older ones must
//! not ignore raises the version. Fields it adds without raising it are ones
//! an older version may ignore when it acts on the record, but not drop when
//! it copies or rewrites it, so a [`Record`] keeps the JSON it was read from
//! beside its typed view, and every change to it is made to that JSON: what
//! this version doesn't know stays exactly as it was.
//!
//! Records older versions wrote in shapes this one no longer writes are
//! brought to the current shape by [`Kind::upgrade`], before anything else
//! reads them.

use std::path::Path;

use pocket_abi::{Errno, SysError, SysResult};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// A kind of record kept as JSON in a file.
pub(super) trait Kind: Serialize + DeserializeOwned {
  /// What the record is, for messages: "manifest".
  const WHAT: &'static str;
  /// The field that holds the record's version.
  const VERSION: &'static str = "format";
  /// The version of a record without that field, for a kind that began
  /// without one; `None` if every record must have it.
  const UNVERSIONED: Option<u64> = None;
  /// The versions this build reads, oldest first. It writes the last.
  const VERSIONS: &'static [u64];

  /// Brings `raw`, of a version this build reads, from a shape an older
  /// build wrote to the one this build writes.
  fn upgrade(_raw: &mut Map<String, Value>) {}

  /// Refuses a record that parses but can't be right.
  fn validate(&self) -> SysResult<()> {
    Ok(())
  }
}

/// What [`read`] found.
pub(super) enum Read<T> {
  /// A record this version reads.
  Current(T),
  /// A record a newer version wrote, as it was read.
  Newer(Newer),
}

/// A record whose version is past the ones this build reads.
#[derive(Debug)]
pub(super) struct Newer {
  pub(super) what: &'static str,
  pub(super) version: u64,
  pub(super) known: &'static [u64],
  pub(super) raw: Value,
}

impl Newer {
  /// The error for reading it at `path`: `EIO`, since this version can't
  /// act on it.
  pub(super) fn unsupported(&self, path: &Path) -> SysError {
    SysError::io(format!(
      "{}: {} format {} is not supported (this version reads formats {:?}; a newer version wrote it)",
      path.display(),
      self.what,
      self.version,
      self.known
    ))
  }

  /// The error for `doing` something that would change or remove it, at
  /// `path`: `ENOSYS`, since the newer version can do it and this one
  /// can't without losing what it doesn't know.
  pub(super) fn refuse(&self, path: &Path, doing: &str) -> SysError {
    SysError::unsupported(format!(
      "{}: {doing} a {} in format {}, which a newer version wrote; this version reads formats {:?}",
      path.display(),
      self.what,
      self.version,
      self.known
    ))
  }
}

impl<T> Read<T> {
  /// The record, or `EIO` if a newer version wrote it.
  pub(super) fn current(self, path: &Path) -> SysResult<T> {
    match self {
      Self::Current(record) => Ok(record),
      Self::Newer(newer) => Err(newer.unsupported(path)),
    }
  }

  /// The record, to change or remove it while `doing`, or `ENOSYS` if a
  /// newer version wrote it.
  pub(super) fn writable(self, path: &Path, doing: &str) -> SysResult<T> {
    match self {
      Self::Current(record) => Ok(record),
      Self::Newer(newer) => Err(newer.refuse(path, doing)),
    }
  }
}

/// A record this version reads: its typed view, and the JSON it was read
/// from, which is what gets written back.
#[derive(Debug, Clone)]
pub(super) struct Record<T> {
  typed: T,
  /// The JSON, or `None` while it's exactly what `typed` encodes as.
  raw: Option<Map<String, Value>>,
}

fn corrupt(what: &str, path: &Path, error: &dyn std::fmt::Display) -> SysError {
  SysError::new(
    Errno::Eio,
    format!(
      "{}: not a {what} this version reads: {error}",
      path.display()
    ),
  )
}

/// Reads the record of kind `T` in `data`, which is in `path`. Its version
/// is checked before anything else in it, so a record from another version
/// fails with a message that says so, not with whichever field first didn't
/// parse.
pub(super) fn read<T: Kind>(path: &Path, data: &[u8]) -> SysResult<Read<Record<T>>> {
  let raw: Value =
    serde_json::from_slice(data).map_err(|error| corrupt(T::WHAT, path, &error))?;
  from_value(path, raw)
}

/// [`read`] for a record already parsed as JSON, such as one inside
/// another.
pub(super) fn from_value<T: Kind>(path: &Path, raw: Value) -> SysResult<Read<Record<T>>> {
  let Value::Object(mut raw) = raw else {
    return Err(corrupt(T::WHAT, path, &"not a JSON object"));
  };
  let version = match raw.get(T::VERSION) {
    None => T::UNVERSIONED.ok_or_else(|| {
      corrupt(
        T::WHAT,
        path,
        &format_args!("missing field `{}`", T::VERSION),
      )
    })?,
    Some(version) => version.as_u64().ok_or_else(|| {
      corrupt(
        T::WHAT,
        path,
        &format_args!("`{}` is not a version", T::VERSION),
      )
    })?,
  };
  let newest = T::VERSIONS.last().copied().unwrap_or_default();
  if version > newest {
    return Ok(Read::Newer(Newer {
      what: T::WHAT,
      version,
      known: T::VERSIONS,
      raw: Value::Object(raw),
    }));
  }
  if !T::VERSIONS.contains(&version) {
    return Err(SysError::io(format!(
      "{}: {} format {version} is not supported (this version reads formats {:?})",
      path.display(),
      T::WHAT,
      T::VERSIONS
    )));
  }
  T::upgrade(&mut raw);
  let raw = Value::Object(raw);
  let typed = T::deserialize(&raw).map_err(|error| corrupt(T::WHAT, path, &error))?;
  typed.validate()?;
  let Value::Object(raw) = raw else {
    unreachable!("checked to be an object above")
  };
  let mut record = Record {
    typed,
    raw: Some(raw),
  };
  // A record that is just what its typed view encodes, as one this version
  // wrote is, is written as that, in the type's order of fields.
  if record.raw.as_ref() == Some(&record.encoded()) {
    record.raw = None;
  }
  Ok(Read::Current(record))
}

/// The record as it's written: the JSON it was read from, or, for one this
/// version made, its typed view, in that type's order of fields.
impl<T: Serialize> Serialize for Record<T> {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    match &self.raw {
      Some(raw) => raw.serialize(serializer),
      None => self.typed.serialize(serializer),
    }
  }
}

/// A value no field of this version's records takes, unless it takes any
/// JSON at all: put in place of a field, it tells one this version knows,
/// which then fails to read, from one it doesn't, which it ignores.
fn probe() -> Value {
  serde_json::json!({ "\u{0}probe": [null] })
}

/// A step into a JSON value.
#[derive(Debug, Clone)]
enum Step {
  Key(String),
  Index(usize),
}

fn at<'a>(value: &'a mut Value, path: &[Step]) -> Option<&'a mut Value> {
  path.iter().try_fold(value, |value, step| match step {
    Step::Key(key) => value.get_mut(key.as_str()),
    Step::Index(index) => value.get_mut(*index),
  })
}

impl<T: Kind> Record<T> {
  /// A new record of `typed`, as this version writes it.
  pub(super) fn new(typed: T) -> Self {
    Self { typed, raw: None }
  }

  pub(super) fn typed(&self) -> &T {
    &self.typed
  }

  pub(super) fn into_typed(self) -> T {
    self.typed
  }

  fn encoded(&self) -> Map<String, Value> {
    match serde_json::to_value(&self.typed) {
      Ok(Value::Object(map)) => map,
      _ => unreachable!("a record encodes as a JSON object"),
    }
  }

  fn raw_mut(&mut self) -> &mut Map<String, Value> {
    if self.raw.is_none() {
      self.raw = Some(self.encoded());
    }
    self.raw.as_mut().expect("just set")
  }

  /// The record's bytes, as they're written to its file.
  pub(super) fn encode(&self) -> Vec<u8> {
    serde_json::to_vec(self).expect("plain data encodes as JSON")
  }

  /// Changes the record through its typed view. Each top-level field the
  /// change touches is written again as this version encodes it; every
  /// other field, those this version doesn't know among them, stays as it
  /// was read.
  pub(super) fn update(&mut self, change: impl FnOnce(&mut T)) {
    if self.raw.is_none() {
      change(&mut self.typed);
      return;
    }
    let before = self.encoded();
    change(&mut self.typed);
    let after = self.encoded();
    let raw = self.raw.as_mut().expect("checked above");
    for key in before.keys().chain(after.keys()) {
      if before.get(key) == after.get(key) {
        continue;
      }
      match after.get(key) {
        Some(value) => raw.insert(key.clone(), value.clone()),
        None => raw.remove(key),
      };
    }
  }

  /// The items of the list in field `key`, as they were read, with whatever
  /// this version doesn't know in each.
  pub(super) fn list(&self, key: &str) -> Vec<Value> {
    match &self.raw {
      Some(raw) => match raw.get(key) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
      },
      None => match self.encoded().remove(key) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
      },
    }
  }

  /// Sets field `key` to `value`, JSON this version may only partly know,
  /// and reads the typed view again.
  pub(super) fn set(&mut self, key: &str, value: Value) -> SysResult<()> {
    self.raw_mut().insert(key.to_owned(), value);
    let raw = Value::Object(self.raw.take().expect("just set"));
    let typed = T::deserialize(&raw)
      .map_err(|error| SysError::invalid(format!("{} field `{key}`: {error}", T::WHAT)));
    let Value::Object(map) = raw else {
      unreachable!("built as an object")
    };
    self.raw = Some(map);
    self.typed = typed?;
    self.typed.validate()
  }

  /// The parts of the record this version doesn't read: every value in the
  /// JSON it was read from that its typed view doesn't encode again, such
  /// as fields a newer version added. A field this version knows and leaves
  /// out when it holds its default, such as an empty list, isn't one.
  pub(super) fn unknown(&self) -> Vec<Value> {
    let Some(raw) = &self.raw else {
      return Vec::new();
    };
    let mut encoded = self.encoded();
    // The version was read already, and a kind that began without one
    // doesn't write it.
    if let Some(version) = raw.get(T::VERSION) {
      encoded.entry(T::VERSION).or_insert_with(|| version.clone());
    }
    let raw = Value::Object(raw.clone());
    let mut unknown = Vec::new();
    let mut missing = Vec::new();
    unread(
      &raw,
      &Value::Object(encoded),
      &mut Vec::new(),
      &mut unknown,
      &mut missing,
    );
    for path in missing {
      let mut probed = raw.clone();
      let Some(slot) = at(&mut probed, &path) else {
        continue;
      };
      let original = std::mem::replace(slot, probe());
      if T::deserialize(&probed).is_ok() {
        unknown.push(original);
      }
    }
    unknown
  }
}

/// Adds to `unknown` each part of `raw` that `encoded` doesn't hold, and to
/// `missing` the path of each field of `raw` that `encoded` lacks, which is
/// unknown unless it's a field left out when it holds its default.
fn unread(
  raw: &Value,
  encoded: &Value,
  path: &mut Vec<Step>,
  unknown: &mut Vec<Value>,
  missing: &mut Vec<Vec<Step>>,
) {
  match (raw, encoded) {
    (Value::Object(raw), Value::Object(encoded)) => {
      for (key, value) in raw {
        path.push(Step::Key(key.clone()));
        match encoded.get(key) {
          Some(encoded) => unread(value, encoded, path, unknown, missing),
          None => missing.push(path.clone()),
        }
        path.pop();
      }
    }
    (Value::Array(raw), Value::Array(encoded)) if raw.len() == encoded.len() => {
      for (index, (raw, encoded)) in raw.iter().zip(encoded).enumerate() {
        path.push(Step::Index(index));
        unread(raw, encoded, path, unknown, missing);
        path.pop();
      }
    }
    (raw, encoded) if raw == encoded => {}
    (raw, _) => unknown.push(raw.clone()),
  }
}

/// Bytes an older version wrote as an array of numbers, in field `key` of
/// `object`, as the base64 text this version writes.
pub(super) fn bytes_as_base64(object: Option<&mut Value>, key: &str) {
  let Some(field) = object.and_then(|object| object.get_mut(key)) else {
    return;
  };
  let Value::Array(items) = field else {
    return;
  };
  let bytes: Option<Vec<u8>> = items
    .iter()
    .map(|item| item.as_u64().and_then(|byte| u8::try_from(byte).ok()))
    .collect();
  if let Some(bytes) = bytes {
    *field = Value::String(pocket_abi::base64::encode(&bytes));
  }
}

/// A request in a record an older version wrote, with the bytes it holds as
/// base64: a write's data and a fetch's body.
pub(super) fn upgrade_request(request: Option<&mut Value>) {
  let Some(request) = request else {
    return;
  };
  match request.get("op").and_then(Value::as_str) {
    Some("write" | "writeFile") => bytes_as_base64(Some(request), "data"),
    Some("fetch") => bytes_as_base64(request.get_mut("body"), "bytes"),
    _ => {}
  }
}

/// A call's result in a record an older version wrote, with the bytes a
/// reply holds as base64.
pub(super) fn upgrade_result(result: Option<&mut Value>) {
  let Some(reply) = result.and_then(|result| result.get_mut("Ok")) else {
    return;
  };
  match reply.get("reply").and_then(Value::as_str) {
    Some("bytes") => bytes_as_base64(Some(reply), "value"),
    Some("response") => bytes_as_base64(reply.get_mut("value"), "body"),
    _ => {}
  }
}

/// Applies `change` to each item of the list in field `key` of `raw`.
pub(super) fn each(
  raw: &mut Map<String, Value>,
  key: &str,
  mut change: impl FnMut(&mut Value),
) {
  if let Some(Value::Array(items)) = raw.get_mut(key) {
    items.iter_mut().for_each(&mut change);
  }
}

//! The host surface of the tickable engine: version 1, the only one.
//!
//! The engine imports `pocket_v1.submit`, `pocket_v1.block`,
//! `pocket_v1.interrupted` and `pocket_v1.invoke` and nothing else, and
//! exports `pocket_v1_{name}`
//! for each of the entry points listed here plus its memory. `pocket-quickjs/src/v1.rs`
//! spells these names in its link attributes; [`check`] runs on every
//! engine build, so the two can't drift.
//! A version 2 would get its own names beside these when one exists.

pub const MODULE: &str = "pocket_v1";
/// The latest supported package ABI revision.
pub const ABI: u32 = 2;

/// The modules the engine provides itself, each also importable with a
/// `node:` prefix, which nothing else may define under either name.
pub const BUILTIN_MODULES: &[&str] = &[
  "buffer",
  "child_process",
  "events",
  "fs",
  "fs/promises",
  "module",
  "path",
  "util",
];

/// Whether `name` is one of [`BUILTIN_MODULES`], with or without `node:`.
pub fn is_builtin_module(name: &str) -> bool {
  BUILTIN_MODULES.contains(&name.strip_prefix("node:").unwrap_or(name))
}

/// Starts a call and returns its reply now, or pending.
pub const SUBMIT: &str = "submit";
/// Runs a call to completion, suspending the engine if it must wait.
pub const BLOCK: &str = "block";
/// Takes nothing and returns nonzero when the host wants the running script
/// stopped. The engine polls it from `QuickJS`'s interrupt handler, every
/// few thousand operations, and ends the program as failed when it does, so
/// even a loop that never yields stops.
pub const INTERRUPTED: &str = "interrupted";
/// Calls a package's library with an [`Invocation`] and returns [`Invoked`].
pub const INVOKE: &str = "invoke";

/// What the engine sends through [`INVOKE`]: a request for the library of
/// the package named `library`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Invocation {
  /// The name of the package whose library to call.
  pub library: String,
  /// The bytes the library's `invoke` gets, in a format of its own.
  #[serde(with = "crate::buffers")]
  pub request: Vec<u8>,
}

/// What [`INVOKE`] returns when the library answered.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Invoked {
  /// The bytes the library's `invoke` returned.
  #[serde(with = "crate::buffers")]
  pub reply: Vec<u8>,
}

/// The interface a package library implements. The host instantiates a
/// library once per process.
pub mod library {
  /// Takes a length in bytes and returns a pointer to that many, or 0 if
  /// there is no room: `(i32) -> i32`.
  pub const ALLOC: &str = "pocket_lib_v1_alloc";
  /// Frees a pointer and length returned by [`ALLOC`]: `(i32, i32) -> ()`.
  pub const DEALLOC: &str = "pocket_lib_v1_dealloc";
  /// Takes ownership of the request at `(ptr, len)` and returns the reply
  /// packed with [`pack`](super::pack): `(i32, i32) -> i64`. The host frees
  /// the reply with [`DEALLOC`].
  pub const INVOKE: &str = "pocket_lib_v1_invoke";
  /// The library's linear memory. A library's memories must be 32-bit, not
  /// shared, and have 64 KiB pages.
  pub const MEMORY: &str = "memory";
  /// Reads into guest memory, returning count or negative WASI errno.
  pub const READ_INTO: &str = "read_into";
  /// Host functions available to package libraries.
  pub const IMPORTS: &[&str] = &[super::BLOCK, super::INTERRUPTED, READ_INTO];

  /// Validates the wasm module `wasm` and checks it against this interface:
  /// every import is one of [`IMPORTS`] and every export named here exists,
  /// each with the type it must have, every memory is as [`MEMORY`] says, and
  /// there is no start function, so instantiating a library runs none of
  /// its code. In the browser only the interface is checked here, and
  /// `WebAssembly.compile` validates the rest.
  ///
  /// # Errors
  ///
  /// Says what is wrong if the module is invalid or doesn't fit.
  #[cfg(feature = "library-check")]
  pub fn check(wasm: &[u8]) -> Result<(), String> {
    checking::check(wasm)
  }

  #[cfg(feature = "library-check")]
  mod checking {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    use wasmparser::Validator;
    use wasmparser::{
      Encoding, ExternalKind, FuncType, MemoryType, Parser, Payload, TypeRef, ValType,
    };

    use super::{ALLOC, DEALLOC, IMPORTS, INVOKE, MEMORY, READ_INTO};
    use crate::engine::{BLOCK, MODULE};

    const I32: ValType = ValType::I32;
    const I64: ValType = ValType::I64;

    /// The type a host function import or a library export must have.
    fn signature(name: &str) -> Option<(&'static [ValType], &'static [ValType])> {
      Some(match name {
        BLOCK => (&[I32, I32, I32, I32], &[I64]),
        READ_INTO => (&[I32, I64, I32, I32], &[I64]),
        crate::engine::INTERRUPTED => (&[], &[I32]),
        ALLOC => (&[I32], &[I32]),
        DEALLOC => (&[I32, I32], &[]),
        INVOKE => (&[I32, I32], &[I64]),
        _ => return None,
      })
    }

    fn spelled((params, results): (&[ValType], &[ValType])) -> String {
      let list = |types: &[ValType]| {
        types
          .iter()
          .map(ToString::to_string)
          .collect::<Vec<_>>()
          .join(", ")
      };
      format!("({}) -> ({})", list(params), list(results))
    }

    fn fits(ty: &FuncType, name: &str) -> Result<(), String> {
      let wanted = signature(name).expect("a name with a signature");
      if (ty.params(), ty.results()) == wanted {
        Ok(())
      } else {
        Err(format!(
          "a library's {name} must have type {}, not {}",
          spelled(wanted),
          spelled((ty.params(), ty.results()))
        ))
      }
    }

    fn memory(ty: &MemoryType) -> Result<(), String> {
      if ty.shared || ty.memory64 || ty.page_size_log2.is_some() {
        Err(
          "a library's memories must be 32-bit, not shared, with 64 KiB pages".to_owned(),
        )
      } else {
        Ok(())
      }
    }

    pub(super) fn check(wasm: &[u8]) -> Result<(), String> {
      let invalid = |error: wasmparser::BinaryReaderError| error.to_string();
      // A browser validates the whole module when it compiles it, so only
      // native hosts pay for wasmparser's validator.
      #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
      Validator::new().validate_all(wasm).map_err(invalid)?;
      let mut types = Vec::new();
      // The type of every function, imported and then defined, by index.
      let mut functions = Vec::new();
      let mut exports = Vec::new();
      for payload in Parser::new(0).parse_all(wasm) {
        match payload.map_err(invalid)? {
          Payload::Version {
            encoding: Encoding::Component,
            ..
          } => return Err("a library must be a core module, not a component".to_owned()),
          Payload::TypeSection(section) => {
            for ty in section.into_iter_err_on_gc_types() {
              types.push(ty.map_err(invalid)?);
            }
          }
          Payload::ImportSection(section) => {
            for import in section.into_imports() {
              let import = import.map_err(invalid)?;
              let name = import.name;
              if import.module != MODULE || !IMPORTS.contains(&name) {
                return Err(format!(
                  "a library imports {}.{name}, but may import only {MODULE}.{{{}}}",
                  import.module,
                  IMPORTS.join(", ")
                ));
              }
              let TypeRef::Func(index) = import.ty else {
                return Err(format!("a library's import {name} must be a function"));
              };
              let ty = types
                .get(index as usize)
                .ok_or("a type index is out of range")?;
              fits(ty, name)?;
              functions.push(index);
            }
          }
          Payload::FunctionSection(section) => {
            for index in section {
              functions.push(index.map_err(invalid)?);
            }
          }
          Payload::MemorySection(section) => {
            for ty in section {
              memory(&ty.map_err(invalid)?)?;
            }
          }
          Payload::ExportSection(section) => {
            for export in section {
              let export = export.map_err(invalid)?;
              exports.push((export.name.to_owned(), export.kind, export.index));
            }
          }
          Payload::StartSection { .. } => {
            return Err("a library may not have a start function".to_owned());
          }
          _ => {}
        }
      }

      let missing: Vec<&str> = [ALLOC, DEALLOC, INVOKE, MEMORY]
        .into_iter()
        .filter(|name| !exports.iter().any(|(export, ..)| export == name))
        .collect();
      if !missing.is_empty() {
        return Err(format!("a library must export {}", missing.join(", ")));
      }
      for (name, kind, index) in &exports {
        let name = name.as_str();
        if name == MEMORY {
          if *kind != ExternalKind::Memory {
            return Err(format!("a library's {MEMORY} export must be a memory"));
          }
        } else if [ALLOC, DEALLOC, INVOKE].contains(&name) {
          if *kind != ExternalKind::Func {
            return Err(format!("a library's {name} export must be a function"));
          }
          let ty = functions
            .get(*index as usize)
            .and_then(|ty| types.get(*ty as usize))
            .ok_or("a function index is out of range")?;
          fits(ty, name)?;
        }
      }
      Ok(())
    }
  }
}

pub const ALLOC: &str = "alloc";
pub const DEALLOC: &str = "dealloc";
pub const CONFIGURE: &str = "configure";
pub const INITIALIZE: &str = "initialize";
pub const COLLECT: &str = "collect";
pub const DEFINE_MODULE: &str = "define_module";
pub const START: &str = "start";
pub const LAUNCH: &str = "launch";
/// Runs one tick, given the completions that arrived since the last one.
pub const TICK: &str = "tick";

pub(crate) const IMPORTS: &[&str] = &[SUBMIT, BLOCK, INTERRUPTED, INVOKE];
pub(crate) const EXPORTS: &[&str] = &[
  ALLOC,
  DEALLOC,
  CONFIGURE,
  INITIALIZE,
  COLLECT,
  DEFINE_MODULE,
  START,
  LAUNCH,
  TICK,
];

/// The engine's name for the export `name`, such as `pocket_v1_tick`.
pub fn export(name: &str) -> String {
  format!("{MODULE}_{name}")
}

/// Checks that a module imports only the three host functions above and
/// exports every entry point above and its memory.
pub fn check<'a>(
  imports: impl IntoIterator<Item = (&'a str, &'a str)>,
  exports: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
  if let Some((module, name)) = imports
    .into_iter()
    .find(|&(module, name)| module != MODULE || !IMPORTS.contains(&name))
  {
    return Err(format!(
      "the engine imports {module}.{name}, but its only host surface is {MODULE}.{{{}}}",
      IMPORTS.join(", ")
    ));
  }

  let exports: Vec<&str> = exports.into_iter().collect();
  let missing: Vec<String> = EXPORTS
    .iter()
    .map(|name| export(name))
    .chain(["memory".to_owned()])
    .filter(|name| !exports.contains(&name.as_str()))
    .collect();
  if !missing.is_empty() {
    return Err(format!("the engine does not export {}", missing.join(", ")));
  }

  Ok(())
}

/// A pointer and a length in the engine's memory, as one `u64`: the pointer
/// in the high half. Every export that takes a buffer or returns one speaks
/// this, and 0 means no buffer.
pub fn pack(ptr: u32, len: u32) -> u64 {
  (u64::from(ptr) << 32) | u64::from(len)
}

/// The pointer and length in `packed`.
#[allow(
  clippy::cast_possible_truncation,
  reason = "each half of the u64 is a u32 by construction"
)]
pub fn unpack(packed: u64) -> (u32, u32) {
  ((packed >> 32) as u32, packed as u32)
}

/// What `tick` takes and what the engine's imports return: the number of
/// attached buffers, a (pointer, length) pair for each, then the header.
/// `None` if there are more buffers than fit in a `u32`.
pub fn descriptor(attached: &[(u32, u32)], header: &[u8]) -> Option<Vec<u8>> {
  let mut out = Vec::with_capacity(4 + attached.len() * 8 + header.len());
  out.extend(u32::try_from(attached.len()).ok()?.to_le_bytes());
  for (ptr, len) in attached {
    out.extend(ptr.to_le_bytes());
    out.extend(len.to_le_bytes());
  }
  out.extend_from_slice(header);
  Some(out)
}

/// The most attachments one request may carry.
pub const MAX_ATTACHMENTS: usize = 4096;

/// `len` bytes of `data` from `ptr`, if they are all there.
pub fn region(data: &[u8], ptr: u32, len: u32) -> Option<&[u8]> {
  let start = ptr as usize;
  data.get(start..start.checked_add(len as usize)?)
}

/// Decodes the request a guest left in its memory, `data`.
pub fn decode_request<T: serde::de::DeserializeOwned>(
  data: &[u8],
  header: (u32, u32),
  table: (u32, u32),
) -> Result<T, crate::SysError> {
  decode_request_with(
    data.len(),
    |ptr, len| region(data, ptr, len).map(<[u8]>::to_vec),
    header,
    table,
  )
}

/// Decodes a request from guest memory read through `read`. A header longer
/// than [`MAX_HEADER`](crate::buffers::MAX_HEADER) is refused with `EINVAL`
/// before it's read, as is one that nests too deep (see
/// [`decode_guest`](crate::buffers::decode_guest)).
pub fn decode_request_with<T: serde::de::DeserializeOwned>(
  size: usize,
  mut read: impl FnMut(u32, u32) -> Option<Vec<u8>>,
  (ptr, len): (u32, u32),
  (table, count): (u32, u32),
) -> Result<T, crate::SysError> {
  let outside = || crate::SysError::invalid("a request points outside guest memory");
  if len as usize > crate::buffers::MAX_HEADER {
    return Err(crate::SysError::invalid(crate::buffers::too_long(
      len as usize,
    )));
  }
  let header = read(ptr, len).ok_or_else(outside)?;
  if count as usize > MAX_ATTACHMENTS {
    return Err(crate::SysError::invalid(
      "a request has too many attachments",
    ));
  }
  let entries = read(table, count * 8).ok_or_else(outside)?;
  let mut total = 0_usize;
  let mut attached = Vec::with_capacity(count as usize);
  for entry in entries.as_chunks::<8>().0 {
    let word = |at: usize| {
      u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]])
    };
    let attachment = read(word(0), word(4)).ok_or_else(outside)?;
    total += attachment.len();
    if total > size {
      return Err(crate::SysError::invalid(
        "a request's attachments are too large",
      ));
    }
    attached.push(attachment);
  }
  crate::buffers::decode_guest(&header, attached)
    .map_err(|error| crate::SysError::invalid(error.to_string()))
}

/// Copies a reply into guest memory through `put`, returning it packed.
pub fn place<E>(
  header: &[u8],
  attached: &[Vec<u8>],
  mut put: impl FnMut(&[u8]) -> Result<Option<(u32, u32)>, E>,
) -> Result<Option<u64>, E> {
  let mut buffers = Vec::with_capacity(attached.len());
  for buffer in attached {
    let Some(placed) = put(buffer)? else {
      return Ok(None);
    };
    buffers.push(placed);
  }
  let Some(descriptor) = descriptor(&buffers, header) else {
    return Ok(None);
  };
  let Some((ptr, len)) = put(&descriptor)? else {
    return Ok(None);
  };
  Ok(Some(pack(ptr, len)))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Errno, Request};

  fn aliased(size: usize, count: u32, len: u32) -> Vec<u8> {
    let mut memory = vec![0_u8; size];
    for index in 0..count as usize {
      let entry = 64 + index * 8;
      memory[entry + 4..entry + 8].copy_from_slice(&len.to_le_bytes());
    }
    memory
  }

  #[test]
  fn a_request_with_too_many_attachments_is_refused() {
    let count = u32::try_from(MAX_ATTACHMENTS).expect("fits") + 1;
    let memory = aliased(1 << 20, count, 0);
    let error =
      decode_request::<Request>(&memory, (0, 0), (64, count)).expect_err("refused");
    assert_eq!(error.errno, Errno::Einval);
  }

  #[test]
  fn attachments_that_alias_the_same_memory_are_refused() {
    let memory = aliased(1 << 20, 4000, 1 << 16);
    let error =
      decode_request::<Request>(&memory, (0, 0), (64, 4000)).expect_err("refused");
    assert_eq!(error.errno, Errno::Einval);
    assert!(error.message.contains("too large"), "{error:?}");
  }

  #[test]
  fn a_table_outside_memory_is_refused_without_overflowing() {
    let memory = vec![0_u8; 1024];
    for table in [(u32::MAX, 4096), (1000, 4096), (64, u32::MAX)] {
      let error = decode_request::<Request>(&memory, (0, 0), table).expect_err("refused");
      assert_eq!(error.errno, Errno::Einval);
    }
  }

  #[test]
  fn a_request_nested_too_deep_is_refused_with_einval() {
    let depth = crate::buffers::MAX_NESTING;
    let header = format!(
      r#"{{"op":"call","name":"t","arguments":{}{}}}"#,
      "[".repeat(depth),
      "]".repeat(depth)
    );
    let len = u32::try_from(header.len()).expect("fits");
    let error = decode_request::<Request>(header.as_bytes(), (0, len), (0, 0))
      .expect_err("refused");
    assert_eq!(error.errno, Errno::Einval);
    assert!(error.message.contains("levels deep"), "{error:?}");
  }

  #[test]
  fn a_header_over_the_limit_is_refused_before_it_is_read() {
    let max = crate::buffers::MAX_HEADER;
    let path = "a".repeat(max);
    let header = format!(r#"{{"op":"stat","path":"/{path}"}}"#);
    let len = u32::try_from(header.len()).expect("fits");
    let mut asked = Vec::new();
    let error = decode_request_with::<Request>(
      header.len(),
      |ptr, len| {
        asked.push(len);
        region(header.as_bytes(), ptr, len).map(<[u8]>::to_vec)
      },
      (0, len),
      (0, 0),
    )
    .expect_err("refused");
    assert_eq!(error.errno, Errno::Einval);
    assert!(error.message.contains("over the limit"), "{error:?}");
    assert!(
      asked.iter().all(|&len| len as usize <= max),
      "the header wasn't copied out of guest memory: {asked:?}"
    );
  }

  #[test]
  fn a_region_past_the_end_of_memory_is_none() {
    let memory = [0_u8; 16];
    assert!(region(&memory, 8, 8).is_some());
    assert!(region(&memory, 8, 9).is_none());
    assert!(region(&memory, u32::MAX, u32::MAX).is_none());
  }

  fn exports() -> Vec<String> {
    EXPORTS
      .iter()
      .map(|name| export(name))
      .chain(["memory".to_owned()])
      .collect()
  }

  fn run(imports: &[(&str, &str)], exports: &[String]) -> Result<(), String> {
    check(imports.iter().copied(), exports.iter().map(String::as_str))
  }

  #[test]
  fn packs_a_pointer_and_a_length() {
    let packed = pack(0x1234_5678, 0x9ABC_DEF0);
    assert_eq!(packed, 0x1234_5678_9ABC_DEF0);
    assert_eq!(unpack(packed), (0x1234_5678, 0x9ABC_DEF0));
    assert_eq!(unpack(0), (0, 0));
  }

  #[test]
  fn describes_attached_buffers() {
    assert_eq!(
      descriptor(&[(5, 6), (7, 8)], b"hi"),
      Some(vec![
        2, 0, 0, 0, 5, 0, 0, 0, 6, 0, 0, 0, 7, 0, 0, 0, 8, 0, 0, 0, b'h', b'i'
      ])
    );
    assert_eq!(descriptor(&[], b""), Some(vec![0, 0, 0, 0]));
  }

  #[test]
  fn accepts_version_1() {
    assert_eq!(
      run(&[(MODULE, SUBMIT), (MODULE, BLOCK)], &exports()),
      Ok(())
    );
  }

  #[test]
  fn refuses_any_other_import() {
    for import in [
      ("wasi_snapshot_preview1", "fd_write"),
      ("pocket_v2", "block"),
      ("pocket_v1", "spawn"),
    ] {
      let error = run(&[(MODULE, BLOCK), import], &exports()).expect_err("import");
      assert!(
        error.contains(&format!("{}.{}", import.0, import.1)),
        "{error}"
      );
    }
  }

  #[test]
  fn refuses_missing_exports() {
    let partial: Vec<String> = exports()
      .into_iter()
      .filter(|name| name != "pocket_v1_tick" && name != "memory")
      .collect();
    let error = run(&[(MODULE, BLOCK)], &partial).expect_err("tick");
    assert!(error.contains("pocket_v1_tick, memory"), "{error}");
  }
}

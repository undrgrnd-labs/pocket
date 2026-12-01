use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use pocket_abi::{SysError, SysResult, buffers};
use pocket_vfs::{check_id, object_id};
use serde::Serialize;
use serde_json::Value;

use super::record::{self, Newer, Read, Record};
use super::{DirManifests, read_dir, read_if_there, readable, sync_dir, temporary};
use crate::manifest::{Draft, SavedReply, random_id};

/// The start of a saved reply's file, which says which version of the
/// format follows.
const MAGIC: &[u8; 8] = b"PKREPLY1";

/// The draft slot's storage formats this version reads: absent, for a draft
/// with its replies in it, or 1, for a draft whose replies are files beside
/// it.
const STORAGE_FORMATS: &[u64] = &[1];

/// The slot's file when the draft's replies are stored beside it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredDraft<D> {
  storage_format: u32,
  draft: D,
  replies: String,
}

/// What a draft slot holds.
pub(super) struct Slot {
  pub(super) draft: Record<Draft>,
  /// The directory of its replies, if they're stored beside it.
  replies: Option<String>,
  /// Whether the file around a draft whose replies are stored beside it has
  /// fields this version doesn't know.
  unknown: bool,
}

impl Slot {
  /// Fails with `ENOSYS` if writing the draft again, at `path`, while
  /// `doing`, would drop fields this version doesn't know from the file
  /// around it.
  pub(super) fn check_rewritable(&self, path: &Path, doing: &str) -> SysResult<()> {
    if self.unknown {
      return Err(SysError::unsupported(format!(
        "{}: {doing} a draft whose slot has fields this version doesn't know",
        path.display()
      )));
    }
    Ok(())
  }
}

fn decode(mut data: &[u8]) -> SysResult<SavedReply> {
  let invalid = || SysError::io("invalid saved reply frame");
  if !data.starts_with(MAGIC) {
    if data.starts_with(&MAGIC[..7])
      && data.get(7).is_some_and(|version| *version > MAGIC[7])
    {
      return Err(SysError::io(format!(
        "saved reply format {} is not supported (a newer version wrote it)",
        char::from(data[7])
      )));
    }
    return Err(invalid());
  }
  data = &data[MAGIC.len()..];
  let mut parts = Vec::new();
  while !data.is_empty() {
    let (length, rest) = data.split_at_checked(8).ok_or_else(invalid)?;
    let length = usize::try_from(u64::from_le_bytes(
      length.try_into().map_err(|_| invalid())?,
    ))
    .map_err(|_| invalid())?;
    let (bytes, rest) = rest.split_at_checked(length).ok_or_else(invalid)?;
    parts.push(bytes);
    data = rest;
  }
  let (header, buffers) = parts.split_first().ok_or_else(invalid)?;
  buffers::decode(header, buffers.iter().map(|bytes| bytes.to_vec()).collect())
    .map_err(|error| SysError::io(format!("invalid saved reply: {error}")))
}

/// Reads the draft slot file `data`, which is in `path`: a draft, or a
/// draft whose replies are stored beside it, as [`record::read`] reads a
/// record. A slot is newer than this version if its storage format or its
/// draft's format is.
pub(super) fn read_slot(path: &Path, data: &[u8]) -> SysResult<Read<Slot>> {
  let invalid = |error: &dyn std::fmt::Display| {
    SysError::io(format!("{}: invalid draft: {error}", path.display()))
  };
  let mut raw: Value = serde_json::from_slice(data).map_err(|error| invalid(&error))?;
  let Some(format) = raw.get("storageFormat") else {
    return Ok(match record::from_value::<Draft>(path, raw)? {
      Read::Current(draft) => Read::Current(Slot {
        draft,
        replies: None,
        unknown: false,
      }),
      Read::Newer(newer) => Read::Newer(newer),
    });
  };
  let format = format
    .as_u64()
    .ok_or_else(|| invalid(&"`storageFormat` is not a version"))?;
  if !STORAGE_FORMATS.contains(&format) {
    if format > STORAGE_FORMATS.last().copied().unwrap_or_default() {
      return Ok(Read::Newer(Newer {
        what: "draft storage",
        version: format,
        known: STORAGE_FORMATS,
        raw,
      }));
    }
    return Err(SysError::io(format!(
      "draft storage format {format} is not supported"
    )));
  }
  let object = raw
    .as_object_mut()
    .ok_or_else(|| invalid(&"not a JSON object"))?;
  let replies = match object.get("replies") {
    Some(Value::String(replies))
      if replies.len() == 32 && replies.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
    {
      replies.clone()
    }
    _ => return Err(SysError::io("invalid draft reply directory")),
  };
  let unknown = object
    .keys()
    .any(|key| !matches!(key.as_str(), "storageFormat" | "draft" | "replies"));
  let draft = object
    .remove("draft")
    .ok_or_else(|| invalid(&"missing field `draft`"))?;
  let draft = match record::from_value::<Draft>(path, draft)? {
    Read::Current(draft) => draft,
    Read::Newer(newer) => {
      return Ok(Read::Newer(Newer {
        raw: serde_json::from_slice(data).map_err(|error| invalid(&error))?,
        ..newer
      }));
    }
  };
  if draft.typed().cancelled || !draft.typed().replies.is_empty() {
    return Err(SysError::io("invalid saved reply draft"));
  }
  Ok(Read::Current(Slot {
    draft,
    replies: Some(replies),
    unknown,
  }))
}

/// A slot as this version writes it, checked to read back.
fn reads_back(path: &Path, data: &[u8]) -> SysResult<()> {
  read_slot(path, data)?.current(path).map(drop)
}

/// `reply`'s file. One read from a draft as `raw`, with fields this version
/// doesn't know, is written as that JSON, so it keeps them.
fn encode_reply(reply: &SavedReply, raw: Option<&Value>) -> SysResult<Vec<u8>> {
  let encoded = match raw {
    Some(raw) if serde_json::to_value(reply).ok().as_ref() != Some(raw) => {
      buffers::encode(raw)
    }
    _ => buffers::encode(reply),
  };
  let (header, buffers) =
    encoded.map_err(|error| SysError::io(format!("reply does not encode: {error}")))?;
  let mut data = Vec::new();
  data.extend_from_slice(MAGIC);
  for bytes in std::iter::once(header).chain(buffers) {
    data.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    data.extend_from_slice(&bytes);
  }
  Ok(data)
}

impl DirManifests {
  fn replies_root(&self) -> PathBuf {
    self.dir.join("draft-replies")
  }

  fn replies_path(&self, name: &str) -> PathBuf {
    self.replies_root().join(name)
  }

  /// What the slot holds, if anything.
  pub(super) fn read_slot(&self) -> SysResult<Option<Read<Slot>>> {
    let path = self.draft_path();
    read_if_there(&path)?
      .map(|data| read_slot(&path, &data))
      .transpose()
  }

  /// The slot's draft, with the replies stored beside it.
  pub(super) fn with_replies(&self, slot: Slot) -> SysResult<Draft> {
    let mut draft = slot.draft.into_typed();
    if let Some(name) = &slot.replies {
      let files = self.reply_files(name)?;
      if files.is_empty() {
        return Err(SysError::io("missing saved replies"));
      }
      for (path, digest) in files {
        let data = fs::read(&path).map_err(|error| SysError::from_io(&path, &error))?;
        if object_id(&data) != digest {
          return Err(SysError::io(format!(
            "{}: saved reply digest mismatch",
            path.display()
          )));
        }
        draft.replies.push(decode(&data)?);
      }
    }
    Ok(draft)
  }

  fn reply_files(&self, name: &str) -> SysResult<Vec<(PathBuf, String)>> {
    let dir = self.replies_path(name);
    let mut files = BTreeMap::new();
    for entry in read_dir(&dir)? {
      let filename = entry.file_name();
      let filename = filename
        .to_str()
        .ok_or_else(|| SysError::io("invalid saved reply filename"))?;
      let (index, digest) = filename
        .split_once('-')
        .ok_or_else(|| SysError::io("invalid saved reply filename"))?;
      if index.len() != 20 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(SysError::io("invalid saved reply index"));
      }
      check_id(digest).map_err(|_| SysError::io("invalid saved reply digest"))?;
      if !entry
        .file_type()
        .map_err(|error| SysError::from_io(&entry.path(), &error))?
        .is_file()
      {
        return Err(SysError::io("invalid saved reply file"));
      }
      let index: usize = index
        .parse()
        .map_err(|_| SysError::io("invalid saved reply index"))?;
      if files
        .insert(index, (entry.path(), digest.to_owned()))
        .is_some()
      {
        return Err(SysError::io("duplicate saved reply index"));
      }
    }
    files
      .into_iter()
      .enumerate()
      .map(|(expected, (index, file))| {
        if index == expected {
          Ok(file)
        } else {
          Err(SysError::io("missing saved reply"))
        }
      })
      .collect()
  }

  fn append_reply(
    &self,
    name: &str,
    index: usize,
    reply: &SavedReply,
    raw: Option<&Value>,
  ) -> SysResult<()> {
    let data = encode_reply(reply, raw)?;
    let dir = self.replies_path(name);
    let path = dir.join(format!("{index:020}-{}", object_id(&data)));
    readable(&path, &data, |_, data| decode(data))?;
    let staged = temporary(&self.store.root.join("tmp"), &data)?;
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    sync_dir(&dir)
  }

  pub(super) fn append_slot_reply(
    &self,
    slot: Slot,
    reply: &SavedReply,
  ) -> SysResult<()> {
    if let Some(name) = slot.replies {
      let index = self.reply_files(&name)?.len();
      if index == 0 {
        return Err(SysError::io("missing saved replies"));
      }
      sync_dir(&self.dir)?;
      self.append_reply(&name, index, reply, None)?;
      let _ = self.clean_replies(Some(&name));
      Ok(())
    } else {
      // The replies already in the draft keep what this version doesn't
      // know of them.
      let mut draft = slot.draft;
      let mut replies = draft.list("replies");
      replies.push(
        serde_json::to_value(reply)
          .map_err(|error| SysError::io(format!("reply does not encode: {error}")))?,
      );
      draft.set("replies", Value::Array(replies))?;
      self.write_draft(&draft)
    }
  }

  /// Puts `draft` in the slot. Its replies, if it has any, are stored beside
  /// it, each as it was read if it was.
  pub(super) fn write_draft(&self, draft: &Record<Draft>) -> SysResult<()> {
    let path = self.draft_path();
    let mut keep = None;
    let typed = draft.typed();
    let data = if typed.replies.is_empty() {
      let data = draft.encode();
      readable(&path, &data, reads_back)?;
      data
    } else {
      let name = random_id()?;
      let raw_replies = draft.list("replies");
      let mut without = draft.clone();
      without.update(|draft| draft.replies.clear());
      let data = serde_json::to_vec(&StoredDraft {
        storage_format: 1,
        draft: &without,
        replies: name.clone(),
      })
      .expect("plain data encodes as JSON");
      readable(&path, &data, reads_back)?;
      let root = self.replies_root();
      self.store.create_dir(&root)?;
      let dir = self.replies_path(&name);
      fs::create_dir(&dir).map_err(|error| SysError::from_io(&dir, &error))?;
      sync_dir(&root)?;
      for (index, reply) in typed.replies.iter().enumerate() {
        if let Err(error) = self.append_reply(&name, index, reply, raw_replies.get(index))
        {
          let _ = fs::remove_dir_all(&dir);
          return Err(error);
        }
      }
      keep = Some(name);
      data
    };
    let staged = temporary(&self.store.root.join("tmp"), &data)?;
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    // The draft is in the slot from here on, for every reader, even if it
    // may not survive a crash: see `Manifests::save_draft`.
    sync_dir(&self.dir).map_err(|error| {
      SysError::new(
        error.errno,
        format!(
          "draft {} is in the slot, but may not survive a crash: {}",
          typed.id, error.message
        ),
      )
    })?;
    let _ = self.clean_replies(keep.as_deref());
    Ok(())
  }

  pub(super) fn clean_replies(&self, keep: Option<&str>) -> SysResult<()> {
    let root = self.replies_root();
    let entries = match fs::read_dir(&root) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) => return Err(SysError::from_io(&root, &error)),
    };
    for entry in entries {
      let entry = entry.map_err(|error| SysError::from_io(&root, &error))?;
      if entry.file_name().to_str() == keep {
        continue;
      }
      let path = entry.path();
      fs::remove_dir_all(&path).map_err(|error| SysError::from_io(&path, &error))?;
    }
    sync_dir(&root)
  }
}

#[cfg(test)]
mod tests;

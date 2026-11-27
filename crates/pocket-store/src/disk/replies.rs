use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use pocket_abi::{SysError, SysResult, buffers};
use pocket_vfs::{check_id, object_id};
use serde::{Deserialize, Serialize};

use super::{DirManifests, parse_draft, read_dir, readable, sync_dir, temporary};
use crate::manifest::{Draft, SavedReply, random_id};

const MAGIC: &[u8; 8] = b"PKREPLY1";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredDraft {
  storage_format: u32,
  draft: Draft,
  replies: String,
}

pub(super) struct Slot {
  pub(super) draft: Draft,
  replies: Option<String>,
}

fn encode(reply: &SavedReply) -> SysResult<Vec<u8>> {
  let (header, buffers) = buffers::encode(reply)
    .map_err(|error| SysError::io(format!("reply does not encode: {error}")))?;
  let mut data = Vec::new();
  data.extend_from_slice(MAGIC);
  for bytes in std::iter::once(header).chain(buffers) {
    data.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    data.extend_from_slice(&bytes);
  }
  Ok(data)
}

fn decode(mut data: &[u8]) -> SysResult<SavedReply> {
  let invalid = || SysError::io("invalid saved reply frame");
  if !data.starts_with(MAGIC) {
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
/// draft whose replies are stored beside it.
fn parse_slot(path: &Path, data: &[u8]) -> SysResult<Slot> {
  #[derive(Deserialize)]
  #[serde(rename_all = "camelCase")]
  struct Version {
    storage_format: Option<u32>,
  }
  let Version { storage_format } = serde_json::from_slice(data).map_err(|error| {
    SysError::io(format!("{}: invalid draft: {error}", path.display()))
  })?;
  let slot = if let Some(format) = storage_format {
    if format != 1 {
      return Err(SysError::io(format!(
        "draft storage format {format} is not supported"
      )));
    }
    let stored: StoredDraft = serde_json::from_slice(data).map_err(|error| {
      SysError::io(format!("{}: invalid stored draft: {error}", path.display()))
    })?;
    stored.draft.validate_format()?;
    if stored.replies.len() != 32
      || !stored.replies.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
      return Err(SysError::io("invalid draft reply directory"));
    }
    if stored.draft.cancelled || !stored.draft.replies.is_empty() {
      return Err(SysError::io("invalid saved reply draft"));
    }
    Slot {
      draft: stored.draft,
      replies: Some(stored.replies),
    }
  } else {
    Slot {
      draft: parse_draft(path, data)?,
      replies: None,
    }
  };
  Ok(slot)
}

impl DirManifests {
  fn replies_root(&self) -> PathBuf {
    self.dir.join("draft-replies")
  }

  fn replies_path(&self, name: &str) -> PathBuf {
    self.replies_root().join(name)
  }

  pub(super) fn read_slot(&self) -> SysResult<Option<Slot>> {
    let path = self.draft_path();
    let data = match fs::read(&path) {
      Ok(data) => data,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(SysError::from_io(&path, &error)),
    };
    parse_slot(&path, &data).map(Some)
  }

  pub(super) fn read_replies(&self, slot: &mut Slot) -> SysResult<()> {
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
        slot.draft.replies.push(decode(&data)?);
      }
    }
    Ok(())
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

  fn append_reply(&self, name: &str, index: usize, reply: &SavedReply) -> SysResult<()> {
    let data = encode(reply)?;
    let dir = self.replies_path(name);
    let path = dir.join(format!("{index:020}-{}", object_id(&data)));
    readable(&path, &data, |_, data| decode(data))?;
    let staged = temporary(&self.store.root.join("tmp"), &data)?;
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    sync_dir(&dir)
  }

  pub(super) fn append_slot_reply(&self, slot: Slot, reply: SavedReply) -> SysResult<()> {
    if let Some(name) = slot.replies {
      let index = self.reply_files(&name)?.len();
      if index == 0 {
        return Err(SysError::io("missing saved replies"));
      }
      sync_dir(&self.dir)?;
      self.append_reply(&name, index, &reply)?;
      let _ = self.clean_replies(Some(&name));
      Ok(())
    } else {
      let mut draft = slot.draft;
      draft.replies.push(reply);
      self.write_draft(&draft)
    }
  }

  pub(super) fn write_draft(&self, draft: &Draft) -> SysResult<()> {
    let path = self.draft_path();
    let mut keep = None;
    let data = if draft.replies.is_empty() {
      let data = serde_json::to_vec_pretty(draft).expect("plain data encodes as JSON");
      readable(&path, &data, parse_slot)?;
      data
    } else {
      let name = random_id()?;
      let mut stored = StoredDraft {
        storage_format: 1,
        draft: draft.clone(),
        replies: name.clone(),
      };
      stored.draft.replies.clear();
      let data = serde_json::to_vec(&stored).expect("plain data encodes as JSON");
      readable(&path, &data, parse_slot)?;
      let root = self.replies_root();
      self.store.create_dir(&root)?;
      let dir = self.replies_path(&name);
      fs::create_dir(&dir).map_err(|error| SysError::from_io(&dir, &error))?;
      sync_dir(&root)?;
      for (index, reply) in draft.replies.iter().enumerate() {
        if let Err(error) = self.append_reply(&name, index, reply) {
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
          draft.id, error.message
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

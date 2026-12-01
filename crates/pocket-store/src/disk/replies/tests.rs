use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pocket_abi::{Errno, SysError};

use super::{decode, encode_reply};
use crate::disk::read_dir;
use crate::disk::record::{self, Record};
use crate::disk::tests::effect_draft;
use crate::{DirManifests, DirStore, Draft, Manifests, SavedReply};

fn reply_draft(log: &DirManifests) -> Draft {
  let mut draft = effect_draft(log);
  draft.outbox.clear();
  draft.effects.clear();
  log.save_draft(draft.clone()).wait().unwrap();
  draft
}

fn saved_bytes(call: u64, bytes: usize) -> SavedReply {
  SavedReply {
    pid: 1,
    call,
    result: Ok(pocket_abi::Reply::Bytes(vec![255; bytes])),
  }
}

fn stored_bytes(path: &Path) -> u64 {
  fs::read_dir(path)
    .unwrap()
    .map(|entry| {
      let entry = entry.unwrap();
      if entry.file_type().unwrap().is_dir() {
        stored_bytes(&entry.path())
      } else {
        entry.metadata().unwrap().len()
      }
    })
    .sum()
}

#[test]
fn saved_binary_reply_storage_stays_close_to_payload_size() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  let before = stored_bytes(&log.dir);
  let reply = saved_bytes(1, 65_536);
  assert!(log.save_reply(&draft.id, reply.clone()).wait().unwrap());
  let added = stored_bytes(&log.dir) - before;
  assert!(added <= 65_536 + 4096, "reply added {added} bytes");
  assert_eq!(log.draft().wait().unwrap().unwrap().replies, vec![reply]);
}

#[test]
fn saving_another_reply_does_not_rewrite_the_draft() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 65_536))
      .wait()
      .unwrap()
  );
  let first = fs::read(log.draft_path()).unwrap();
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(2, 65_536))
      .wait()
      .unwrap()
  );
  let second = fs::read(log.draft_path()).unwrap();
  assert!(first == second, "saving a reply rewrote the draft");
  assert_eq!(log.draft().wait().unwrap().unwrap().replies.len(), 2);
}

fn reply_directory(log: &DirManifests) -> PathBuf {
  let stored: serde_json::Value =
    serde_json::from_slice(&fs::read(log.draft_path()).unwrap()).unwrap();
  log
    .dir
    .join("draft-replies")
    .join(stored["replies"].as_str().unwrap())
}

#[test]
fn legacy_replies_migrate_and_round_trip_in_order() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let mut draft = reply_draft(&log);
  draft.replies = vec![
    saved_bytes(1, 256),
    SavedReply {
      pid: 1,
      call: 2,
      result: Err(SysError::invalid("saved error")),
    },
  ];
  fs::write(log.draft_path(), serde_json::to_vec_pretty(&draft).unwrap()).unwrap();
  assert_eq!(log.draft().wait().unwrap(), Some(draft.clone()));
  let reply = SavedReply {
    pid: 1,
    call: 3,
    result: Ok(pocket_abi::Reply::Response {
      status: 200,
      headers: vec![("content-type".into(), "application/octet-stream".into())],
      body: (0..=255).collect(),
    }),
  };
  assert!(log.save_reply(&draft.id, reply.clone()).wait().unwrap());
  draft.replies.push(reply.clone());
  assert!(log.save_reply(&draft.id, reply.clone()).wait().unwrap());
  draft.replies.push(reply);
  let reopened = DirStore::open(dir.path()).unwrap();
  let restored = reopened.manifests("replies").unwrap();
  assert_eq!(restored.draft().wait().unwrap(), Some(draft.clone()));
  assert_eq!(restored.take_draft(&draft.id).wait().unwrap(), Some(draft));
  assert_eq!(restored.draft().wait().unwrap(), None);
  assert!(read_dir(&log.dir.join("draft-replies")).unwrap().is_empty());
}

#[test]
fn failed_reply_migration_preserves_legacy_data_and_retry_cleans_staging() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  let original = fs::read(log.draft_path()).unwrap();
  let tmp = store.root.join("tmp");
  crate::testing::fail(&tmp);
  let failed = log.save_reply(&draft.id, saved_bytes(1, 100)).wait();
  crate::testing::heal(&tmp);
  assert_eq!(failed.unwrap_err().errno, Errno::Eio);
  assert_eq!(fs::read(log.draft_path()).unwrap(), original);
  assert_eq!(log.draft().wait().unwrap(), Some(draft.clone()));
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  assert_eq!(read_dir(&log.dir.join("draft-replies")).unwrap().len(), 1);
  assert_eq!(
    log.draft().wait().unwrap().unwrap().replies,
    vec![saved_bytes(1, 100)]
  );
}

#[test]
fn failed_append_preserves_acknowledged_replies() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let tmp = store.root.join("tmp");
  crate::testing::fail(&tmp);
  let failed = log.save_reply(&draft.id, saved_bytes(2, 200)).wait();
  crate::testing::heal(&tmp);
  assert_eq!(failed.unwrap_err().errno, Errno::Eio);
  assert_eq!(
    log.draft().wait().unwrap().unwrap().replies,
    vec![saved_bytes(1, 100)]
  );
  let replies = reply_directory(&log);
  crate::testing::fail(&replies);
  let failed = log.save_reply(&draft.id, saved_bytes(2, 200)).wait();
  crate::testing::heal(&replies);
  assert_eq!(failed.unwrap_err().errno, Errno::Eio);
  let reopened = DirStore::open(dir.path()).unwrap();
  assert_eq!(
    reopened
      .manifests("replies")
      .unwrap()
      .draft()
      .wait()
      .unwrap()
      .unwrap()
      .replies,
    vec![saved_bytes(1, 100), saved_bytes(2, 200)]
  );
}

#[test]
fn corrupt_reply_blocks_restore_and_take_and_changes_nothing() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let path = read_dir(&reply_directory(&log)).unwrap()[0].path();
  let original = fs::read(&path).unwrap();
  let mut corrupt = original.clone();
  *corrupt.last_mut().unwrap() ^= 1;
  for data in [corrupt, original[..original.len() - 1].to_vec()] {
    fs::write(&path, &data).unwrap();
    assert_eq!(log.draft().wait().unwrap_err().errno, Errno::Eio);
    assert_eq!(
      log.take_draft(&draft.id).wait().unwrap_err().errno,
      Errno::Eio
    );
    // Replies name no objects, so a collection doesn't read them.
    store.collect().unwrap();
    assert_eq!(fs::read(&path).unwrap(), data);
    assert!(log.draft_path().exists());
  }
  fs::write(&path, original).unwrap();
  assert_eq!(
    log.draft().wait().unwrap().unwrap().replies,
    vec![saved_bytes(1, 100)]
  );
}

#[test]
fn replacement_and_cancellation_do_not_reuse_old_reply_directories() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let mut draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let old = reply_directory(&log);
  draft.replies.push(saved_bytes(2, 200));
  log.save_draft(draft.clone()).wait().unwrap();
  assert_ne!(reply_directory(&log), old);
  assert!(!old.exists());
  assert_eq!(log.draft().wait().unwrap(), Some(draft.clone()));
  assert!(log.cancel_draft(&draft.id).wait().unwrap());
  assert!(read_dir(&log.dir.join("draft-replies")).unwrap().is_empty());
  assert!(
    !log
      .save_reply(&draft.id, saved_bytes(3, 300))
      .wait()
      .unwrap()
  );
  draft.replies.clear();
  log.save_draft(draft.clone()).wait().unwrap();
  assert_eq!(log.draft().wait().unwrap(), Some(draft));
}

#[test]
fn draft_read_waits_for_reply_directory_replacement() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let mut draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let slot = log.lock_slot().unwrap();
  let (started, ready) = std::sync::mpsc::channel();
  let (send, receive) = std::sync::mpsc::channel();
  let reader = log.clone();
  let thread = std::thread::spawn(move || {
    started.send(()).unwrap();
    send.send(reader.draft().wait()).unwrap();
  });
  ready.recv().unwrap();
  assert_eq!(
    receive.recv_timeout(Duration::from_millis(50)),
    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
  );
  draft.replies.push(saved_bytes(2, 200));
  log.write_draft(&Record::new(draft.clone())).unwrap();
  drop(slot);
  assert_eq!(
    receive
      .recv_timeout(Duration::from_secs(5))
      .unwrap()
      .unwrap(),
    Some(draft)
  );
  thread.join().unwrap();
}

#[test]
fn concurrent_reply_writers_keep_every_reply() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  let writers: Vec<_> = (0..16)
    .map(|call| {
      let log = log.clone();
      let id = draft.id.clone();
      std::thread::spawn(move || {
        log.save_reply(&id, saved_bytes(call, 100)).wait().unwrap()
      })
    })
    .collect();
  for writer in writers {
    assert!(writer.join().unwrap());
  }
  let replies = log.draft().wait().unwrap().unwrap().replies;
  assert_eq!(replies.len(), 16);
  assert_eq!(
    replies
      .into_iter()
      .map(|reply| reply.call)
      .collect::<BTreeSet<_>>(),
    (0..16).collect()
  );
}

#[test]
fn obsolete_reply_cleanup_failure_does_not_fail_a_committed_take_or_replacement() {
  for take in [true, false] {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("replies").unwrap();
    let draft = reply_draft(&log);
    assert!(
      log
        .save_reply(&draft.id, saved_bytes(1, 100))
        .wait()
        .unwrap()
    );
    let restored = log.draft().wait().unwrap().unwrap();
    let root = log.dir.join("draft-replies");
    crate::testing::fail(&root);
    let result = if take {
      log
        .take_draft(&draft.id)
        .wait()
        .map(|actual| assert_eq!(actual, Some(restored)))
    } else {
      log.save_draft(draft.clone()).wait()
    };
    crate::testing::heal(&root);
    result.unwrap();
    assert_eq!(log.draft().wait().unwrap(), (!take).then_some(draft));
  }
}

#[test]
fn unconfirmed_replacement_keeps_old_replies_until_a_successful_retry() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let old = reply_directory(&log);
  crate::testing::fail(&log.dir);
  let result = log.save_draft(draft.clone()).wait();
  crate::testing::heal(&log.dir);
  assert_eq!(result.unwrap_err().errno, Errno::Eio);
  assert!(old.exists());
  log.save_draft(draft).wait().unwrap();
  assert!(!old.exists());
}

#[test]
fn new_reply_storage_fails_closed_for_old_readers_and_unknown_versions() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("replies").unwrap();
  let draft = reply_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  let data = fs::read(log.draft_path()).unwrap();
  // A version that predates stored replies reads the slot as a draft.
  assert!(record::read::<Draft>(&log.draft_path(), &data).is_err());
  fs::write(log.draft_path(), br#"{"storageFormat":2}"#).unwrap();
  assert!(
    log
      .draft()
      .wait()
      .unwrap_err()
      .message
      .contains("storage format 2")
  );
}

#[test]
fn cancellation_keeps_effect_history_and_releases_saved_replies() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("cancel-replies").unwrap();
  let draft = effect_draft(&log);
  assert!(
    log
      .save_reply(&draft.id, saved_bytes(1, 100))
      .wait()
      .unwrap()
  );
  assert!(log.cancel_draft(&draft.id).wait().unwrap());
  let cancelled = log.draft().wait().unwrap().unwrap();
  assert!(cancelled.cancelled);
  assert_eq!(cancelled.effects, draft.effects);
  assert_eq!(cancelled.replies, [] as [SavedReply; 0]);
  assert!(read_dir(&log.dir.join("draft-replies")).unwrap().is_empty());
}

#[test]
fn reply_frames_reject_truncation_unknown_versions_and_invalid_lengths() {
  let reply = SavedReply {
    pid: 1,
    call: 1,
    result: Ok(pocket_abi::Reply::Bytes(vec![0, 255, 127])),
  };
  let encoded = encode_reply(&reply, None).unwrap();
  assert_eq!(decode(&encoded).unwrap(), reply);
  for end in 0..encoded.len() {
    assert!(decode(&encoded[..end]).is_err(), "accepted {end} bytes");
  }
  let mut invalid = encoded.clone();
  invalid[7] = b'2';
  assert!(decode(&invalid).is_err());
  invalid = encoded.clone();
  invalid[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
  assert!(decode(&invalid).is_err());
  invalid = encoded;
  invalid.push(0);
  assert!(decode(&invalid).is_err());
}

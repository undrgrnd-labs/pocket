use std::collections::BTreeSet;
use std::sync::Arc;

use pocket_vfs::{MemoryObjects, Objects};

#[test]
fn imported_blocks_are_sparse_idempotent_and_shared() {
  let store = Arc::new(MemoryObjects::default());
  let imported = BTreeSet::from([0, 2, (1 << 33) - 1, u64::MAX]);
  store.reserve_imported(imported.clone()).wait().unwrap();
  assert_eq!(store.reserve().wait().unwrap(), 1);
  store.reserve_imported(imported).wait().unwrap();
  let allocated: BTreeSet<_> = std::thread::scope(|scope| {
    let threads: Vec<_> = (0..8)
      .map(|_| {
        let store = store.clone();
        scope.spawn(move || store.reserve().wait().unwrap())
      })
      .collect();
    threads
      .into_iter()
      .map(|thread| thread.join().unwrap())
      .collect()
  });
  assert_eq!(allocated, (3..11).collect());
}

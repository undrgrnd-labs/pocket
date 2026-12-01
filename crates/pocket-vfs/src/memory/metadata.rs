use super::{
  Arc, Data, Deserialize, Files, HashMap, Loaded, MemoryBudget, MemoryReservation, Mutex,
  NODE_BYTES, Node, NodeId, NodeRecord, Objects, PoisonError, Serialize, Store, SysError,
  SysResult, VecDeque, Weak, lock, sweep_due,
};

pub(super) const PAGE_NODES: usize = 64;
const CACHE_BYTES: u64 = 64 << 20;
pub(super) const PAGE_BYTES: usize = 4 << 20;
pub(super) const INDEX_BYTES: usize = 64 << 20;

pub(super) fn check_size(bytes: usize, maximum: usize) -> SysResult<()> {
  if bytes > maximum {
    return Err(SysError::new(
      pocket_abi::Errno::Efbig,
      "filesystem metadata exceeds the record size limit",
    ));
  }
  Ok(())
}

pub(super) fn is_format_one(record: &[u8]) -> bool {
  record.starts_with(br#"{"format":1,"#)
}

fn decode_bytes(encoded: usize) -> u64 {
  (encoded as u64)
    .saturating_mul(16)
    .saturating_add(PAGE_NODES as u64 * NODE_BYTES)
}

struct Encoder {
  bytes: Option<Vec<u8>>,
  length: usize,
  maximum: usize,
}

impl std::io::Write for Encoder {
  fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
    if data.len() > self.maximum.saturating_sub(self.length) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::FileTooLarge,
        "filesystem metadata exceeds the record size limit",
      ));
    }
    self.length += data.len();
    if let Some(bytes) = &mut self.bytes {
      bytes.extend_from_slice(data);
    }
    Ok(data.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

pub(super) fn encode(
  value: &impl Serialize,
  maximum: usize,
  cache: &MetadataCache,
) -> SysResult<(Vec<u8>, MemoryReservation)> {
  let error = |error: serde_json::Error| {
    SysError::new(
      pocket_abi::Errno::Efbig,
      format!("cannot encode filesystem metadata: {error}"),
    )
  };
  let mut count = Encoder {
    bytes: None,
    length: 0,
    maximum,
  };
  serde_json::to_writer(&mut count, value).map_err(error)?;
  let reservation = cache.reserve(count.length as u64)?;
  let mut output = Encoder {
    bytes: Some(Vec::with_capacity(count.length)),
    length: 0,
    maximum: count.length,
  };
  serde_json::to_writer(&mut output, value).map_err(error)?;
  Ok((
    output.bytes.expect("encoding keeps its output"),
    reservation,
  ))
}

#[derive(Debug, Clone)]
pub(super) enum NodeRef {
  Memory(Arc<Node>),
  Page {
    page: Arc<MetadataPage>,
    link: NodeLink,
  },
}

impl From<Arc<Node>> for NodeRef {
  fn from(node: Arc<Node>) -> Self {
    Self::Memory(node)
  }
}

impl NodeRef {
  pub(super) fn load(&self) -> SysResult<Arc<Node>> {
    match self {
      Self::Memory(node) => Ok(Arc::clone(node)),
      Self::Page { page, link } => {
        let nodes = page.load()?;
        let node = nodes
          .get(&link.id)
          .ok_or_else(|| SysError::io("metadata page is missing a node"))?;
        if node.revision != link.revision
          || node.nlink != link.nlink
          || (link.metadata_bytes != 0 && node.metadata_bytes() != link.metadata_bytes)
        {
          return Err(SysError::io("metadata page does not match its index"));
        }
        Ok(Arc::clone(node))
      }
    }
  }

  pub(super) fn make_mut(&mut self) -> SysResult<&mut Node> {
    if matches!(self, Self::Page { .. }) {
      *self = Self::Memory(self.load()?);
    }
    let Self::Memory(node) = self else {
      unreachable!()
    };
    let node = Arc::make_mut(node);
    node.metadata_charge = None;
    Ok(node)
  }

  pub(super) fn revision(&self) -> u64 {
    match self {
      Self::Memory(node) => node.revision,
      Self::Page { link, .. } => link.revision,
    }
  }

  pub(super) fn nlink(&self) -> u32 {
    match self {
      Self::Memory(node) => node.nlink,
      Self::Page { link, .. } => link.nlink,
    }
  }

  pub(super) fn metadata_bytes(&self) -> SysResult<u64> {
    match self {
      Self::Memory(node) => Ok(node.metadata_bytes()),
      Self::Page { link, .. } if link.metadata_bytes != 0 => Ok(link.metadata_bytes),
      Self::Page { .. } => Ok(self.load()?.metadata_bytes()),
    }
  }

  pub(super) fn held(&self) -> u64 {
    match self {
      Self::Memory(node) => node.data.held(),
      Self::Page { .. } => 0,
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct NodeLink {
  pub id: NodeId,
  pub revision: u64,
  pub nlink: u32,
  #[serde(default)]
  pub metadata_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PageLink {
  pub object: String,
  pub nodes: Vec<NodeLink>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Index {
  pub format: u32,
  pub pages: Vec<PageLink>,
  /// For a checkpoint, the version's history.
  #[serde(flatten, default)]
  pub history: super::log::History<super::log::Attrs>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PageRecord {
  pub metadata_page: u32,
  pub nodes: Vec<NodeRecord>,
}

type Decoded = HashMap<NodeId, Arc<Node>>;

pub(super) struct MetadataPage {
  pub object: String,
  pub count: usize,
  objects: Arc<dyn Objects>,
  files: Arc<Files>,
  cache: Weak<MetadataCache>,
  decoded: Mutex<Option<(Arc<Decoded>, u64)>>,
}

impl std::fmt::Debug for MetadataPage {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("MetadataPage")
      .field("object", &self.object)
      .finish_non_exhaustive()
  }
}

impl MetadataPage {
  pub(super) fn new(object: String, count: usize, store: &Store) -> Arc<Self> {
    Arc::new(Self {
      object,
      count,
      objects: Arc::clone(
        store
          .objects
          .as_ref()
          .expect("metadata pages have an object store"),
      ),
      files: Arc::clone(&store.files),
      cache: Arc::downgrade(&store.metadata),
      decoded: Mutex::new(None),
    })
  }

  fn load(self: &Arc<Self>) -> SysResult<Arc<Decoded>> {
    let mut decoded = lock(&self.decoded);
    if let Some((nodes, _)) = &*decoded {
      return Ok(Arc::clone(nodes));
    }
    let bytes = self.objects.get(&self.object).wait()?;
    check_size(bytes.len(), PAGE_BYTES)?;
    let cache = self
      .cache
      .upgrade()
      .ok_or_else(|| SysError::io("metadata cache has been dropped"))?;
    let budget = lock(&cache.budget).clone();
    let mut reservation =
      if let Ok(reservation) = budget.reserve(decode_bytes(bytes.len())) {
        reservation
      } else {
        drop(decoded);
        cache.shrink(0);
        decoded = lock(&self.decoded);
        if let Some((nodes, _)) = &*decoded {
          return Ok(Arc::clone(nodes));
        }
        budget.reserve(decode_bytes(bytes.len()))?
      };
    let record: PageRecord = serde_json::from_slice(&bytes)
      .map_err(|error| SysError::io(format!("metadata page {}: {error}", self.object)))?;
    if record.metadata_page != 1
      || record.nodes.len() != self.count
      || record.nodes.len() > PAGE_NODES
    {
      return Err(SysError::io("unsupported or oversized metadata page"));
    }
    let mut nodes = HashMap::with_capacity(record.nodes.len());
    let mut size = 0;
    for record in record.nodes {
      let id = record.id;
      let node = decode_node(record, &self.files)?;
      size += node.metadata_bytes();
      if nodes.insert(id, node).is_some() {
        return Err(SysError::io("duplicate metadata node"));
      }
    }
    reservation.resize(size)?;
    let reservation = Arc::new(reservation);
    for node in nodes.values_mut() {
      Arc::get_mut(node)
        .expect("newly decoded node is unique")
        .metadata_charge = Some(Arc::clone(&reservation));
    }
    let nodes = Arc::new(nodes);
    *decoded = Some((Arc::clone(&nodes), size));
    drop(decoded);
    if let Some(cache) = self.cache.upgrade() {
      cache.loaded(self, size);
    }
    Ok(nodes)
  }

  fn evict(&self) -> u64 {
    lock(&self.decoded).take().map_or(0, |(_, size)| size)
  }
}

impl Drop for MetadataPage {
  fn drop(&mut self) {
    let decoded = self
      .decoded
      .get_mut()
      .unwrap_or_else(PoisonError::into_inner)
      .take();
    if let (Some((_, size)), Some(cache)) = (decoded, self.cache.upgrade()) {
      cache.forget(size);
    }
  }
}

#[derive(Debug)]
pub(super) struct MetadataCache {
  state: Mutex<MetadataState>,
  budget: Mutex<MemoryBudget>,
}

#[derive(Debug)]
struct MetadataState {
  pages: VecDeque<Weak<MetadataPage>>,
  bytes: u64,
  capacity: u64,
}

impl Default for MetadataCache {
  fn default() -> Self {
    Self {
      budget: Mutex::new(MemoryBudget::new(u64::MAX)),
      state: Mutex::new(MetadataState {
        pages: VecDeque::new(),
        bytes: 0,
        capacity: CACHE_BYTES,
      }),
    }
  }
}

impl MetadataCache {
  pub(super) fn reserve(&self, size: u64) -> SysResult<MemoryReservation> {
    let budget = lock(&self.budget).clone();
    if let Ok(reservation) = budget.reserve(size) {
      return Ok(reservation);
    }
    self.shrink(0);
    budget.reserve(size)
  }

  pub(super) fn budget(&self, budget: MemoryBudget) {
    *lock(&self.budget) = budget;
  }

  pub(super) fn bytes(&self) -> u64 {
    lock(&self.state).bytes
  }

  pub(super) fn capacity(&self, bytes: u64) {
    lock(&self.state).capacity = bytes;
    self.shrink(bytes);
  }

  fn loaded(&self, page: &Arc<MetadataPage>, bytes: u64) {
    let capacity = {
      let mut state = lock(&self.state);
      if sweep_due(state.pages.len()) {
        state.pages.retain(|page| page.strong_count() > 0);
      }
      state.pages.push_back(Arc::downgrade(page));
      state.bytes += bytes;
      state.capacity
    };
    self.shrink(capacity);
  }

  fn forget(&self, bytes: u64) {
    let mut state = lock(&self.state);
    state.bytes = state.bytes.saturating_sub(bytes);
  }

  pub(super) fn shrink(&self, limit: u64) -> u64 {
    let mut freed = 0;
    loop {
      let next = {
        let mut state = lock(&self.state);
        if state.bytes <= limit {
          break;
        }
        let Some(page) = state.pages.pop_front() else {
          break;
        };
        page
      };
      let Some(page) = next.upgrade() else {
        continue;
      };
      let dropped = page.evict();
      if dropped > 0 {
        let mut state = lock(&self.state);
        state.bytes = state.bytes.saturating_sub(dropped);
        freed += dropped;
      }
    }
    freed
  }
}

pub(super) fn decode_node(
  record: NodeRecord,
  files: &Arc<Files>,
) -> SysResult<Arc<Node>> {
  let data = match (record.data, record.size) {
    (Some(id), Some(size)) => {
      crate::check_id(&id)?;
      Data::Stored {
        id,
        size,
        loaded: Arc::new(Loaded::new(files)),
      }
    }
    (Some(_), None) => return Err(SysError::io("file metadata has data but no size")),
    (None, _) => Data::default(),
  };
  Ok(Arc::new(Node {
    metadata_charge: None,
    kind: record.kind,
    mode: record.mode,
    nlink: record.nlink,
    data,
    entries: record.entries,
    target: record.target,
    parent: record.parent,
    modified: record.modified,
    changed: record.changed,
    accessed: record.accessed,
    revision: record.revision,
    addressed: record.addressed,
  }))
}

#[cfg(test)]
mod tests {
  use super::super::{MemoryStore, MountCaps};
  use crate::{FileSystem, MemoryBudget, MemoryObjects, Txn};
  use pocket_abi::Kind;

  #[test]
  fn an_active_index_keeps_its_admission_after_cache_eviction() {
    let objects = MemoryObjects::default();
    let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
    let version = source.stage().wait().unwrap().unwrap().next;
    let budget = MemoryBudget::new(1 << 20);
    let store = MemoryStore::durable(MountCaps::VERSIONED, objects)
      .with_index_budget(budget.clone());
    let index = store.tree(Some(&version)).unwrap();
    assert!(budget.used() > 0);
    store.trim();
    assert!(budget.used() > 0);
    drop(index);
    assert_eq!(budget.used(), 0);
  }

  #[test]
  fn evicting_a_page_does_not_release_an_active_readers_charge() {
    let objects = MemoryObjects::default();
    let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
    for index in 0..100 {
      source
        .create(source.root(), &index.to_string(), Kind::File, 0o600, true)
        .wait()
        .unwrap();
    }
    let version = source.stage().wait().unwrap().unwrap().next;
    let budget = MemoryBudget::new(1 << 20);
    let store = MemoryStore::durable(MountCaps::VERSIONED, objects)
      .with_cache_budget(budget.clone());
    let tree = store.tree(Some(&version)).unwrap();
    let reader = tree.get(&1).unwrap().load().unwrap();
    assert!(budget.used() > 0);
    store.trim();
    assert_eq!(store.metadata_bytes(), 0);
    assert!(budget.used() > 0, "the reader still owns decoded metadata");
    drop(reader);
    assert_eq!(budget.used(), 0);
  }
}

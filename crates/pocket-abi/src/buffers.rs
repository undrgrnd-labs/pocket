use std::cell::RefCell;
use std::fmt;

use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserializer, Serialize, Serializer};

pub(crate) const KEY: &str = "$buf";

enum Scope {
  Encoding(Vec<Vec<u8>>),
  Decoding(Vec<Option<Vec<u8>>>),
}

thread_local! {
  static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

struct Guard {
  previous: Option<Scope>,
  active: bool,
}

impl Guard {
  fn enter(scope: Scope) -> Self {
    Self {
      previous: SCOPE.with_borrow_mut(|slot| slot.replace(scope)),
      active: true,
    }
  }

  fn leave(mut self) -> Option<Scope> {
    self.active = false;
    let previous = self.previous.take();
    SCOPE.with_borrow_mut(|slot| std::mem::replace(slot, previous))
  }
}

impl Drop for Guard {
  fn drop(&mut self) {
    if self.active {
      let previous = self.previous.take();
      SCOPE.with_borrow_mut(|slot| *slot = previous);
    }
  }
}

pub fn encode<T: Serialize + ?Sized>(
  value: &T,
) -> serde_json::Result<(Vec<u8>, Vec<Vec<u8>>)> {
  let guard = Guard::enter(Scope::Encoding(Vec::new()));
  let header = serde_json::to_vec(value);
  let buffers = match guard.leave() {
    Some(Scope::Encoding(buffers)) => buffers,
    _ => Vec::new(),
  };
  Ok((header?, buffers))
}

pub fn decode<T: DeserializeOwned>(
  header: &[u8],
  buffers: Vec<Vec<u8>>,
) -> serde_json::Result<T> {
  let guard = Guard::enter(Scope::Decoding(buffers.into_iter().map(Some).collect()));
  let value = serde_json::from_slice(header);
  drop(guard.leave());
  value
}

pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
  let index = SCOPE.with_borrow_mut(|slot| match slot {
    Some(Scope::Encoding(buffers)) => {
      buffers.push(bytes.to_vec());
      Some(buffers.len() - 1)
    }
    _ => None,
  });
  match index {
    Some(index) => {
      let mut map = serializer.serialize_map(Some(1))?;
      map.serialize_entry(KEY, &index)?;
      map.end()
    }
    None => serializer.collect_seq(bytes),
  }
}

pub fn deserialize<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Vec<u8>, D::Error> {
  deserializer.deserialize_any(Bytes)
}

struct Bytes;

impl<'de> Visitor<'de> for Bytes {
  type Value = Vec<u8>;

  fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "an array of bytes or {{\"{KEY}\": index}}")
  }

  fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
    let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
    while let Some(byte) = seq.next_element::<u8>()? {
      bytes.push(byte);
    }
    Ok(bytes)
  }

  fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
    Ok(bytes.to_vec())
  }

  fn visit_byte_buf<E: de::Error>(self, bytes: Vec<u8>) -> Result<Self::Value, E> {
    Ok(bytes)
  }

  fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
    let key: String = map
      .next_key()?
      .ok_or_else(|| de::Error::custom(format!("expected \"{KEY}\"")))?;
    if key != KEY {
      return Err(de::Error::unknown_field(&key, &[KEY]));
    }
    let index: usize = map.next_value()?;
    SCOPE.with_borrow_mut(|slot| match slot {
      Some(Scope::Decoding(buffers)) => buffers
        .get_mut(index)
        .and_then(Option::take)
        .ok_or_else(|| {
          de::Error::custom(format!("buffer {index} is missing or already used"))
        }),
      _ => Err(de::Error::custom(
        "a buffer reference outside a buffer scope",
      )),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::decode;
  use crate::Request;

  fn write(data: Vec<u8>) -> Request {
    Request::Write {
      fd: 3,
      offset: Some(4),
      data,
    }
  }

  #[test]
  fn plain_json_keeps_byte_arrays() {
    let text = serde_json::to_string(&write(vec![7, 8])).expect("json");
    assert!(text.contains(r#""data":[7,8]"#), "{text}");
    let back: Request = serde_json::from_str(&text).expect("parse");
    assert_eq!(back, write(vec![7, 8]));
    assert_eq!(
      decode::<Request>(text.as_bytes(), Vec::new()).expect("decode"),
      write(vec![7, 8])
    );
  }

  #[test]
  fn bad_references_are_errors() {
    let missing = br#"{"op":"write","fd":3,"data":{"$buf":1}}"#;
    assert!(decode::<Request>(missing, vec![vec![1]]).is_err());
    let twice = br#"[{"op":"write","fd":3,"data":{"$buf":0}},{"op":"write","fd":3,"data":{"$buf":0}}]"#;
    assert!(decode::<Vec<Request>>(twice, vec![vec![1]]).is_err());
    assert!(
      serde_json::from_slice::<Request>(br#"{"op":"write","fd":3,"data":{"$buf":0}}"#)
        .is_err()
    );
  }
}

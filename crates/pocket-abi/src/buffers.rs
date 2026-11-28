//! Byte buffers in JSON. Inside [`encode`] and [`decode`], each buffer is
//! carried beside the JSON and the JSON holds `{"$buf": index}` in its
//! place, which is how requests and replies cross into and out of an engine.
//! Anywhere else, such as a manifest or a draft written to disk, a buffer is
//! [`base64`](crate::base64) text. Reading also takes the array of numbers
//! that buffers outside a scope were written as before.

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

/// The deepest a guest's request may nest JSON arrays and objects, counting
/// the request's own. Whatever the sandbox records of a request, such as a
/// tool call's arguments, sits a few levels deeper inside a manifest or a
/// draft, and `serde_json` won't read anything nested past 128, so this
/// leaves plenty of room.
pub const MAX_NESTING: usize = 64;

/// How deeply `json` nests arrays and objects: 0 for a scalar, 1 for `[]`.
/// It counts brackets outside strings and doesn't check that `json` is
/// valid, so it's for refusing a header before it's parsed.
pub fn nesting(json: &[u8]) -> usize {
  let (mut depth, mut deepest) = (0_usize, 0_usize);
  let (mut string, mut escaped) = (false, false);
  for &byte in json {
    if string {
      if escaped {
        escaped = false;
      } else if byte == b'\\' {
        escaped = true;
      } else if byte == b'"' {
        string = false;
      }
      continue;
    }
    match byte {
      b'"' => string = true,
      b'[' | b'{' => {
        depth += 1;
        deepest = deepest.max(depth);
      }
      b']' | b'}' => depth = depth.saturating_sub(1),
      _ => {}
    }
  }
  deepest
}

/// The longest header a guest's request may have, in bytes. Byte buffers,
/// such as a write's data or a fetch's body, travel beside the header as
/// attachments, so the header holds only the request's other fields: paths,
/// a fetch's URL and headers, a spawn's arguments and environment, and a
/// tool call's arguments or a control's value. Parsing a header holds many
/// times its length on the host while it runs, so a longer one is refused
/// before it's parsed.
pub const MAX_HEADER: usize = 1 << 20;

/// [`decode`] for a header a guest wrote: one longer than [`MAX_HEADER`], or
/// that nests deeper than [`MAX_NESTING`], is refused before it's parsed.
pub fn decode_guest<T: DeserializeOwned>(
  header: &[u8],
  buffers: Vec<Vec<u8>>,
) -> serde_json::Result<T> {
  if header.len() > MAX_HEADER {
    return Err(de::Error::custom(too_long(header.len())));
  }
  if nesting(header) > MAX_NESTING {
    return Err(de::Error::custom(format!(
      "a request nests JSON more than {MAX_NESTING} levels deep"
    )));
  }
  decode(header, buffers)
}

/// Why a guest's header of `len` bytes is refused.
pub(crate) fn too_long(len: usize) -> String {
  format!("a request's header is {len} bytes, over the limit of {MAX_HEADER}")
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
    None => serializer.serialize_str(&crate::base64::encode(bytes)),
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
    write!(
      formatter,
      "base64 text, an array of bytes or {{\"{KEY}\": index}}"
    )
  }

  fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
    crate::base64::decode(text).ok_or_else(|| E::custom("invalid base64"))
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
  use super::{MAX_HEADER, MAX_NESTING, decode, decode_guest, nesting};
  use crate::Request;

  fn call(depth: usize) -> String {
    format!(
      r#"{{"op":"call","name":"t","arguments":{}{}}}"#,
      "[".repeat(depth),
      "]".repeat(depth)
    )
  }

  #[test]
  fn nesting_counts_brackets_outside_strings() {
    assert_eq!(nesting(b"1"), 0);
    assert_eq!(nesting(b"[]"), 1);
    assert_eq!(nesting(br#"{"a":[{"b":[]}],"c":{}}"#), 4);
    assert_eq!(nesting(br#"["[[[{{\"]]"]"#), 1);
    assert_eq!(nesting(br#"["\\",[1]]"#), 2);
    let value: serde_json::Value =
      serde_json::from_str(r#"{"a":[{"b":[]}],"c":{}}"#).expect("json");
    assert_eq!(crate::json_nesting(&value), 4);
    assert_eq!(crate::json_nesting(&serde_json::Value::Null), 0);
  }

  #[test]
  fn guest_headers_nested_too_deep_are_refused() {
    let fits = call(MAX_NESTING - 1);
    assert!(decode_guest::<Request>(fits.as_bytes(), Vec::new()).is_ok());
    let deep = call(MAX_NESTING);
    assert!(decode::<Request>(deep.as_bytes(), Vec::new()).is_ok());
    let error =
      decode_guest::<Request>(deep.as_bytes(), Vec::new()).expect_err("refused");
    assert!(error.to_string().contains("levels deep"), "{error}");
  }

  /// A `stat` of a path long enough that its header is `len` bytes.
  fn stat(len: usize) -> String {
    let frame = r#"{"op":"stat","path":"/"}"#.len();
    format!(r#"{{"op":"stat","path":"/{}"}}"#, "a".repeat(len - frame))
  }

  #[test]
  fn guest_headers_over_the_limit_are_refused() {
    let fits = stat(MAX_HEADER);
    assert_eq!(fits.len(), MAX_HEADER);
    assert!(decode_guest::<Request>(fits.as_bytes(), Vec::new()).is_ok());
    let long = stat(MAX_HEADER + 1);
    assert!(decode::<Request>(long.as_bytes(), Vec::new()).is_ok());
    let error =
      decode_guest::<Request>(long.as_bytes(), Vec::new()).expect_err("refused");
    assert!(error.to_string().contains("over the limit"), "{error}");
  }

  fn write(data: Vec<u8>) -> Request {
    Request::Write {
      fd: 3,
      offset: Some(4),
      data,
    }
  }

  #[test]
  fn plain_json_holds_bytes_as_base64() {
    let text = serde_json::to_string(&write(vec![7, 8, 255])).expect("json");
    assert!(text.contains(r#""data":"Bwj/""#), "{text}");
    let back: Request = serde_json::from_str(&text).expect("parse");
    assert_eq!(back, write(vec![7, 8, 255]));
    assert_eq!(
      decode::<Request>(text.as_bytes(), Vec::new()).expect("decode"),
      write(vec![7, 8, 255])
    );
    assert!(
      serde_json::from_str::<Request>(r#"{"op":"write","fd":3,"data":"B"}"#).is_err()
    );
  }

  #[test]
  fn byte_arrays_written_before_still_read() {
    let old = r#"{"op":"write","fd":3,"offset":4,"data":[7,8]}"#;
    let back: Request = serde_json::from_str(old).expect("parse");
    assert_eq!(back, write(vec![7, 8]));
  }

  /// A 1 MiB body in plain JSON was about 3.6 MiB as an array of numbers.
  #[test]
  fn a_large_buffer_in_plain_json_is_a_third_over_its_size() {
    let data: Vec<u8> = (0..1_u32 << 20)
      .map(|index| u8::try_from(index % 251).expect("a byte"))
      .collect();
    let text = serde_json::to_vec(&write(data.clone())).expect("json");
    assert!(text.len() < data.len() * 4 / 3 + 128, "{}", text.len());
    let back: Request = serde_json::from_slice(&text).expect("parse");
    assert_eq!(back, write(data));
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

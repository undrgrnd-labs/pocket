//! JSON a guest or a host passes along, kept as its text.

use std::fmt::{self, Write as _};

use serde::de::{self, DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

/// A JSON value kept as its compact text: a tool call's arguments and
/// result, a control's value, an outbox entry's arguments and receipt.
///
/// What a guest sends is held as text, not parsed into a [`Value`], so the
/// host keeps exactly as many bytes as the text has, and parses it only
/// where something needs the value. Reading one writes the text out as it
/// reads, without building a tree: whitespace is dropped and numbers are
/// written as `serde_json` writes them, but object keys keep their order.
/// It serializes as the JSON it holds, so a record that holds one reads
/// and writes the same as one that held the value.
///
/// Two are equal when their text is.
#[derive(Clone)]
pub struct Json(Box<RawValue>);

impl Json {
  /// `null`.
  pub fn null() -> Self {
    Self::from_value(&Value::Null)
  }

  /// The text of `value`.
  pub fn from_value(value: &Value) -> Self {
    Self::encode(value).expect("a JSON value encodes")
  }

  /// The JSON `text`, which must be one valid value.
  ///
  /// The text is held in a block of exactly its length. Shrinking a string
  /// with spare capacity in place can leave the allocator's larger block
  /// behind it, so such a string is copied instead.
  pub fn from_text(text: impl Into<String>) -> serde_json::Result<Self> {
    let text = text.into();
    let text = if text.capacity() == text.len() {
      text
    } else {
      String::from(text.as_str())
    };
    RawValue::from_string(text).map(Self)
  }

  /// The text of `value`, which serializes as JSON.
  pub fn encode<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<Self> {
    Self::from_text(serde_json::to_string(value)?)
  }

  /// The JSON text.
  pub fn text(&self) -> &str {
    self.0.get()
  }

  /// The length of the text, in bytes: all this holds on the heap.
  pub fn len(&self) -> usize {
    self.text().len()
  }

  /// Whether the text is empty, which a valid value never is.
  pub fn is_empty(&self) -> bool {
    self.text().is_empty()
  }

  /// Whether this is `null`.
  pub fn is_null(&self) -> bool {
    self.text() == "null"
  }

  /// The value, parsed.
  pub fn to_value(&self) -> serde_json::Result<Value> {
    serde_json::from_str(self.text())
  }

  /// The text parsed as a `T`.
  pub fn parse<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
    serde_json::from_str(self.text())
  }

  /// How deeply the value nests arrays and objects: 0 for a scalar, 1 for
  /// `[]`, counted from its text as [`buffers::nesting`](crate::buffers::nesting)
  /// counts it.
  pub fn nesting(&self) -> usize {
    crate::buffers::nesting(self.text().as_bytes())
  }
}

impl Default for Json {
  fn default() -> Self {
    Self::null()
  }
}

impl<T: Into<Value>> From<T> for Json {
  fn from(value: T) -> Self {
    Self::from_value(&value.into())
  }
}

impl PartialEq for Json {
  fn eq(&self, other: &Self) -> bool {
    self.text() == other.text()
  }
}

impl Eq for Json {}

/// A `Json` equals a value when its text parses to that value.
impl PartialEq<Value> for Json {
  fn eq(&self, other: &Value) -> bool {
    self.to_value().is_ok_and(|value| value == *other)
  }
}

impl fmt::Debug for Json {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.text())
  }
}

impl fmt::Display for Json {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.text())
  }
}

impl Serialize for Json {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    self.0.serialize(serializer)
  }
}

impl<'de> Deserialize<'de> for Json {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let mut text = String::new();
    Text(&mut text).deserialize(deserializer)?;
    Self::from_text(text).map_err(de::Error::custom)
  }
}

/// Writes the value it reads as compact JSON text.
struct Text<'a>(&'a mut String);

impl Text<'_> {
  fn string(&mut self, value: &str) {
    self
      .0
      .push_str(&serde_json::to_string(value).expect("a string encodes"));
  }
}

impl<'de> DeserializeSeed<'de> for Text<'_> {
  type Value = ();

  fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
    deserializer.deserialize_any(self)
  }
}

impl<'de> Visitor<'de> for Text<'_> {
  type Value = ();

  fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str("a JSON value")
  }

  fn visit_bool<E>(self, value: bool) -> Result<(), E> {
    self.0.push_str(if value { "true" } else { "false" });
    Ok(())
  }

  fn visit_i64<E>(self, value: i64) -> Result<(), E> {
    let _ = write!(self.0, "{value}");
    Ok(())
  }

  fn visit_u64<E>(self, value: u64) -> Result<(), E> {
    let _ = write!(self.0, "{value}");
    Ok(())
  }

  fn visit_f64<E>(self, value: f64) -> Result<(), E> {
    // As `serde_json` writes a float, and `null` for one JSON can't hold.
    let number = serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number);
    self
      .0
      .push_str(&serde_json::to_string(&number).expect("a number encodes"));
    Ok(())
  }

  fn visit_str<E>(mut self, value: &str) -> Result<(), E> {
    self.string(value);
    Ok(())
  }

  fn visit_unit<E>(self) -> Result<(), E> {
    self.0.push_str("null");
    Ok(())
  }

  fn visit_none<E>(self) -> Result<(), E> {
    self.0.push_str("null");
    Ok(())
  }

  fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
    self.deserialize(deserializer)
  }

  fn visit_newtype_struct<D: Deserializer<'de>>(
    self,
    deserializer: D,
  ) -> Result<(), D::Error> {
    self.deserialize(deserializer)
  }

  fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
    self.0.push('[');
    let mut first = true;
    loop {
      let mark = self.0.len();
      if !first {
        self.0.push(',');
      }
      if seq.next_element_seed(Text(self.0))?.is_none() {
        self.0.truncate(mark);
        break;
      }
      first = false;
    }
    self.0.push(']');
    Ok(())
  }

  fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
    self.0.push('{');
    let mut first = true;
    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
      if !first {
        self.0.push(',');
      }
      first = false;
      self.string(&key);
      self.0.push(':');
      map.next_value_seed(Text(self.0))?;
    }
    self.0.push('}');
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::Json;
  use serde_json::json;

  #[test]
  fn json_read_from_text_is_kept_compact_with_its_keys_in_order() {
    let json: Json =
      serde_json::from_str(r#" { "b" : [1, 2.5, "x\n"], "a": null } "#).expect("json");
    assert_eq!(json.text(), r#"{"b":[1,2.5,"x\n"],"a":null}"#);
    assert_eq!(json, json!({"a": null, "b": [1, 2.5, "x\n"]}));
  }

  #[test]
  fn json_reads_back_through_a_value_and_through_a_tagged_enum() {
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    #[serde(tag = "op")]
    enum Tagged {
      Call { arguments: Json },
    }
    let tagged: Tagged =
      serde_json::from_str(r#"{"op":"Call","arguments":{"z":[{}],"y":-1}}"#)
        .expect("tagged");
    let Tagged::Call { arguments } = &tagged;
    assert_eq!(arguments.text(), r#"{"z":[{}],"y":-1}"#);
    let value = serde_json::to_value(&tagged).expect("to value");
    assert_eq!(
      value,
      json!({"op": "Call", "arguments": {"y": -1, "z": [{}]}})
    );
    let back: Tagged = serde_json::from_value(value).expect("from value");
    assert_eq!(
      back,
      Tagged::Call {
        arguments: json!({"y": -1, "z": [{}]}).into()
      }
    );
    assert_eq!(
      serde_json::to_string(&back).expect("text"),
      r#"{"op":"Call","arguments":{"y":-1,"z":[{}]}}"#
    );
  }

  #[test]
  fn json_holds_only_its_text_on_the_heap() {
    let json = Json::from_text("[1,2,3]").expect("json");
    assert_eq!(json.len(), 7);
    assert_eq!(json.nesting(), 1);
  }
}

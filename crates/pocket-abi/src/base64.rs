//! Standard base64, padded: how bytes travel in JSON that has no buffers
//! beside it, at a third over their size instead of about four times.

const ALPHABET: &[u8; 64] =
  b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Each byte's value in [`ALPHABET`], or `INVALID`.
const VALUES: [u8; 256] = {
  let mut values = [INVALID; 256];
  let mut index = 0_u8;
  while (index as usize) < ALPHABET.len() {
    values[ALPHABET[index as usize] as usize] = index;
    index += 1;
  }
  values
};

const INVALID: u8 = 0xff;

/// `bytes` as standard base64, padded.
pub fn encode(bytes: &[u8]) -> String {
  let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
  for chunk in bytes.chunks(3) {
    let word = chunk.iter().enumerate().fold(0_u32, |word, (index, byte)| {
      word | u32::from(*byte) << (16 - 8 * index)
    });
    for index in 0..4 {
      if index <= chunk.len() {
        text.push(char::from(
          ALPHABET[(word >> (18 - 6 * index)) as usize & 63],
        ));
      } else {
        text.push('=');
      }
    }
  }
  text
}

/// The bytes standard base64 `text` holds, or `None` if it isn't base64.
pub fn decode(text: &str) -> Option<Vec<u8>> {
  let text = text.trim_end_matches('=').as_bytes();
  let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
  for chunk in text.chunks(4) {
    if chunk.len() == 1 {
      return None;
    }
    let mut word = 0_u32;
    for (index, symbol) in chunk.iter().enumerate() {
      let value = VALUES[usize::from(*symbol)];
      if value == INVALID {
        return None;
      }
      word |= u32::from(value) << (18 - 6 * index);
    }
    bytes.extend_from_slice(&word.to_be_bytes()[1..chunk.len()]);
  }
  Some(bytes)
}

#[cfg(test)]
mod tests {
  use super::{decode, encode};

  #[test]
  fn round_trips_every_length() {
    let data: Vec<u8> = (0..=255).collect();
    for length in 0..40 {
      let bytes = &data[200 - length..200];
      let text = encode(bytes);
      assert_eq!(text.len() % 4, 0);
      assert_eq!(decode(&text).as_deref(), Some(bytes), "{text}");
    }
    assert_eq!(decode(&encode(&data)).as_deref(), Some(&data[..]));
    assert_eq!(encode(b"Man"), "TWFu");
    assert_eq!(encode(b"Ma"), "TWE=");
    assert_eq!(decode("TQ=="), Some(b"M".to_vec()));
    assert_eq!(decode(""), Some(Vec::new()));
  }

  #[test]
  fn refuses_what_is_not_base64() {
    assert_eq!(decode("T"), None);
    assert_eq!(decode("TW-u"), None);
    assert_eq!(decode("TW u"), None);
    assert_eq!(decode("TWFuä"), None);
  }
}

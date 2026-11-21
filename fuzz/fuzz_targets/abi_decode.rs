//! `pocket_abi::buffers::decode` on arbitrary headers and buffers: what a
//! guest engine sends over `pocket_v1`, parsed as the host does. Decoding may
//! fail, but never panic, and what decodes must encode and decode again to the
//! same value.

#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use pocket_abi::{Reply, Request, buffers};

#[derive(Debug, Arbitrary)]
struct Input<'a> {
  header: &'a [u8],
  buffers: Vec<Vec<u8>>,
}

fn round_trip<T>(header: &[u8], attached: Vec<Vec<u8>>)
where
  T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
  let Ok(value) = buffers::decode::<T>(header, attached) else {
    return;
  };
  let (header, attached) = buffers::encode(&value).expect("a decoded value encodes");
  let again = buffers::decode::<T>(&header, attached).expect("an encoded value decodes");
  assert_eq!(value, again);
}

fuzz_target!(|input: Input<'_>| {
  round_trip::<Request>(input.header, input.buffers.clone());
  round_trip::<Reply>(input.header, input.buffers.clone());
  round_trip::<Vec<Request>>(input.header, input.buffers);
});

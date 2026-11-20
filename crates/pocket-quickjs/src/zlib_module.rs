use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::rc::Rc;

use flate2::Compression;
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use flate2::write;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use rquickjs::{Ctx, Exception, Function, Object, Result, TypedArray};

#[derive(Clone, Copy)]
enum Format {
  Gzip,
  Zlib,
  Raw,
}

impl Format {
  fn parse(ctx: &Ctx<'_>, name: &str) -> Result<Self> {
    match name {
      "gzip" => Ok(Self::Gzip),
      "deflate" => Ok(Self::Zlib),
      "deflate-raw" => Ok(Self::Raw),
      _ => Err(Exception::throw_type(
        ctx,
        &format!("unsupported format: {name}"),
      )),
    }
  }
}

fn compress(format: Format, input: &[u8], level: Compression) -> io::Result<Vec<u8>> {
  match format {
    Format::Gzip => {
      let mut encoder = GzEncoder::new(Vec::new(), level);
      encoder.write_all(input)?;
      encoder.finish()
    }
    Format::Zlib => {
      let mut encoder = ZlibEncoder::new(Vec::new(), level);
      encoder.write_all(input)?;
      encoder.finish()
    }
    Format::Raw => {
      let mut encoder = DeflateEncoder::new(Vec::new(), level);
      encoder.write_all(input)?;
      encoder.finish()
    }
  }
}

fn decompress(format: Format, input: &[u8], limit: u64) -> io::Result<Vec<u8>> {
  let reader: Box<dyn Read + '_> = match format {
    Format::Gzip => Box::new(MultiGzDecoder::new(input)),
    Format::Zlib => Box::new(ZlibDecoder::new(input)),
    Format::Raw => Box::new(DeflateDecoder::new(input)),
  };
  let mut output = Vec::new();
  reader
    .take(limit.saturating_add(1))
    .read_to_end(&mut output)?;
  Ok(output)
}

fn level(value: f64) -> Compression {
  if (0.0..=9.0).contains(&value) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Compression::new(value as u32)
  } else {
    Compression::default()
  }
}

fn limit(value: f64) -> u64 {
  if value.is_finite() && value >= 0.0 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let limit = value as u64;
    limit
  } else {
    u64::MAX - 1
  }
}

fn thrown(ctx: &Ctx<'_>, code: &str, message: &str) -> rquickjs::Error {
  match Exception::from_message(ctx.clone(), message) {
    Ok(exception) => match exception.set("code", code) {
      Ok(()) => ctx.throw(exception.into_value()),
      Err(error) => error,
    },
    Err(error) => error,
  }
}

#[allow(
  clippy::needless_pass_by_value,
  unsafe_code,
  reason = "rquickjs passes JavaScript arguments by value, and lends a typed array's bytes unsafely"
)]
fn zlib_call<'js>(
  ctx: Ctx<'js>,
  operation: String,
  format: String,
  input: TypedArray<'js, u8>,
  option: f64,
) -> Result<TypedArray<'js, u8>> {
  let format = Format::parse(&ctx, &format)?;
  // SAFETY: no JavaScript runs while the bytes are borrowed.
  let bytes = unsafe { input.as_bytes() }
    .ok_or_else(|| Exception::throw_type(&ctx, "the input buffer is detached"))?;
  let output = match operation.as_str() {
    "compress" => compress(format, bytes, level(option)),
    "decompress" => {
      let limit = limit(option);
      let output = decompress(format, bytes, limit);
      if let Ok(output) = &output
        && output.len() as u64 > limit
      {
        return Err(thrown(
          &ctx,
          "ERR_BUFFER_TOO_LARGE",
          &format!("Cannot create a Buffer larger than {limit} bytes"),
        ));
      }
      output
    }
    _ => {
      return Err(Exception::throw_type(
        &ctx,
        &format!("unsupported operation: {operation}"),
      ));
    }
  };
  match output {
    Ok(output) => TypedArray::new(ctx, output),
    Err(error) => Err(thrown(&ctx, "Z_DATA_ERROR", &error.to_string())),
  }
}

trait Sink: Write {
  fn finish_writing(&mut self) -> io::Result<()>;
  fn output(&mut self) -> &mut Vec<u8>;
}

macro_rules! sinks {
  ($($sink:ty),*) => {
    $(impl Sink for $sink {
      fn finish_writing(&mut self) -> io::Result<()> {
        self.try_finish()
      }

      fn output(&mut self) -> &mut Vec<u8> {
        self.get_mut()
      }
    })*
  };
}

sinks!(
  GzEncoder<Vec<u8>>,
  ZlibEncoder<Vec<u8>>,
  DeflateEncoder<Vec<u8>>,
  write::MultiGzDecoder<Vec<u8>>,
  write::ZlibDecoder<Vec<u8>>,
  write::DeflateDecoder<Vec<u8>>
);

type Stream = Rc<RefCell<Option<Box<dyn Sink>>>>;

fn sink(operation: &str, format: Format) -> Option<Box<dyn Sink>> {
  let level = Compression::default();
  match (operation, format) {
    ("compress", Format::Gzip) => Some(Box::new(GzEncoder::new(Vec::new(), level))),
    ("compress", Format::Zlib) => Some(Box::new(ZlibEncoder::new(Vec::new(), level))),
    ("compress", Format::Raw) => Some(Box::new(DeflateEncoder::new(Vec::new(), level))),
    ("decompress", Format::Gzip) => {
      Some(Box::new(write::MultiGzDecoder::new(Vec::new())))
    }
    ("decompress", Format::Zlib) => Some(Box::new(write::ZlibDecoder::new(Vec::new()))),
    ("decompress", Format::Raw) => Some(Box::new(write::DeflateDecoder::new(Vec::new()))),
    _ => None,
  }
}

#[allow(unsafe_code, reason = "rquickjs lends a typed array's bytes unsafely")]
fn step<'js>(
  ctx: &Ctx<'js>,
  stream: &Stream,
  input: Option<&TypedArray<'js, u8>>,
) -> Result<TypedArray<'js, u8>> {
  let mut slot = stream
    .try_borrow_mut()
    .map_err(|_| Exception::throw_type(ctx, "the stream is busy"))?;
  let Some(sink) = slot.as_mut() else {
    return Err(Exception::throw_type(ctx, "the stream is finished"));
  };
  let written = match input {
    Some(input) => {
      // SAFETY: no JavaScript runs while the bytes are borrowed.
      let bytes = unsafe { input.as_bytes() }
        .ok_or_else(|| Exception::throw_type(ctx, "the input buffer is detached"))?;
      sink.write_all(bytes)
    }
    None => sink.finish_writing(),
  };
  let output = std::mem::take(sink.output());
  if input.is_none() || written.is_err() {
    *slot = None;
  }
  match written {
    Ok(()) => TypedArray::new(ctx.clone(), output),
    Err(error) => Err(thrown(ctx, "Z_DATA_ERROR", &error.to_string())),
  }
}

#[allow(
  clippy::needless_pass_by_value,
  reason = "rquickjs passes JavaScript arguments by value"
)]
fn stream_call<'js>(
  ctx: Ctx<'js>,
  operation: String,
  format: String,
) -> Result<Object<'js>> {
  let format = Format::parse(&ctx, &format)?;
  let sink = sink(&operation, format).ok_or_else(|| {
    Exception::throw_type(&ctx, &format!("unsupported operation: {operation}"))
  })?;
  let stream: Stream = Rc::new(RefCell::new(Some(sink)));
  let pushing = Rc::clone(&stream);
  let object = Object::new(ctx.clone())?;
  object.set(
    "push",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, input: TypedArray<'js, u8>| step(&ctx, &pushing, Some(&input)),
    )?,
  )?;
  object.set(
    "finish",
    Function::new(ctx.clone(), move |ctx: Ctx<'js>| step(&ctx, &stream, None))?,
  )?;
  Ok(object)
}

pub(crate) fn define_globals(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  globals.set("__zlib", Function::new(ctx.clone(), zlib_call)?)?;
  globals.set("__zlibStream", Function::new(ctx.clone(), stream_call)?)
}

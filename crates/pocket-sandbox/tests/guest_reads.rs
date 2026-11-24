//! How much a guest's reads make the host hold: one `Read` returns a bounded
//! amount whatever length it asks for, a guest's `ReadFile` stops at its
//! call-data limit, and `Copy` carries a file across a chunk at a time.

use pocket_abi::{Errno, Kernel, OpenFlags, Reply, Request, SysResult};
use pocket_sandbox::{Limits, Sandbox};
use pocket_vfs::{FILE_READ_CHUNK, HostDir};

const MIB: usize = 1 << 20;

fn ok(result: SysResult<Reply>) -> Reply {
  result.unwrap_or_else(|error| panic!("failed: {error}"))
}

fn write(path: &str, data: Vec<u8>) -> Request {
  Request::WriteFile {
    path: path.into(),
    data,
    flags: OpenFlags::create_truncate(),
    mode: 0o644,
    atomic: false,
  }
}

/// Bytes that differ from one offset to the next, so a copy that drops or
/// repeats a chunk shows.
fn pattern(len: usize) -> Vec<u8> {
  (0..=250u8).cycle().take(len).collect()
}

#[test]
fn a_read_returns_no_more_than_the_most_one_read_may() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut guest = sandbox.root();
  let Reply::Fd(fd) = ok(guest.block(Request::Open {
    path: "/sparse".into(),
    flags: OpenFlags {
      write: true,
      create: true,
      ..OpenFlags::default()
    },
    mode: 0o644,
  })) else {
    panic!("not an fd");
  };
  // One byte far out makes a file of 64 MiB that costs almost nothing.
  ok(guest.block(Request::Write {
    fd,
    offset: Some((64 * MIB - 1) as u64),
    data: vec![1],
  }));
  ok(guest.block(Request::Close { fd }));
  let Reply::Fd(fd) = ok(guest.block(Request::Open {
    path: "/sparse".into(),
    flags: OpenFlags::read_only(),
    mode: 0,
  })) else {
    panic!("not an fd");
  };
  let read = |guest: &mut pocket_sandbox::Process, len| {
    ok(guest.block(Request::Read {
      fd,
      offset: None,
      len,
    }))
    .bytes()
    .expect("bytes")
  };
  assert_eq!(read(&mut guest, u32::MAX).len(), FILE_READ_CHUNK as usize);
  // The read was short, not cut off: the next carries on where it stopped.
  assert_eq!(read(&mut guest, 10).len(), 10);
  let Reply::Count(at) = ok(guest.block(Request::Seek {
    fd,
    delta: 0,
    whence: pocket_abi::Whence::Current,
  })) else {
    panic!("not a count");
  };
  assert_eq!(at, u64::from(FILE_READ_CHUNK) + 10);
}

#[test]
fn a_guests_read_file_stops_at_its_call_data_limit_and_the_hosts_doesnt() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      call_bytes: MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  ok(sandbox.request(write("/fits", pattern(MIB))));
  ok(sandbox.request(write("/big", pattern(MIB + 1))));
  let mut guest = sandbox.root();
  let read_file = |guest: &mut pocket_sandbox::Process, path: &str, max| {
    guest.block(Request::ReadFile {
      path: path.into(),
      max,
    })
  };
  assert_eq!(
    ok(read_file(&mut guest, "/fits", None)).bytes(),
    Ok(pattern(MIB))
  );
  for max in [None, Some(u64::MAX)] {
    let error = read_file(&mut guest, "/big", max).expect_err("too big");
    assert_eq!(error.errno, Errno::Efbig, "{max:?}");
  }
  assert_eq!(
    ok(sandbox.request(Request::read_file("/big"))).bytes(),
    Ok(pattern(MIB + 1)),
    "the host isn't held to a guest's limit"
  );
}

#[test]
fn a_file_larger_than_a_chunk_copies_whole() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let data = pattern(2 * FILE_READ_CHUNK as usize + 12_345);
  ok(sandbox.request(write("/from", data.clone())));
  ok(sandbox.request(write("/to", b"something longer than nothing".to_vec())));
  ok(sandbox.request(Request::Copy {
    from: "/from".into(),
    to: "/to".into(),
    recursive: false,
    no_replace: false,
  }));
  assert_eq!(
    ok(sandbox.request(Request::read_file("/to"))).bytes(),
    Ok(data)
  );
}

#[test]
fn copying_a_file_onto_itself_leaves_it_as_it_was() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let data = pattern(2 * FILE_READ_CHUNK as usize + 1);
  ok(sandbox.request(write("/file", data.clone())));
  ok(sandbox.request(Request::Link {
    existing: "/file".into(),
    new: "/alias".into(),
  }));
  for to in ["/file", "/alias"] {
    ok(sandbox.request(Request::Copy {
      from: "/file".into(),
      to: to.into(),
      recursive: false,
      no_replace: false,
    }));
    assert_eq!(
      ok(sandbox.request(Request::read_file("/file"))).bytes(),
      Ok(data.clone()),
      "copied onto {to}"
    );
  }
}

#[test]
fn copying_a_host_file_onto_itself_through_another_mount_leaves_it_whole() {
  // `/data` and `/sub` show the same host directory twice, so nothing in the
  // sandbox can tell that `/data/sub/report` and `/sub/report` are one file.
  let host = tempfile::tempdir().expect("tempdir");
  std::fs::create_dir(host.path().join("sub")).expect("mkdir");
  let data = pattern(3 * FILE_READ_CHUNK as usize);
  std::fs::write(host.path().join("sub/report"), &data).expect("write");
  let sandbox = Sandbox::builder()
    .mount("/data", HostDir::writable(host.path()).expect("data"))
    .mount(
      "/sub",
      HostDir::writable(host.path().join("sub")).expect("sub"),
    )
    .build()
    .expect("sandbox");
  ok(sandbox.request(Request::Copy {
    from: "/data/sub/report".into(),
    to: "/sub/report".into(),
    recursive: false,
    no_replace: false,
  }));
  assert_eq!(
    std::fs::read(host.path().join("sub/report")).expect("read"),
    data
  );
  let names: Vec<_> = std::fs::read_dir(host.path().join("sub"))
    .expect("list")
    .map(|entry| entry.expect("entry").file_name())
    .collect();
  assert_eq!(names, ["report"], "no copy is left beside it");
}

#[test]
fn a_copy_over_a_file_on_another_mount_replaces_it() {
  let host = tempfile::tempdir().expect("tempdir");
  std::fs::write(host.path().join("old"), b"old contents").expect("write");
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::writable(host.path()).expect("host"))
    .build()
    .expect("sandbox");
  let data = pattern(FILE_READ_CHUNK as usize + 7);
  ok(sandbox.request(write("/new", data.clone())));
  ok(sandbox.request(Request::Copy {
    from: "/new".into(),
    to: "/host/old".into(),
    recursive: false,
    no_replace: false,
  }));
  assert_eq!(std::fs::read(host.path().join("old")).expect("read"), data);
}

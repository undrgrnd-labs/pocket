//! A guest that writes or truncates at a huge offset gets `EFBIG` and leaves
//! the file, and its own offset, as they were.

use pocket_abi::{AttrTarget, Errno, Kernel, MAX_FILE_SIZE, OpenFlags, Request, Whence};
use pocket_sandbox::Sandbox;

#[test]
fn huge_offsets_and_sizes_fail_with_efbig_and_change_nothing() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut root = sandbox.root();
  let fd = root
    .block(Request::Open {
      path: "/f".into(),
      flags: OpenFlags {
        read: true,
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .expect("open")
    .fd()
    .expect("fd");
  root
    .block(Request::Write {
      fd,
      offset: None,
      data: b"abc".to_vec(),
    })
    .expect("write");

  for huge in [MAX_FILE_SIZE + 1, 1 << 40, u64::MAX - 1, u64::MAX] {
    let error = root
      .block(Request::Write {
        fd,
        offset: Some(huge),
        data: b"x".to_vec(),
      })
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write at {huge}");
    let error = root
      .block(Request::SetAttr {
        target: AttrTarget::Fd(fd),
        mode: None,
        atime: None,
        mtime: None,
        size: Some(huge),
      })
      .expect_err("truncate");
    assert_eq!(error.errno, Errno::Efbig, "truncate to {huge}");
  }

  // A descriptor can be sent anywhere, but writing there fails the same way.
  root
    .block(Request::Seek {
      fd,
      whence: Whence::Start,
      delta: i64::MAX,
    })
    .expect("seek");
  let error = root
    .block(Request::Write {
      fd,
      offset: None,
      data: b"x".to_vec(),
    })
    .expect_err("write at the descriptor's offset");
  assert_eq!(error.errno, Errno::Efbig);

  let bytes = root
    .block(Request::Read {
      fd,
      offset: Some(0),
      len: 16,
    })
    .expect("read");
  assert_eq!(bytes.bytes().expect("bytes"), b"abc");
}

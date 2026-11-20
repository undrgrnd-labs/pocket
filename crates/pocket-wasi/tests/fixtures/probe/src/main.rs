use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn kind<T>(result: std::io::Result<T>) -> String {
  match result {
    Ok(_) => "ok".to_owned(),
    Err(error) => format!("{:?}", error.kind()),
  }
}

#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
  fn fd_fdstat_get(fd: u32, out: *mut u8) -> u32;
  fn fd_fdstat_set_flags(fd: u32, flags: u32) -> u32;
}

fn appending(file: &fs::File) -> u16 {
  use std::os::fd::AsRawFd;
  let mut stat = [0u8; 24];
  let fd = u32::try_from(file.as_raw_fd()).unwrap();
  assert_eq!(unsafe { fd_fdstat_get(fd, stat.as_mut_ptr()) }, 0);
  u16::from_le_bytes([stat[2], stat[3]]) & 1
}

fn set_append(file: &fs::File, on: bool) -> u32 {
  use std::os::fd::AsRawFd;
  let fd = u32::try_from(file.as_raw_fd()).unwrap();
  unsafe { fd_fdstat_set_flags(fd, u32::from(on)) }
}

/// O_APPEND from open can't be cleared; append set later can be, and seeks
/// to the end before each write while it's on.
fn append() {
  fs::write("/append.txt", "ab").unwrap();
  let mut opened = fs::OpenOptions::new()
    .append(true)
    .open("/append.txt")
    .unwrap();
  let before = appending(&opened);
  let cleared = set_append(&opened, false);
  println!("{before} {cleared} {}", appending(&opened));
  opened.write_all(b"c").unwrap();
  drop(opened);

  let mut later = fs::OpenOptions::new()
    .write(true)
    .open("/append.txt")
    .unwrap();
  let set = set_append(&later, true);
  println!("{set} {}", appending(&later));
  later.write_all(b"d").unwrap();
  let cleared = set_append(&later, false);
  println!("{cleared} {}", appending(&later));
  later.seek(SeekFrom::Start(0)).unwrap();
  later.write_all(b"X").unwrap();
  drop(later);
  println!("{}", fs::read_to_string("/append.txt").unwrap());
}

fn files() {
  fs::create_dir_all("/work/src").unwrap();
  fs::write("/work/src/a.txt", "alpha").unwrap();
  let mut file = fs::OpenOptions::new()
    .append(true)
    .open("/work/src/a.txt")
    .unwrap();
  file.write_all(b" beta").unwrap();
  drop(file);
  println!("{}", fs::read_to_string("/work/src/a.txt").unwrap());

  fs::rename("/work/src/a.txt", "/work/src/b.txt").unwrap();
  #[allow(deprecated)]
  fs::soft_link("b.txt", "/work/src/link").unwrap();
  let mut names: Vec<String> = fs::read_dir("/work/src")
    .unwrap()
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .collect();
  names.sort();
  println!("{}", names.join(","));

  let metadata = fs::metadata("/work/src/b.txt").unwrap();
  println!(
    "{} {} {}",
    metadata.len(),
    metadata.is_file(),
    metadata.modified().is_ok()
  );
  println!("{}", fs::read_link("/work/src/link").unwrap().display());
  println!("{}", fs::read_to_string("/work/src/link").unwrap());
  println!(
    "{}",
    fs::symlink_metadata("/work/src/link")
      .unwrap()
      .file_type()
      .is_symlink()
  );

  let mut file = fs::File::open("/work/src/b.txt").unwrap();
  file.seek(SeekFrom::Start(6)).unwrap();
  let mut rest = String::new();
  file.read_to_string(&mut rest).unwrap();
  println!("{rest}");

  let mut file = fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open("/work/src/b.txt")
    .unwrap();
  file.set_len(3).unwrap();
  file.seek(SeekFrom::End(0)).unwrap();
  file.write_all(b"!").unwrap();
  drop(file);
  println!("{}", fs::read_to_string("/work/src/b.txt").unwrap());

  println!(
    "{} {} {} {}",
    kind(fs::read("/missing")),
    kind(fs::create_dir("/work/src")),
    kind(fs::remove_dir("/work")),
    kind(fs::read_dir("/work/src/b.txt")),
  );

  for index in 0..300 {
    fs::write(format!("/work/many-{index:03}"), [index as u8]).unwrap();
  }
  println!("{}", fs::read_dir("/work").unwrap().count());

  let large: Vec<u8> = (0..300_000_u32).map(|value| value as u8).collect();
  fs::write("/work/large.bin", &large).unwrap();
  println!("{}", fs::read("/work/large.bin").unwrap() == large);

  fs::write("relative.txt", "cwd").unwrap();
  println!("{}", fs::read_to_string("/relative.txt").unwrap());

  fs::remove_dir_all("/work").unwrap();
  println!("{}", fs::metadata("/work").is_err());
}

fn mounted() {
  println!("{}", fs::read_to_string("/data/input.txt").unwrap().trim());
  println!("{}", kind(fs::write("/data/output.txt", "nope")));
  fs::write("/out.txt", "written").unwrap();
}

fn minimal() {
  println!("{}", fs::read_to_string("/legacy/in.txt").unwrap().trim());
  let mut file = fs::File::create("/legacy/out.txt").unwrap();
  file.write_all(b"first ").unwrap();
  file.write_all(b"second").unwrap();
  drop(file);
  println!("{}", fs::read_to_string("/legacy/out.txt").unwrap());
  println!("{}", kind(fs::read_dir("/legacy")));
  println!("{}", kind(fs::remove_file("/legacy/in.txt")));
  println!(
    "{}",
    kind(fs::rename("/legacy/out.txt", "/legacy/moved.txt"))
  );
}

fn environment() {
  let args: Vec<String> = std::env::args().collect();
  println!("{}", args.join(" "));
  println!("{}", std::env::var("GREETING").unwrap_or_default());
}

fn time() {
  let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
  println!("{}", now.as_secs());
  let start = Instant::now();
  std::thread::sleep(Duration::from_secs(5));
  println!("{}", start.elapsed().as_secs());
  let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
  println!("{}", now.as_secs());
}

fn streams() {
  let mut input = String::new();
  std::io::stdin().read_to_string(&mut input).unwrap();
  println!("stdin={}", input.len());
  eprintln!("to stderr");
}

/// Sleeps between two lines, for a test to unwind it in the sleep.
fn nap() {
  println!("before");
  std::io::stdout().flush().unwrap();
  std::thread::sleep(Duration::from_millis(300));
  println!("after");
}

/// One read of stdin into two buffers: a test fills the first and lets the
/// second wait, so the import has a reply in hand when it's unwound.
fn readv() {
  use std::io::IoSliceMut;
  use std::os::fd::FromRawFd;
  let mut stdin = unsafe { fs::File::from_raw_fd(0) };
  let (mut first, mut second) = ([0u8; 4], [0u8; 64]);
  let read = stdin
    .read_vectored(&mut [IoSliceMut::new(&mut first), IoSliceMut::new(&mut second)])
    .unwrap();
  let mut got = first[..read.min(4)].to_vec();
  got.extend_from_slice(&second[..read.saturating_sub(4)]);
  println!("{read} {}", String::from_utf8_lossy(&got));
  std::mem::forget(stdin);
}

/// Relative paths follow the kernel's working directory, which chdir moves.
fn cwd() {
  println!("{}", std::env::current_dir().unwrap().display());
  println!("{}", fs::read_to_string("note.txt").unwrap());
  println!("{}", fs::read_to_string("../note.txt").unwrap());
  std::env::set_current_dir("inner").unwrap();
  println!("{}", std::env::current_dir().unwrap().display());
  fs::write("made.txt", "here").unwrap();
  println!("{}", kind(std::env::set_current_dir("missing")));
}

fn main() {
  match std::env::args().nth(1).as_deref() {
    Some("files") => files(),
    Some("append") => append(),
    Some("mounted") => mounted(),
    Some("minimal") => minimal(),
    Some("env") => environment(),
    Some("cwd") => cwd(),
    Some("time") => time(),
    Some("streams") => streams(),
    Some("nap") => nap(),
    Some("readv") => readv(),
    Some("exit") => {
      fs::write("/partial.txt", "half done").unwrap();
      std::process::exit(3);
    }
    Some("panic") => panic!("probe failed"),
    Some("spin") => loop {
      std::hint::black_box(0);
    },
    other => {
      eprintln!("unknown probe {other:?}");
      std::process::exit(64);
    }
  }
  let _ = ErrorKind::NotFound;
}

//! Checks how much of a POSIX file system a VFS provides, and writes the
//! answer to `REPORT.md`.
//!
//! A [`Subject`] is a VFS to test, given as a [`Backend`] that mounts it.
//! [`check`] runs every case in [`CASES`] against it and returns a [`Report`]:
//! each case is a few steps of JavaScript run through `node:fs` in the Wasm
//! `QuickJS` engine ([`WasmRunner`]), against the VFS mounted at [`MOUNT`] in a
//! sandbox. The cases are grouped into [`Level`]s, and a subject meets a level
//! when it passes every case at that level and below. A subject that answers
//! an operation with `ENOSYS`, `EROFS`, `EXDEV`, `ENOTSUP` or `EOPNOTSUPP` is
//! reported as not supporting it rather than as broken. [`render`] turns the
//! reports into Markdown. The subjects themselves are listed in
//! `tests/pressure.rs`, which checks `REPORT.md` against a fresh render and
//! rewrites it when run with `POCKET_BLESS=1`.

mod cases;

use std::fmt::{self, Write};
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use pocket_abi::Runner;
use pocket_abi::{Exit, MountCaps, MountFeatures, SysError, SysResult, Writes, mode};
use pocket_sandbox::{MemoryManifests, Run, Sandbox};
use pocket_vfs::{MemoryStore, Txn};
use pocket_wasmtime::WasmRunner;

pub use cases::CASES;

/// Where each case's VFS is mounted in the sandbox.
pub const MOUNT: &str = "/vfs";

/// How much of a file system a VFS provides. Each level includes the ones
/// below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
  /// Whole files in known directories.
  Minimal,
  /// Directory-like stores: listing, renames, offset I/O and POSIX errors.
  Basic,
  /// A POSIX file system: links, modes, times, directory renames.
  Full,
}

impl Level {
  /// Every level, lowest first.
  pub const ALL: [Self; 3] = [Self::Minimal, Self::Basic, Self::Full];

  /// The level's name, as the report prints it.
  pub fn name(self) -> &'static str {
    match self {
      Self::Minimal => "Minimal",
      Self::Basic => "Basic",
      Self::Full => "Full",
    }
  }

  /// What the level asks of a VFS, in a sentence for the report.
  pub fn summary(self) -> &'static str {
    match self {
      Self::Minimal => {
        "Whole files in known directories: create, overwrite, read, stat, and ENOENT for missing files. A get/put store with declared directories meets it."
      }
      Self::Basic => {
        "Directory-like stores: listing, mkdir and removal, file renames, appends, reads and writes at offsets through descriptors, truncation, POSIX error codes, and behavior that matches the declared MountCaps across abort, commit and restore. An object store with list and delete, or a local directory, meets it."
      }
      Self::Full => {
        "A POSIX file system: symlinks, hard links, modes, times, directory renames, exclusive create, unlinked-but-open files, stable inode numbers, realpath, case-sensitive and Unicode names."
      }
    }
  }
}

impl fmt::Display for Level {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.name())
  }
}

/// One step of a [`Case`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
  /// Runs the JavaScript body in the engine. It can call the helpers the
  /// prelude defines (`fs`, `root`, `p`, `text`, `names`, `same`, `fails`,
  /// `check`, `staged` and `publishes`) and
  /// read `caps` and `features`, the subject's [`MountCaps`] and
  /// [`MountFeatures`]. Throwing fails the case; an error with an
  /// unsupported code marks the operation unsupported.
  Js(&'static str),
  /// Commits the sandbox.
  Commit,
  /// Rolls every mount back to its last commit.
  Abort,
  /// Builds a fresh sandbox over the same root and manifests, mounting the
  /// subject again through [`Backend::mount`], as after a restart.
  Restore,
}

/// One check of a VFS's behavior.
#[derive(Debug, Clone, Copy)]
pub struct Case {
  /// A stable name, `level.topic`, that [`Report::outcome`] looks up.
  pub id: &'static str,
  /// The level this case belongs to.
  pub level: Level,
  /// What the case checks, in a few words.
  pub title: &'static str,
  /// Whether the case writes to the VFS, so a read-only subject isn't asked
  /// to run it.
  pub writes: bool,
  /// Files created, as `(path, contents)` under [`MOUNT`], before the steps
  /// run. A [`Backend`] that can [seed](Backend::seed) them does; otherwise
  /// they are written through the sandbox and committed.
  pub fixtures: &'static [(&'static str, &'static str)],
  /// What the case does, in order.
  pub steps: &'static [Step],
}

/// How a subject did on a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
  /// Every step ran and none failed.
  Pass,
  /// The VFS reported an operation as unsupported, with its errno name.
  Unsupported { code: String, message: String },
  /// The VFS misbehaved: the case failed with the message.
  Fail(String),
  /// A case that writes, run against a read-only mount.
  NotApplicable,
  /// The case couldn't be set up, for the reason given.
  Skipped(String),
}

impl Outcome {
  /// Whether this outcome counts toward meeting a level: a pass, or a case
  /// that doesn't apply.
  pub fn counts(&self) -> bool {
    matches!(self, Self::Pass | Self::NotApplicable)
  }

  fn symbol(&self) -> &'static str {
    match self {
      Self::Pass => "✅",
      Self::Unsupported { .. } => "➖",
      Self::Fail(_) => "❌",
      Self::NotApplicable => "n/a",
      Self::Skipped(_) => "⏭",
    }
  }
}

/// A VFS under test.
pub trait Backend {
  /// A new mount of the VFS, over the state earlier mounts left. Each case
  /// mounts it more than once when it restores.
  fn mount(&self) -> SysResult<Arc<dyn Txn>>;

  /// Creates `path` with `data` directly in the store, without going
  /// through the sandbox, and returns whether it did. A store that can't
  /// (the default) has its fixtures written through the sandbox instead.
  fn seed(&self, _path: &str, _data: &[u8]) -> SysResult<bool> {
    Ok(false)
  }
}

/// A named VFS to check, with a way to make a fresh [`Backend`] for it.
pub struct Subject {
  /// The name the report uses for it.
  pub name: String,
  /// A sentence for the report on what it is and how it's set up.
  pub description: String,
  /// Makes a backend with no state, once per case, concurrently.
  pub backend: Box<dyn Fn() -> Box<dyn Backend> + Send + Sync>,
}

impl fmt::Debug for Subject {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Subject")
      .field("name", &self.name)
      .finish_non_exhaustive()
  }
}

impl Subject {
  /// A subject called `name`, whose backends `backend` makes.
  pub fn new(
    name: impl Into<String>,
    description: impl Into<String>,
    backend: impl Fn() -> Box<dyn Backend> + Send + Sync + 'static,
  ) -> Self {
    Self {
      name: name.into(),
      description: description.into(),
      backend: Box::new(backend),
    }
  }
}

/// What [`check`] found out about one [`Subject`].
#[derive(Debug, Clone)]
pub struct Report {
  /// The subject's name.
  pub subject: String,
  /// The subject's description.
  pub description: String,
  /// What the mount declares about its writes, reads and merging.
  pub caps: MountCaps,
  /// The optional operations the mount declares.
  pub features: MountFeatures,
  /// Every case in [`CASES`], in order, with its outcome.
  pub results: Vec<(Case, Outcome)>,
}

impl Report {
  /// The highest [`Level`] the subject meets, or `None` if it doesn't meet
  /// even the lowest. Every case at a level and below must [count](Outcome::counts),
  /// and a level with no case that applies isn't met.
  pub fn level(&self) -> Option<Level> {
    Level::ALL
      .into_iter()
      .take_while(|level| {
        let mut cases = self
          .results
          .iter()
          .filter(|(case, _)| case.level == *level)
          .map(|(_, outcome)| outcome)
          .peekable();
        let applies = self.results.iter().any(|(case, outcome)| {
          case.level == *level && *outcome != Outcome::NotApplicable
        });
        applies && cases.all(Outcome::counts)
      })
      .last()
  }

  /// Whether the mount is read-only.
  pub fn read_only(&self) -> bool {
    self.caps.writes == Writes::ReadOnly
  }

  /// The outcome of the case whose [`id`](Case::id) is `id`.
  pub fn outcome(&self, id: &str) -> Option<&Outcome> {
    self
      .results
      .iter()
      .find(|(case, _)| case.id == id)
      .map(|(_, outcome)| outcome)
  }

  fn tally(&self, level: Level) -> (usize, usize) {
    let cases: Vec<&Outcome> = self
      .results
      .iter()
      .filter(|(case, outcome)| case.level == level && *outcome != Outcome::NotApplicable)
      .map(|(_, outcome)| outcome)
      .collect();
    (
      cases
        .iter()
        .filter(|outcome| ***outcome == Outcome::Pass)
        .count(),
      cases.len(),
    )
  }

  /// [`level`](Self::level) as the report prints it, with "(read-only)" for
  /// a read-only mount and "Below minimal" for none.
  pub fn level_label(&self) -> String {
    let level = self.level().map_or_else(
      || "Below minimal".to_owned(),
      |level| level.name().to_owned(),
    );
    if self.read_only() {
      format!("{level} (read-only)")
    } else {
      level
    }
  }
}

/// Runs every case in [`CASES`] against `subject`, several at once. It fails
/// only if the subject can't be mounted at all; a case that can't be run is
/// [skipped](Outcome::Skipped).
pub fn check(subject: &Subject) -> SysResult<Report> {
  let probe = (subject.backend)().mount()?;
  let caps = probe.caps();
  let features = probe.features();
  drop(probe);
  let outcome = |case: &Case| {
    if case.writes && caps.writes == Writes::ReadOnly {
      Outcome::NotApplicable
    } else {
      run_case(subject, case, caps, features)
    }
  };
  // A case on disk spends most of its time waiting for the file system, and
  // waits far longer when other processes keep the disk busy.
  let next = AtomicUsize::new(0);
  let threads = thread::available_parallelism()
    .map_or(1, NonZero::get)
    .min(CASES.len());
  let mut outcomes: Vec<_> = thread::scope(|scope| {
    let workers: Vec<_> = (0..threads)
      .map(|_| {
        scope.spawn(|| {
          let mut outcomes = Vec::new();
          loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(case) = CASES.get(index) else {
              break outcomes;
            };
            outcomes.push((index, outcome(case)));
          }
        })
      })
      .collect();
    workers
      .into_iter()
      .flat_map(|worker| {
        worker
          .join()
          .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
      })
      .collect()
  });
  outcomes.sort_by_key(|(index, _)| *index);
  let results = CASES
    .iter()
    .copied()
    .zip(outcomes.into_iter().map(|(_, outcome)| outcome))
    .collect();
  Ok(Report {
    subject: subject.name.clone(),
    description: subject.description.clone(),
    caps,
    features,
    results,
  })
}

struct Harness {
  backend: Box<dyn Backend>,
  root: MemoryStore,
  manifests: MemoryManifests,
  sandbox: Sandbox,
}

impl Harness {
  fn new(backend: Box<dyn Backend>) -> SysResult<Self> {
    let root = MemoryStore::default();
    let manifests = MemoryManifests::new("conformance");
    let sandbox = build(backend.as_ref(), &root, &manifests)?;
    Ok(Self {
      backend,
      root,
      manifests,
      sandbox,
    })
  }

  fn restore(&mut self) -> SysResult<()> {
    self.sandbox = build(self.backend.as_ref(), &self.root, &self.manifests)?;
    Ok(())
  }

  fn seed(
    backend: &dyn Backend,
    fixtures: &[(&'static str, &'static str)],
  ) -> SysResult<Vec<(&'static str, &'static str)>> {
    let mut remaining = Vec::new();
    for (path, contents) in fixtures {
      if !backend.seed(path, contents.as_bytes())? {
        remaining.push((*path, *contents));
      }
    }
    Ok(remaining)
  }

  fn write_fixtures(&self, fixtures: &[(&str, &str)]) -> SysResult<()> {
    for (path, contents) in fixtures {
      let full = format!("{MOUNT}/{path}");
      if let Some((parent, _)) = full.rsplit_once('/')
        && parent != MOUNT
      {
        self.sandbox.mkdir_all(parent)?;
      }
      self
        .sandbox
        .write_file(&full, contents.as_bytes(), mode::FILE)?;
    }
    if !fixtures.is_empty() {
      self.sandbox.commit()?;
    }
    Ok(())
  }
}

fn build(
  backend: &dyn Backend,
  root: &MemoryStore,
  manifests: &MemoryManifests,
) -> SysResult<Sandbox> {
  Sandbox::builder()
    .root(root.open())
    .mount_shared(MOUNT, backend.mount()?)
    .manifests(manifests.clone())
    .build()
}

fn run_case(
  subject: &Subject,
  case: &Case,
  caps: MountCaps,
  features: MountFeatures,
) -> Outcome {
  let backend = (subject.backend)();
  let remaining = match Harness::seed(backend.as_ref(), case.fixtures) {
    Ok(remaining) => remaining,
    Err(error) => {
      return Outcome::Skipped(format!("fixtures could not be created: {error}"));
    }
  };
  let mut harness = match Harness::new(backend) {
    Ok(harness) => harness,
    Err(error) => {
      return Outcome::Skipped(format!("the mount could not be built: {error}"));
    }
  };
  if let Err(error) = harness.write_fixtures(&remaining) {
    return Outcome::Skipped(format!("fixtures could not be created: {error}"));
  }
  let caps = serde_json::to_string(&caps).expect("plain data encodes as JSON");
  let features = serde_json::to_string(&features).expect("plain data encodes as JSON");
  for step in case.steps {
    let result = match step {
      Step::Js(body) => javascript(&harness.sandbox, body, &caps, &features),
      Step::Commit => harness.sandbox.commit().map(|_| ()).map_err(sys),
      Step::Abort => harness.sandbox.abort().map_err(sys),
      Step::Restore => harness.restore().map_err(sys),
    };
    if let Err(outcome) = result {
      return outcome;
    }
  }
  Outcome::Pass
}

const UNSUPPORTED: [&str; 5] = ["ENOSYS", "EROFS", "EXDEV", "ENOTSUP", "EOPNOTSUPP"];

fn classify(code: Option<&str>, message: String) -> Outcome {
  match code {
    Some(code) if UNSUPPORTED.contains(&code) => Outcome::Unsupported {
      code: code.to_owned(),
      message,
    },
    Some(code) => Outcome::Fail(format!("{code}: {message}")),
    None => Outcome::Fail(message),
  }
}

fn sys(error: SysError) -> Outcome {
  classify(Some(error.errno.name()), error.message)
}

const PRELUDE: &str = r#"
const fs = await import("node:fs");
const root = "/vfs";
const UNSUPPORTED = ["ENOSYS", "EROFS", "EXDEV", "ENOTSUP", "EOPNOTSUPP"];
const p = (name) => `${root}/${name}`;
const text = (name) => fs.readFileSync(p(name), "utf8");
const names = (name) => fs.readdirSync(p(name)).sort();
const staged = caps.writes.class === "staged";
const publishes = staged && caps.writes.publish !== "discard";
function check(condition, message) {
  if (!condition) throw new Error(message);
}
function same(actual, expected, what) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`${what}: expected ${e}, got ${a}`);
}
function fails(code, attempt, what) {
  try {
    attempt();
  } catch (error) {
    if (error.code === code) return;
    if (UNSUPPORTED.includes(error.code)) throw error;
    const err = new Error(`${what}: expected ${code}, got ${error.code ?? error.message}`);
    err.code = error.code === undefined ? undefined : `wrong-${error.code}`;
    throw err;
  }
  throw new Error(`${what}: expected ${code}, but it succeeded`);
}
"#;

fn javascript(
  sandbox: &Sandbox,
  body: &str,
  caps: &str,
  features: &str,
) -> Result<(), Outcome> {
  let source = format!(
    "const caps = {caps};\nconst features = {features};\n{PRELUDE}\nlet outcome;\ntry {{\n  await (async () => {{\n{body}\n  }})();\n  outcome = \"pass\";\n}} catch (error) {{\n  outcome = JSON.stringify({{ code: error?.code ?? null, message: String(error?.message ?? error) }});\n}}\noutcome;\n"
  );
  let mut runner = WasmRunner::new(Box::new(sandbox.root()))
    .map_err(|error| Outcome::Fail(format!("the engine did not start: {error}")))?;
  runner
    .start(&source)
    .map_err(|error| Outcome::Fail(format!("the case did not compile: {error}")))?;
  let exit = match sandbox.root().run(&mut runner) {
    Ok(Run::Exited(exit)) => exit,
    Ok(Run::Held(_)) => return Err(Outcome::Fail("a call was held".to_owned())),
    Err(error) => return Err(Outcome::Fail(format!("the engine failed: {error}"))),
  };
  let output = match exit {
    Exit::Done(output) => output,
    Exit::Failed(message) => return Err(Outcome::Fail(message)),
  };
  let value: String = serde_json::from_str(&output).unwrap_or(output);
  if value == "pass" {
    return Ok(());
  }
  let failure: serde_json::Value = serde_json::from_str(&value).unwrap_or_default();
  let code = failure.get("code").and_then(serde_json::Value::as_str);
  let message = failure
    .get("message")
    .and_then(serde_json::Value::as_str)
    .unwrap_or(&value)
    .to_owned();
  Err(classify(code, message))
}

fn describe_caps(caps: MountCaps) -> String {
  let writes = match caps.writes {
    Writes::ReadOnly => "read-only".to_owned(),
    Writes::Staged { publish } => format!("staged ({publish:?})").to_lowercase(),
    Writes::Immediate { idempotent: true } => "immediate (idempotent)".to_owned(),
    Writes::Immediate { idempotent: false } => "immediate".to_owned(),
  };
  format!("{writes}, {:?} reads", caps.reads).to_lowercase()
}

fn escape(text: &str) -> String {
  text.replace('|', "\\|").replace('\n', " ")
}

/// The Markdown report for `reports`: the levels, a summary table, what each
/// subject doesn't support, and every case's outcome for each subject.
pub fn render(reports: &[Report]) -> String {
  let mut out = String::new();
  let _ = writeln!(out, "# VFS conformance report\n");
  let _ = writeln!(
    out,
    "Generated by `cargo test -p pocket-conformance`. Each case runs as JavaScript in QuickJS through `node:fs`, against the VFS mounted at `{MOUNT}`. Regenerate with `POCKET_BLESS=1 cargo test -p pocket-conformance`.\n"
  );
  let _ = writeln!(out, "## Levels\n");
  for level in Level::ALL {
    let _ = writeln!(out, "- **{level}.** {}", level.summary());
  }
  let _ = writeln!(
    out,
    "\nA VFS meets a level when every case at that level and below passes. ➖ means the VFS reported the operation as unsupported (`ENOSYS`, `EROFS`, `EXDEV`), ❌ means it misbehaved, and n/a means a write case on a read-only mount.\n"
  );

  let _ = writeln!(out, "## Summary\n");
  let _ = write!(out, "| VFS | Writes | Level |");
  for level in Level::ALL {
    let _ = write!(out, " {level} |");
  }
  let _ = writeln!(out);
  let _ = writeln!(
    out,
    "| --- | --- | --- |{}",
    " --- |".repeat(Level::ALL.len())
  );
  for report in reports {
    let _ = write!(
      out,
      "| `{}` | {} | **{}** |",
      report.subject,
      describe_caps(report.caps),
      report.level_label()
    );
    for level in Level::ALL {
      let (passed, total) = report.tally(level);
      let _ = write!(out, " {passed}/{total} |");
    }
    let _ = writeln!(out);
  }

  let _ = writeln!(out, "\n## What each VFS does not support\n");
  for report in reports {
    let _ = writeln!(out, "### `{}`\n", report.subject);
    let _ = writeln!(out, "{}\n", report.description);
    let gaps: Vec<_> = report
      .results
      .iter()
      .filter(|(_, outcome)| !outcome.counts())
      .collect();
    if gaps.is_empty() {
      let _ = writeln!(out, "Every case passes.\n");
      continue;
    }
    for (case, outcome) in gaps {
      let detail = match outcome {
        Outcome::Unsupported { code, message } => {
          format!("unsupported, `{code}`: {message}")
        }
        Outcome::Fail(message) => format!("fails: {message}"),
        Outcome::Skipped(message) => format!("skipped: {message}"),
        Outcome::Pass | Outcome::NotApplicable => String::new(),
      };
      let _ = writeln!(
        out,
        "- {} `{}` ({}): {}",
        outcome.symbol(),
        case.id,
        case.title,
        escape(&detail)
      );
    }
    let _ = writeln!(out);
  }

  let _ = writeln!(out, "## Case matrix\n");
  let _ = write!(out, "| Case | Level |");
  for report in reports {
    let _ = write!(out, " `{}` |", report.subject);
  }
  let _ = writeln!(out);
  let _ = writeln!(out, "| --- | --- |{}", " --- |".repeat(reports.len()));
  for case in CASES {
    let _ = write!(out, "| `{}` {} | {} |", case.id, case.title, case.level);
    for report in reports {
      let symbol = report.outcome(case.id).map_or("", Outcome::symbol);
      let _ = write!(out, " {symbol} |");
    }
    let _ = writeln!(out);
  }
  out
}

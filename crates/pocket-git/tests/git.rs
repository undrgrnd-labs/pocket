//! The git mount end to end, through a sandbox. The real `git` command line
//! is the independent check: it makes the commits the mount reads, and reads
//! back the ones the mount writes.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pocket_abi::{
  Errno, Kind, OpenFlags, RemoveKind, Reply, Request, SysError, SysResult,
};
use pocket_git::GitStore;
use pocket_sandbox::{
  Manifest, Manifests, MemoryManifests, OutboxEntry, ProcessImage, Sandbox,
};
use pocket_vfs::{FileSystem, Txn, Version};
use serde_json::{Value, json};

const MAIN: &str = "refs/heads/main";

fn git(repo: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(args)
    .env("GIT_AUTHOR_NAME", "Seed")
    .env("GIT_AUTHOR_EMAIL", "seed@example.com")
    .env("GIT_COMMITTER_NAME", "Seed")
    .env("GIT_COMMITTER_EMAIL", "seed@example.com")
    .output()
    .expect("run git");
  assert!(
    output.status.success(),
    "git {args:?}: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout)
    .expect("utf-8")
    .trim_end()
    .to_owned()
}

/// A repository on `main` with one commit, made by git itself: `src/` holds
/// a small program and `pkg0/` through `pkg9/` hold a file each.
fn seeded() -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("tempdir");
  let repo = dir.path();
  git(repo, &["init", "-q", "-b", "main"]);
  std::fs::create_dir_all(repo.join("src")).expect("mkdir");
  std::fs::write(
    repo.join("src/main.rs"),
    "fn main() {\n  one();\n  two();\n  three();\n  four();\n  five();\n}\n",
  )
  .expect("write");
  for index in 0..10 {
    let package = repo.join(format!("pkg{index}"));
    std::fs::create_dir_all(&package).expect("mkdir");
    std::fs::write(package.join("lib.rs"), format!("// package {index}\n"))
      .expect("write");
  }
  git(repo, &["add", "."]);
  git(repo, &["commit", "-q", "-m", "Seed"]);
  dir
}

fn sandbox(git: pocket_git::Git, manifests: &MemoryManifests) -> Sandbox {
  Sandbox::builder()
    .root(pocket_vfs::Memory::transient())
    .mount("/repo", git)
    .cwd("/repo")
    .manifests(manifests.clone())
    .build()
    .expect("sandbox")
}

fn read(sandbox: &Sandbox, path: &str) -> SysResult<String> {
  sandbox
    .read_file(path)
    .map(|bytes| String::from_utf8(bytes).expect("utf-8"))
}

fn write(sandbox: &Sandbox, path: &str, data: &str) {
  sandbox
    .write_file(path, data.as_bytes(), 0o644)
    .unwrap_or_else(|error| panic!("writing {path}: {error}"));
}

fn control(sandbox: &Sandbox, name: &str, value: Option<Value>) -> SysResult<Value> {
  sandbox
    .request(Request::Control {
      path: "/repo".into(),
      name: name.to_owned(),
      value,
    })
    .map(|reply| match reply {
      Reply::Json(value) => value,
      other => panic!("expected json, got {other:?}"),
    })
}

/// The commit the sandbox's last commit recorded for `/repo`.
fn committed(sandbox: &Sandbox) -> String {
  let manifest = sandbox.commit().expect("commit");
  manifest
    .version("/repo")
    .expect("a version for /repo")
    .0
    .clone()
}

fn edit_line(source: &str, line: usize, text: &str) -> String {
  source
    .lines()
    .enumerate()
    .map(|(index, current)| {
      if index == line {
        format!("{text}\n")
      } else {
        format!("{current}\n")
      }
    })
    .collect()
}

#[test]
fn reading_one_file_loads_only_the_objects_on_its_path() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let sandbox = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  assert_eq!(store.objects_read(), 0, "mounting reads nothing");

  let source = read(&sandbox, "/repo/src/main.rs").expect("read");
  assert!(source.starts_with("fn main()"), "{source}");
  // The root tree, src/'s tree and the blob: none of the ten packages.
  assert_eq!(store.objects_read(), 3);

  let listing = sandbox
    .request(Request::Readdir {
      path: "/repo".into(),
      cursor: None,
      limit: 64,
    })
    .expect("readdir");
  let Reply::Entries { entries, .. } = listing else {
    panic!("expected entries");
  };
  assert_eq!(entries.len(), 11);
  assert_eq!(store.objects_read(), 3, "listing the root reads no subtree");
}

#[test]
fn a_sandbox_commit_is_a_git_commit() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let main = git(repo.path(), &["rev-parse", "main"]);
  let sandbox = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  assert_eq!(control(&sandbox, "git.base", None), Ok(json!(main)));

  sandbox
    .request(Request::Mkdir {
      path: "/repo/docs".into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
  write(&sandbox, "/repo/docs/notes.md", "# Notes\n");
  control(&sandbox, "git.message", Some(json!("Add notes"))).expect("message");
  control(
    &sandbox,
    "git.author",
    Some(json!({ "name": "Ada", "email": "ada@example.com" })),
  )
  .expect("author");
  let commit = committed(&sandbox);

  let repo = repo.path();
  assert_eq!(git(repo, &["show", "-s", "--format=%P", &commit]), main);
  assert_eq!(
    git(repo, &["show", "-s", "--format=%an <%ae>%n%s", &commit]),
    "Ada <ada@example.com>\nAdd notes"
  );
  assert_eq!(
    git(repo, &["show", &format!("{commit}:docs/notes.md")]),
    "# Notes"
  );
  // Untouched directories keep their tree ids: nothing was rewritten.
  assert_eq!(
    git(repo, &["rev-parse", &format!("{commit}:pkg3")]),
    git(repo, &["rev-parse", "main:pkg3"])
  );
  git(repo, &["fsck", "--strict"]);
  // The message was for that commit only.
  assert_eq!(control(&sandbox, "git.message", None), Ok(Value::Null));
  assert_eq!(control(&sandbox, "git.base", None), Ok(json!(commit)));
}

#[test]
fn a_restored_sandbox_sees_its_committed_files_and_modes() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let manifests = MemoryManifests::default();
  let first = sandbox(store.branch(MAIN).expect("main"), &manifests);
  write(&first, "/repo/run.sh", "#!/bin/sh\necho hi\n");
  first
    .request(Request::SetAttr {
      target: pocket_abi::AttrTarget::Path {
        path: "/repo/run.sh".into(),
        follow: true,
      },
      mode: Some(0o755),
      atime: None,
      mtime: None,
      size: None,
    })
    .expect("chmod");
  first
    .request(Request::Symlink {
      target: "run.sh".to_owned(),
      path: "/repo/start".into(),
    })
    .expect("symlink");
  first
    .request(Request::Remove {
      path: "/repo/pkg9".into(),
      kind: RemoveKind::Recursive,
    })
    .expect("remove");
  let commit = committed(&first);
  let tree = git(repo.path(), &["ls-tree", &commit]);
  assert!(tree.contains("100755 blob"), "{tree}");
  assert!(tree.contains("120000 blob"), "{tree}");
  assert!(!tree.contains("pkg9"), "{tree}");

  let restored = sandbox(store.open_empty(), &manifests);
  assert_eq!(
    read(&restored, "/repo/run.sh").as_deref(),
    Ok("#!/bin/sh\necho hi\n")
  );
  assert_eq!(
    read(&restored, "/repo/start").as_deref(),
    Ok("#!/bin/sh\necho hi\n")
  );
  let mode = restored
    .request(Request::Stat {
      path: "/repo/run.sh".into(),
      follow: true,
    })
    .and_then(Reply::metadata)
    .expect("stat")
    .mode;
  assert_eq!(mode & 0o777, 0o755);
  assert_eq!(
    read(&restored, "/repo/pkg9/lib.rs").map_err(|error| error.errno),
    Err(Errno::Enoent)
  );
}

#[test]
fn commits_from_the_same_version_merge_line_by_line() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let trunk = MemoryManifests::default();
  let left = sandbox(store.branch(MAIN).expect("main"), &trunk);
  let right = sandbox(store.branch(MAIN).expect("main"), &trunk);
  let source = read(&left, "/repo/src/main.rs").expect("read");

  write(
    &left,
    "/repo/src/main.rs",
    &edit_line(&source, 1, "  uno();"),
  );
  write(
    &right,
    "/repo/src/main.rs",
    &edit_line(&source, 5, "  cinco();"),
  );
  write(&right, "/repo/README.md", "right\n");
  let first = committed(&left);
  let merged = committed(&right);

  let repo = repo.path();
  let result = git(repo, &["show", &format!("{merged}:src/main.rs")]);
  assert!(
    result.contains("uno();") && result.contains("cinco();"),
    "{result}"
  );
  assert!(result.contains("three();"), "{result}");
  assert_eq!(
    git(repo, &["show", &format!("{merged}:README.md")]),
    "right"
  );
  let parents = git(repo, &["show", "-s", "--format=%P", &merged]);
  assert!(parents.starts_with(&first), "{parents}");
  assert_eq!(parents.split(' ').count(), 2, "{parents}");
  // The right sandbox's tree now is the merge.
  let reread = read(&right, "/repo/src/main.rs").expect("reread");
  assert!(reread.contains("uno();"), "{reread}");
}

#[test]
fn overlapping_edits_fail_naming_the_file() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let trunk = MemoryManifests::default();
  let left = sandbox(store.branch(MAIN).expect("main"), &trunk);
  let right = sandbox(store.branch(MAIN).expect("main"), &trunk);
  let source = read(&left, "/repo/src/main.rs").expect("read");

  write(
    &left,
    "/repo/src/main.rs",
    &edit_line(&source, 3, "  left();"),
  );
  write(
    &right,
    "/repo/src/main.rs",
    &edit_line(&source, 3, "  right();"),
  );
  committed(&left);
  let error = right.commit().expect_err("a conflict");
  assert_eq!(error.errno, Errno::Estale, "{error}");
  assert!(error.message.contains("src/main.rs"), "{error}");
}

#[test]
fn agents_land_their_work_on_a_shared_branch() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let original = git(repo.path(), &["rev-parse", "main"]);
  // Each agent commits on its own line, then lands on main.
  let alice = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let bob = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let source = read(&alice, "/repo/src/main.rs").expect("read");
  write(
    &alice,
    "/repo/src/main.rs",
    &edit_line(&source, 2, "  dos();"),
  );
  write(&bob, "/repo/pkg0/lib.rs", "// package zero\n");
  let alices = committed(&alice);
  committed(&bob);
  assert_eq!(
    git(repo.path(), &["rev-parse", "main"]),
    original,
    "committing doesn't land"
  );

  let landed = control(&alice, "git.land", Some(json!(MAIN))).expect("alice lands");
  assert_eq!(landed, json!(alices), "the first landing fast-forwards");
  let merged = control(&bob, "git.land", Some(json!(MAIN))).expect("bob lands");
  let merged = merged.as_str().expect("a commit id").to_owned();

  let repo = repo.path();
  assert_eq!(git(repo, &["rev-parse", "main"]), merged);
  assert_eq!(
    git(repo, &["show", "-s", "--format=%P", &merged])
      .split(' ')
      .count(),
    2
  );
  assert!(git(repo, &["show", &format!("{merged}:src/main.rs")]).contains("dos();"));
  assert_eq!(
    git(repo, &["show", &format!("{merged}:pkg0/lib.rs")]),
    "// package zero"
  );
  // Landing again changes nothing.
  assert_eq!(
    control(&bob, "git.land", Some(json!(MAIN))),
    Ok(json!(merged))
  );
  git(repo, &["fsck", "--strict"]);
}

#[test]
fn a_conflicting_landing_leaves_the_branch_alone() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let alice = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let bob = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  write(&alice, "/repo/pkg1/lib.rs", "// alice\n");
  write(&bob, "/repo/pkg1/lib.rs", "// bob\n");
  committed(&alice);
  committed(&bob);
  let landed = control(&alice, "git.land", Some(json!(MAIN))).expect("alice lands");

  let error = control(&bob, "git.land", Some(json!(MAIN))).expect_err("a conflict");
  assert_eq!(error.errno, Errno::Estale, "{error}");
  assert!(error.message.contains("pkg1/lib.rs"), "{error}");
  assert_eq!(json!(git(repo.path(), &["rev-parse", "main"])), landed);
}

#[test]
fn landing_creates_a_missing_branch() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let sandbox = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  write(&sandbox, "/repo/feature.txt", "new\n");
  let commit = committed(&sandbox);
  assert_eq!(
    control(&sandbox, "git.land", Some(json!("refs/heads/feature"))),
    Ok(json!(commit))
  );
  assert_eq!(
    store.reference("refs/heads/feature").expect("reference"),
    Some(Version(commit))
  );
}

#[test]
fn a_new_repository_starts_empty() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  assert_eq!(store.reference(MAIN).expect("reference"), None);
  let sandbox = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  assert_eq!(control(&sandbox, "git.base", None), Ok(Value::Null));
  write(&sandbox, "/repo/first.txt", "first\n");
  let commit = committed(&sandbox);
  control(&sandbox, "git.land", Some(json!(MAIN))).expect("land");
  assert_eq!(git(dir.path(), &["log", "--format=%H", "main"]), commit);
  assert_eq!(git(dir.path(), &["show", "main:first.txt"]), "first");
}

#[test]
fn controls_reject_what_they_cannot_do() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let sandbox = sandbox(store.open_empty(), &MemoryManifests::default());
  let errno = |name: &str, value: Option<Value>| {
    control(&sandbox, name, value).map_err(|error: SysError| error.errno)
  };
  assert_eq!(
    errno("git.land", Some(json!(MAIN))),
    Err(Errno::Einval),
    "nothing committed"
  );
  assert_eq!(errno("git.land", None), Err(Errno::Einval));
  assert_eq!(errno("git.base", Some(json!("x"))), Err(Errno::Einval));
  assert_eq!(errno("git.message", Some(json!(3))), Err(Errno::Einval));
  assert_eq!(
    errno("git.author", Some(json!({ "name": "only" }))),
    Err(Errno::Einval)
  );
  assert_eq!(errno("git.push", None), Err(Errno::Enosys));
}

#[test]
fn an_unchanged_tree_commits_as_its_base() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let main = git(repo.path(), &["rev-parse", "main"]);
  let git_tree = store.branch(MAIN).expect("main");
  assert_eq!(git_tree.base().map(|version| version.0), Some(main.clone()));
  let sandbox = sandbox(git_tree, &MemoryManifests::default());
  read(&sandbox, "/repo/src/main.rs").expect("read");
  assert_eq!(committed(&sandbox), main);
}

/// Every object in the repository, as `git cat-file` lists them.
fn objects(repo: &Path) -> String {
  git(repo, &["cat-file", "--batch-all-objects", "--batch-check"])
}

#[test]
fn an_empty_tree_with_no_base_commits_nothing() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  let git_tree = store.branch(MAIN).expect("main");
  assert_eq!(git_tree.base(), None);
  let pocket_vfs::Op::Ready(staged) = git_tree.stage() else {
    panic!("a git tree stages at once");
  };
  assert_eq!(staged.expect("stage"), None, "nothing to stage");

  let sandbox = sandbox(git_tree, &MemoryManifests::default());
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.version("/repo"), None);
  let again = sandbox.commit().expect("commit again");
  assert_eq!(again.version("/repo"), None);
  assert_eq!(objects(dir.path()), "", "no commit, tree or blob written");
  assert_eq!(control(&sandbox, "git.base", None), Ok(Value::Null));
  let error = control(&sandbox, "git.land", Some(json!(MAIN))).expect_err("land");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  assert_eq!(store.reference(MAIN).expect("reference"), None);

  write(&sandbox, "/repo/first.txt", "first\n");
  let commit = committed(&sandbox);
  assert_eq!(git(dir.path(), &["show", "-s", "--format=%P", &commit]), "");
  assert_eq!(control(&sandbox, "git.base", None), Ok(json!(commit)));
}

#[test]
fn writes_that_leave_a_base_less_tree_empty_commit_nothing() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  let sandbox = sandbox(store.open_empty(), &MemoryManifests::default());
  write(&sandbox, "/repo/gone.txt", "gone\n");
  sandbox
    .request(Request::Remove {
      path: "/repo/gone.txt".into(),
      kind: RemoveKind::File,
    })
    .expect("unlink");
  sandbox
    .request(Request::Mkdir {
      path: "/repo/empty".into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.version("/repo"), None);
  let objects = objects(dir.path());
  assert!(!objects.contains(" commit "), "{objects}");
}

#[test]
fn an_empty_tree_keeps_the_version_another_sandbox_committed() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  let trunk = MemoryManifests::default();
  let left = sandbox(store.branch(MAIN).expect("main"), &trunk);
  let right = sandbox(store.branch(MAIN).expect("main"), &trunk);
  write(&left, "/repo/left.txt", "left\n");
  let first = committed(&left);
  assert_eq!(committed(&right), first, "nothing to commit keeps left's");
  assert_eq!(read(&right, "/repo/left.txt").expect("read"), "left\n");
}

#[test]
fn a_sandbox_commits_and_syncs_from_inside_through_controls() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let main = git(repo.path(), &["rev-parse", "main"]);
  let mine = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let theirs = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );

  write(&mine, "/repo/mine.txt", "mine\n");
  let busy = control(&mine, "git.sync", Some(json!(MAIN))).expect_err("uncommitted");
  assert_eq!(busy.errno, Errno::Ebusy);
  let first = control(&mine, "git.commit", Some(json!("Add mine"))).expect("commit");
  assert_eq!(
    git(
      repo.path(),
      &["show", "-s", "--format=%P %s", first.as_str().expect("id")]
    ),
    format!("{main} Add mine")
  );
  assert_eq!(
    control(&mine, "git.commit", None),
    Ok(first.clone()),
    "nothing new"
  );

  write(&theirs, "/repo/theirs.txt", "theirs\n");
  control(&theirs, "git.commit", None).expect("commit");
  control(&theirs, "git.land", Some(json!(MAIN))).expect("land");

  let synced = control(&mine, "git.sync", Some(json!(MAIN))).expect("sync");
  assert_ne!(synced, first, "a merge of main into my work");
  assert_eq!(read(&mine, "/repo/theirs.txt").as_deref(), Ok("theirs\n"));
  assert_eq!(read(&mine, "/repo/mine.txt").as_deref(), Ok("mine\n"));
  assert_eq!(control(&mine, "git.base", None), Ok(synced));
}

#[test]
fn the_store_reads_files_and_lists_changes_between_versions() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let main = store.reference(MAIN).expect("reference").expect("main");
  let sandbox = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  write(&sandbox, "/repo/pkg2/lib.rs", "// changed\n");
  write(&sandbox, "/repo/added.txt", "new\n");
  sandbox
    .request(Request::Remove {
      path: "/repo/pkg5".into(),
      kind: RemoveKind::Recursive,
    })
    .expect("remove");
  let next = Version(committed(&sandbox));

  assert_eq!(
    store.read(&next, "pkg2/lib.rs").expect("read"),
    Some(b"// changed\n".to_vec())
  );
  assert_eq!(store.read(&next, "pkg5/lib.rs").expect("read"), None);
  assert_eq!(
    store.read(&next, "pkg2").expect("read"),
    None,
    "a directory"
  );

  let changes = store.changes(Some(&main), &next).expect("changes");
  let summary: Vec<(&str, bool, bool)> = changes
    .iter()
    .map(|change| {
      (
        change.path.as_str(),
        change.before.is_some(),
        change.after.is_some(),
      )
    })
    .collect();
  assert_eq!(
    summary,
    [
      ("added.txt", false, true),
      ("pkg2/lib.rs", true, true),
      ("pkg5/lib.rs", true, false),
    ]
  );
  assert_eq!(store.changes(None, &main).expect("changes").len(), 11);
}

#[test]
fn an_explicit_commit_of_an_empty_tree_writes_a_shared_root() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  let founder = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let root =
    control(&founder, "git.commit", Some(json!("Open the repository"))).expect("commit");
  let root = root.as_str().expect("a commit").to_owned();
  assert_eq!(
    git(dir.path(), &["show", "-s", "--format=%P %s", &root]),
    " Open the repository"
  );
  assert_eq!(control(&founder, "git.base", None), Ok(json!(root)));
  control(&founder, "git.land", Some(json!(MAIN))).expect("land");
  assert_eq!(git(dir.path(), &["rev-parse", "main"]), root);

  let later = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  write(&later, "/repo/file.txt", "file\n");
  let commit = committed(&later);
  assert_eq!(
    git(dir.path(), &["show", "-s", "--format=%P", &commit]),
    root
  );
}

#[test]
fn syncing_over_overlapping_edits_leaves_conflict_markers_to_resolve() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let mine = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let theirs = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let source = read(&mine, "/repo/src/main.rs").expect("read");
  write(
    &mine,
    "/repo/src/main.rs",
    &edit_line(&source, 2, "  mine();"),
  );
  write(
    &theirs,
    "/repo/src/main.rs",
    &edit_line(&source, 2, "  theirs();"),
  );
  control(&mine, "git.commit", None).expect("commit");
  control(&theirs, "git.commit", None).expect("commit");
  control(&theirs, "git.land", Some(json!(MAIN))).expect("land");

  let synced = control(&mine, "git.sync", Some(json!(MAIN))).expect("sync");
  assert_eq!(synced["conflicts"], json!(["src/main.rs"]), "{synced}");
  let marked = read(&mine, "/repo/src/main.rs").expect("read");
  assert!(
    marked.contains("<<<<<<<") && marked.contains(">>>>>>>"),
    "{marked}"
  );
  assert!(
    marked.contains("mine();") && marked.contains("theirs();"),
    "{marked}"
  );

  // Resolving it and committing gives a commit that lands cleanly.
  write(
    &mine,
    "/repo/src/main.rs",
    &edit_line(&source, 2, "  mine(); theirs();"),
  );
  control(&mine, "git.commit", Some(json!("Resolve"))).expect("commit");
  let main = store.reference(MAIN).expect("reference").expect("main");
  let base = control(&mine, "git.base", None).expect("base");
  let mine_version = Version(base.as_str().expect("id").to_owned());
  assert_eq!(
    store.merge(&main, &mine_version, "Land").expect("merge"),
    mine_version,
    "a fast-forward"
  );
}

fn ready<T>(op: pocket_vfs::Op<T>) -> SysResult<T> {
  let pocket_vfs::Op::Ready(result) = op else {
    panic!("a git tree answers at once");
  };
  result
}

/// The contents of `path`, relative to the root, in the working tree `tree`.
fn contents(tree: &pocket_git::Git, path: &str) -> SysResult<String> {
  let mut node = tree.root();
  for name in path.split('/') {
    node = ready(tree.lookup(node, name))?;
  }
  let size = ready(tree.getattr(node))?.size;
  let bytes = ready(tree.read(node, 0, u32::try_from(size).expect("size")))?;
  Ok(String::from_utf8(bytes).expect("utf-8"))
}

/// Drafts a change to `main` in a sandbox on `manifests`, which keeps the
/// draft: the second line of `src/main.rs` edited, `docs/notes.md` added,
/// `pkg3/` removed, and a message for the next commit. Returns main's commit
/// and the draft's, which staging wrote to the repository.
fn drafted(
  repo: &Path,
  store: &GitStore,
  manifests: &MemoryManifests,
) -> (Version, Version) {
  let base = Version(git(repo, &["rev-parse", "main"]));
  let drafting = sandbox(store.branch(MAIN).expect("main"), manifests);
  let source = read(&drafting, "/repo/src/main.rs").expect("read");
  write(
    &drafting,
    "/repo/src/main.rs",
    &edit_line(&source, 1, "  uno();"),
  );
  drafting
    .request(Request::Mkdir {
      path: "/repo/docs".into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
  write(&drafting, "/repo/docs/notes.md", "# Notes\n");
  drafting
    .request(Request::Remove {
      path: "/repo/pkg3".into(),
      kind: RemoveKind::Recursive,
    })
    .expect("remove");
  control(&drafting, "git.message", Some(json!("Drafted"))).expect("message");
  let draft = drafting
    .draft(vec![ProcessImage::root("heap")])
    .expect("draft");
  let version = draft
    .mounts
    .iter()
    .find(|mount| mount.path == "/repo")
    .and_then(|mount| mount.version.clone())
    .expect("a version for /repo");
  (base, version)
}

/// Checks that `tree` holds the draft [`drafted`] made.
fn holds_the_draft(tree: &pocket_git::Git) {
  let source = contents(tree, "src/main.rs").expect("main.rs");
  assert!(source.contains("uno();"), "{source}");
  assert_eq!(contents(tree, "docs/notes.md"), Ok("# Notes\n".to_owned()));
  assert_eq!(
    contents(tree, "pkg3/lib.rs").expect_err("removed").errno,
    Errno::Enoent
  );
  assert_eq!(
    contents(tree, "pkg4/lib.rs"),
    Ok("// package 4\n".to_owned())
  );
}

#[test]
fn a_restored_draft_commits_its_tree_on_its_base() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let (base, draft) = drafted(repo.path(), &store, &MemoryManifests::default());

  let tree = store.checkout(Some(&base)).expect("checkout");
  assert!(tree.restores());
  ready(tree.restore(Some(&base), &draft)).expect("restore");
  assert_eq!(tree.base(), Some(base.clone()));
  holds_the_draft(&tree);
  let root = tree.root();
  assert_eq!(
    ready(tree.control(root, "git.message", None)),
    Ok(json!("Drafted")),
    "the draft's message comes back with it"
  );
  // The differences count as uncommitted changes.
  let error = ready(tree.control(root, "git.sync", Some(json!(MAIN)))).expect_err("sync");
  assert_eq!(error.errno, Errno::Ebusy, "{error}");

  // A write after the restore commits along with the draft.
  let later =
    ready(tree.create(root, "later.txt", Kind::File, 0o644, true)).expect("create");
  ready(tree.write(later, 0, b"later\n".to_vec())).expect("write");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(staged.base, Some(base.clone()));
  assert!(!staged.is_unchanged());

  let repo = repo.path();
  let commit = &staged.next.0;
  assert_eq!(git(repo, &["show", "-s", "--format=%P", commit]), base.0);
  assert_eq!(git(repo, &["show", "-s", "--format=%s", commit]), "Drafted");
  assert_eq!(
    git(repo, &["diff", "--name-only", &draft.0, commit]),
    "later.txt",
    "the draft's tree plus the later write"
  );
  // Untouched directories keep their tree ids.
  assert_eq!(
    git(repo, &["rev-parse", &format!("{commit}:pkg5")]),
    git(repo, &["rev-parse", "main:pkg5"])
  );
  git(repo, &["fsck", "--strict"]);
}

#[test]
fn checkout_discards_writes_after_a_no_op_stage() {
  checkout_after_no_op_stage(false);
}

#[test]
fn checkout_discards_writes_after_a_no_op_stage_and_failed_restage() {
  checkout_after_no_op_stage(true);
}

fn checkout_after_no_op_stage(fail_restage: bool) {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let base = Version(git(repo.path(), &["rev-parse", "main"]));
  let tree = store.checkout(Some(&base)).expect("checkout");
  let package = ready(tree.lookup(tree.root(), "pkg0")).expect("package");
  let file = ready(tree.lookup(package, "lib.rs")).expect("file");
  ready(tree.open(file)).expect("open");
  ready(tree.write(file, 0, b"// package 0\n".to_vec())).expect("identical write");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(staged.next, base);

  ready(tree.write(file, 0, b"// changed 0\n".to_vec())).expect("later write");
  if fail_restage {
    let objects = repo.path().join(".git/objects");
    let saved = repo.path().join("saved-objects");
    std::fs::rename(&objects, &saved).expect("move object database");
    std::fs::write(&objects, b"unavailable").expect("block object database writes");
    let result = ready(tree.stage());
    std::fs::remove_file(&objects).expect("unblock object database writes");
    std::fs::rename(&saved, &objects).expect("restore object database");
    assert_eq!(result.expect_err("restage must fail").errno, Errno::Eio);
  }
  ready(tree.checkout(Some(&base))).expect("rollback");
  assert_eq!(
    ready(tree.read(file, 0, 100)),
    Ok(b"// package 0\n".to_vec())
  );
  let later =
    ready(tree.create(tree.root(), "later", Kind::File, 0o644, true)).expect("create");
  ready(tree.write(later, 0, b"kept".to_vec())).expect("write");
  let next = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(
    git(repo.path(), &["diff", "--name-only", &base.0, &next.next.0]),
    "later"
  );
}

#[derive(Clone, Default)]
struct FailingManifests {
  log: MemoryManifests,
  fail_next: Arc<AtomicBool>,
}

impl Manifests for FailingManifests {
  fn context(&self) -> String {
    self.log.context()
  }

  fn head(&self) -> pocket_vfs::Op<Option<Manifest>> {
    self.log.head()
  }

  fn get(&self, generation: u64) -> pocket_vfs::Op<Option<Manifest>> {
    self.log.get(generation)
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> pocket_vfs::Op<()> {
    if self.fail_next.swap(false, Ordering::SeqCst) {
      return pocket_vfs::Op::err(SysError::io("injected manifest commit failure"));
    }
    self.log.swap(previous, next)
  }

  fn undelivered(&self) -> pocket_vfs::Op<Vec<(u64, OutboxEntry)>> {
    self.log.undelivered()
  }

  fn delivered(&self, generation: u64, sequence: u64) -> pocket_vfs::Op<()> {
    self.log.delivered(generation, sequence)
  }
}

#[test]
fn abort_discards_later_writes_after_a_no_op_commit_fails() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let manifests = FailingManifests::default();
  let sandbox = Sandbox::builder()
    .root(pocket_vfs::Memory::transient())
    .mount("/repo", store.branch(MAIN).expect("main"))
    .manifests(manifests.clone())
    .build()
    .expect("sandbox");
  let base = committed(&sandbox);
  write(&sandbox, "/repo/pkg0/lib.rs", "// package 0\n");
  manifests.fail_next.store(true, Ordering::SeqCst);
  assert_eq!(
    sandbox.commit(),
    Err(SysError::io("injected manifest commit failure"))
  );
  write(&sandbox, "/repo/pkg0/lib.rs", "// changed 0\n");
  sandbox.abort().expect("abort");
  assert_eq!(
    read(&sandbox, "/repo/pkg0/lib.rs"),
    Ok("// package 0\n".to_owned())
  );
  write(&sandbox, "/repo/later", "kept");
  let next = committed(&sandbox);
  assert_eq!(
    git(repo.path(), &["diff", "--name-only", &base, &next]),
    "later"
  );
}

#[test]
fn a_write_after_a_no_op_stage_survives_adopting_the_base() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let base = Version(git(repo.path(), &["rev-parse", "main"]));
  let tree = store.checkout(Some(&base)).expect("checkout");
  let package = ready(tree.lookup(tree.root(), "pkg0")).expect("package");
  let file = ready(tree.lookup(package, "lib.rs")).expect("file");
  ready(tree.write(file, 0, b"// package 0\n".to_vec())).expect("identical write");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(staged.next, base);

  ready(tree.write(file, 0, b"// changed 0\n".to_vec())).expect("later write");
  ready(tree.adopt(&staged, &base)).expect("adopt");
  assert_eq!(
    contents(&tree, "pkg0/lib.rs"),
    Ok("// changed 0\n".to_owned())
  );
  let next = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(next.base, Some(base));
  assert_eq!(
    git(
      repo.path(),
      &["show", &format!("{}:pkg0/lib.rs", next.next.0)]
    ),
    "// changed 0"
  );
}

#[test]
fn a_write_after_the_stage_survives_adopting_the_staged_commit() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let base = Version(git(repo.path(), &["rev-parse", "main"]));
  let tree = store.checkout(Some(&base)).expect("checkout");
  let root = tree.root();
  let staged_file =
    ready(tree.create(root, "staged.txt", Kind::File, 0o644, true)).expect("create");
  ready(tree.write(staged_file, 0, b"staged\n".to_vec())).expect("write");
  let staged = ready(tree.stage()).expect("stage").expect("staged");

  // A guest writes after the commit staged the tree.
  let late =
    ready(tree.create(root, "late.txt", Kind::File, 0o644, true)).expect("create");
  ready(tree.write(late, 0, b"late\n".to_vec())).expect("write");
  ready(tree.adopt(&staged, &staged.next)).expect("adopt");

  assert_eq!(tree.base(), Some(staged.next.clone()));
  assert_eq!(contents(&tree, "late.txt"), Ok("late\n".to_owned()));
  assert_eq!(contents(&tree, "staged.txt"), Ok("staged\n".to_owned()));

  // The next commit has it, on top of the first.
  let next = ready(tree.stage()).expect("stage").expect("staged");
  assert_eq!(next.base, Some(staged.next.clone()));
  let repo = repo.path();
  assert_eq!(
    git(repo, &["diff", "--name-only", &staged.next.0, &next.next.0]),
    "late.txt"
  );
  assert_eq!(
    git(repo, &["show", &format!("{}:staged.txt", next.next.0)]),
    "staged"
  );
}

#[test]
fn a_tree_with_nothing_written_since_the_stage_adopts_by_checking_out() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let base = Version(git(repo.path(), &["rev-parse", "main"]));
  let tree = store.checkout(Some(&base)).expect("checkout");
  let root = tree.root();
  let file =
    ready(tree.create(root, "staged.txt", Kind::File, 0o644, true)).expect("create");
  ready(tree.write(file, 0, b"staged\n".to_vec())).expect("write");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  ready(tree.adopt(&staged, &staged.next)).expect("adopt");

  assert_eq!(tree.base(), Some(staged.next.clone()));
  let again = ready(tree.stage()).expect("stage").expect("staged");
  assert!(again.is_unchanged(), "nothing is left to commit");
}

#[test]
fn restoring_a_commit_over_itself_writes_nothing() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let base = Version(git(repo.path(), &["rev-parse", "main"]));
  let tree = store.checkout(Some(&base)).expect("checkout");
  ready(tree.restore(Some(&base), &base)).expect("restore");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  assert!(staged.is_unchanged());
}

#[test]
fn a_draft_swapped_into_a_sandbox_commits_its_files_on_the_head() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let manifests = MemoryManifests::default();
  let (base, _) = drafted(repo.path(), &store, &manifests);

  // Built afresh, the sandbox has main's files until the draft comes back.
  let sandbox = sandbox(store.branch(MAIN).expect("main"), &manifests);
  let draft = sandbox.drafted().expect("slot").expect("a draft");
  assert_eq!(
    read(&sandbox, "/repo/docs/notes.md")
      .expect_err("not swapped in yet")
      .errno,
    Errno::Enoent
  );
  sandbox.swap_in(&draft).expect("swap in");
  sandbox.resume(&draft, None).expect("resume");
  assert_eq!(control(&sandbox, "git.base", None), Ok(json!(base.0)));
  assert_eq!(
    read(&sandbox, "/repo/docs/notes.md"),
    Ok("# Notes\n".to_owned())
  );

  // Committed straight away: checking the draft out instead would make it
  // the base, and the commit would carry nothing.
  let commit = committed(&sandbox);
  let repo = repo.path();
  assert_eq!(git(repo, &["show", "-s", "--format=%P", &commit]), base.0);
  assert_eq!(
    git(repo, &["show", "-s", "--format=%s", &commit]),
    "Drafted"
  );
  assert_eq!(
    git(repo, &["show", &format!("{commit}:docs/notes.md")]),
    "# Notes"
  );
  assert!(git(repo, &["show", &format!("{commit}:src/main.rs")]).contains("uno();"));
  assert!(!git(repo, &["ls-tree", &commit]).contains("pkg3"));
}

#[test]
fn a_restored_draft_merges_onto_a_head_that_moved() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).expect("store");
  let (base, draft) = drafted(repo.path(), &store, &MemoryManifests::default());

  let other = sandbox(
    store.branch(MAIN).expect("main"),
    &MemoryManifests::default(),
  );
  let source = read(&other, "/repo/src/main.rs").expect("read");
  write(
    &other,
    "/repo/src/main.rs",
    &edit_line(&source, 5, "  cinco();"),
  );
  write(&other, "/repo/README.md", "theirs\n");
  let head = Version(committed(&other));

  let tree = store.checkout(Some(&base)).expect("checkout");
  ready(tree.restore(Some(&base), &draft)).expect("restore");
  let staged = ready(tree.stage()).expect("stage").expect("staged");
  let merged = ready(tree.rebase(&staged, &head)).expect("rebase");

  let repo = repo.path();
  let source = git(repo, &["show", &format!("{}:src/main.rs", merged.0)]);
  assert!(
    source.contains("uno();") && source.contains("cinco();"),
    "{source}"
  );
  assert_eq!(
    git(repo, &["show", &format!("{}:README.md", merged.0)]),
    "theirs"
  );
  assert_eq!(
    git(repo, &["show", &format!("{}:docs/notes.md", merged.0)]),
    "# Notes"
  );
  assert!(!git(repo, &["ls-tree", &merged.0]).contains("pkg3"));
  assert_eq!(
    git(repo, &["show", "-s", "--format=%P", &merged.0]),
    format!("{} {}", head.0, staged.next.0)
  );
}

#[test]
fn huge_offsets_and_sizes_are_refused_without_allocating() {
  use pocket_abi::MAX_FILE_SIZE;
  use pocket_vfs::Attr;

  let dir = tempfile::tempdir().expect("tempdir");
  let fs = GitStore::init(dir.path()).expect("init").open_empty();
  let node = fs
    .create(fs.root(), "f", Kind::File, 0o644, false)
    .wait()
    .expect("create");
  fs.write(node, 0, b"abc".to_vec()).wait().expect("write");
  for huge in [
    MAX_FILE_SIZE + 1,
    1 << 40,
    u64::MAX / 2,
    u64::MAX - 1,
    u64::MAX,
  ] {
    let error = fs
      .write(node, huge, b"x".to_vec())
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write at {huge}");
    let error = fs
      .write(node, huge - 1, b"xy".to_vec())
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write across {huge}");
    let error = fs
      .setattr(
        node,
        Attr {
          mode: Some(0o600),
          size: Some(huge),
          ..Attr::default()
        },
      )
      .wait()
      .expect_err("truncate");
    assert_eq!(error.errno, Errno::Efbig, "truncate to {huge}");
  }
  let metadata = fs.getattr(node).wait().expect("getattr");
  assert_eq!(metadata.size, 3);
  assert_eq!(metadata.mode & 0o7777, 0o644);
  assert_eq!(fs.read(node, 0, 16).wait().expect("read"), b"abc");
}

#[test]
fn a_versioned_mount_without_stable_ids_restores_descriptors_by_path() {
  let repo = seeded();
  let store = GitStore::open(repo.path()).unwrap();
  let manifests = MemoryManifests::default();
  let original = sandbox(store.branch(MAIN).unwrap(), &manifests);
  let Reply::Fd(fd) = original
    .root()
    .request(Request::Open {
      path: "/repo/src/main.rs".into(),
      flags: OpenFlags::read_only(),
      mode: 0,
    })
    .unwrap()
  else {
    panic!("expected descriptor")
  };
  let initial = original
    .root()
    .request(Request::Read {
      fd,
      offset: None,
      len: 3,
    })
    .and_then(Reply::bytes)
    .unwrap();
  assert_eq!(initial, b"fn ");
  let draft = original.draft(vec![ProcessImage::root("image")]).unwrap();
  let kernel = draft.kernel.as_ref().unwrap();
  let file_id = kernel.processes[0]
    .fds
    .iter()
    .find(|descriptor| descriptor.fd == fd)
    .unwrap()
    .file;
  let file = kernel.files.iter().find(|file| file.id == file_id).unwrap();
  let pocket_sandbox::TargetState::Node(node) = &file.target else {
    panic!("expected node")
  };
  assert_eq!(node.path.as_deref(), Some("/repo/src/main.rs"));
  drop(original);
  let restored = sandbox(store.branch(MAIN).unwrap(), &manifests);
  restored.swap_in(&draft).unwrap();
  let remaining = restored
    .root()
    .request(Request::Read {
      fd,
      offset: None,
      len: 7,
    })
    .and_then(Reply::bytes)
    .unwrap();
  assert_eq!(remaining, b"main() ");
}

#[test]
fn an_empty_unborn_branch_checkpoints_drafts_and_restores() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = GitStore::init(dir.path()).expect("init");
  let manifests = MemoryManifests::default();
  let original = sandbox(store.branch(MAIN).expect("main"), &manifests);
  let saved = original
    .checkpoint(vec![ProcessImage::root("image")])
    .expect("checkpoint");
  assert_eq!(saved.version("/repo"), None);
  let draft = original
    .draft(vec![ProcessImage::root("image")])
    .expect("draft");
  drop(original);
  let restored = sandbox(store.branch(MAIN).expect("main"), &manifests);
  restored.swap_in(&draft).expect("swap in");
  assert_eq!(
    read(&restored, "/repo/anything").expect_err("empty").errno,
    Errno::Enoent
  );
}

#[test]
fn recursive_unlink_handles_deep_trees() {
  const CHILD: &str = "POCKET_GIT_DEEP_UNLINK";
  if std::env::var_os(CHILD).is_none() {
    let output = Command::new(std::env::current_exe().unwrap())
      .args([
        "recursive_unlink_handles_deep_trees",
        "--exact",
        "--nocapture",
      ])
      .env(CHILD, "1")
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "{}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    return;
  }
  std::thread::Builder::new()
    .stack_size(2 * 1024 * 1024)
    .spawn(|| {
      let repo = seeded();
      let store = GitStore::open(repo.path()).unwrap();
      let fs = store.branch(MAIN).unwrap();
      let root = fs.root();
      let links = fs.getattr(root).wait().unwrap().nlink;
      let top = fs
        .create(root, "deep", Kind::Directory, 0o755, true)
        .wait()
        .unwrap();
      let mut parent = top;
      for _ in 0..10_000 {
        parent = fs
          .create(parent, "d", Kind::Directory, 0o755, true)
          .wait()
          .unwrap();
      }
      let linked = fs
        .create(parent, "linked", Kind::File, 0o600, true)
        .wait()
        .unwrap();
      fs.write(linked, 0, b"linked".to_vec()).wait().unwrap();
      fs.link(linked, root, "kept").wait().unwrap();
      let orphan = fs
        .create(parent, "orphan", Kind::File, 0o600, true)
        .wait()
        .unwrap();
      fs.write(orphan, 0, b"orphan".to_vec()).wait().unwrap();
      fs.open(orphan).wait().unwrap();
      fs.unlink(root, "deep", RemoveKind::Recursive)
        .wait()
        .unwrap();
      assert_eq!(
        fs.lookup(root, "deep").wait().unwrap_err().errno,
        Errno::Enoent
      );
      assert_eq!(fs.getattr(parent).wait().unwrap_err().errno, Errno::Estale);
      assert_eq!(fs.read(linked, 0, 6).wait().unwrap(), b"linked");
      assert_eq!(fs.getattr(linked).wait().unwrap().nlink, 1);
      assert_eq!(fs.read(orphan, 0, 6).wait().unwrap(), b"orphan");
      assert_eq!(fs.getattr(orphan).wait().unwrap().nlink, 0);
      fs.forget(orphan);
      assert_eq!(fs.getattr(orphan).wait().unwrap_err().errno, Errno::Estale);
      fs.unlink(root, "kept", RemoveKind::File).wait().unwrap();
      assert_eq!(fs.getattr(linked).wait().unwrap_err().errno, Errno::Estale);
      assert_eq!(fs.getattr(root).wait().unwrap().nlink, links);
    })
    .unwrap()
    .join()
    .unwrap();
}

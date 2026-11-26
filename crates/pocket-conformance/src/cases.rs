use crate::{Case, Level, Step};

const fn case(
  id: &'static str,
  level: Level,
  title: &'static str,
  writes: bool,
  fixtures: &'static [(&'static str, &'static str)],
  steps: &'static [Step],
) -> Case {
  Case {
    id,
    level,
    title,
    writes,
    fixtures,
    steps,
  }
}

const READS: bool = false;
const WRITES: bool = true;
const NONE: &[(&str, &str)] = &[];
const ALPHA: &[(&str, &str)] = &[("a.txt", "alpha")];

pub static CASES: &[Case] = &[
  case(
    "minimal.read",
    Level::Minimal,
    "read an existing file",
    READS,
    ALPHA,
    &[Step::Js(r#"same(text("a.txt"), "alpha", "contents");"#)],
  ),
  case(
    "minimal.read-nested",
    Level::Minimal,
    "read a file in a nested directory",
    READS,
    &[("docs/2024/notes.md", "nested")],
    &[Step::Js(
      r#"same(text("docs/2024/notes.md"), "nested", "contents");"#,
    )],
  ),
  case(
    "minimal.missing",
    Level::Minimal,
    "a missing file is ENOENT",
    READS,
    ALPHA,
    &[Step::Js(
      r#"
      fails("ENOENT", () => fs.readFileSync(p("missing.txt")), "reading a missing file");
      fails("ENOENT", () => fs.statSync(p("missing.txt")), "stat of a missing file");
      "#,
    )],
  ),
  case(
    "minimal.stat",
    Level::Minimal,
    "stat reports a file and its size",
    READS,
    ALPHA,
    &[Step::Js(
      r#"
      const stats = fs.statSync(p("a.txt"));
      check(stats.isFile(), "a.txt should be a file");
      check(!stats.isDirectory(), "a.txt should not be a directory");
      same(stats.size, 5, "size");
      "#,
    )],
  ),
  case(
    "minimal.exists",
    Level::Minimal,
    "existsSync tells files from missing names",
    READS,
    ALPHA,
    &[Step::Js(
      r#"
      check(fs.existsSync(p("a.txt")), "a.txt should exist");
      check(!fs.existsSync(p("b.txt")), "b.txt should not exist");
      "#,
    )],
  ),
  case(
    "minimal.write",
    Level::Minimal,
    "create a file and read it back",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("new.txt"), "fresh");
      same(text("new.txt"), "fresh", "contents");
      same(fs.statSync(p("new.txt")).size, 5, "size");
      "#,
    )],
  ),
  case(
    "minimal.overwrite",
    Level::Minimal,
    "overwriting replaces the whole file",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("f.txt"), "a much longer first version");
      fs.writeFileSync(p("f.txt"), "short");
      same(text("f.txt"), "short", "contents");
      "#,
    )],
  ),
  case(
    "minimal.binary",
    Level::Minimal,
    "every byte value round-trips",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      const bytes = Array.from({ length: 256 }, (_, i) => i);
      fs.writeFileSync(p("all.bin"), Buffer.from(bytes));
      same(Array.from(fs.readFileSync(p("all.bin"))), bytes, "bytes");
      "#,
    )],
  ),
  case(
    "minimal.empty",
    Level::Minimal,
    "empty files exist with size 0",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("empty.txt"), "");
      check(fs.existsSync(p("empty.txt")), "the empty file should exist");
      same(fs.statSync(p("empty.txt")).size, 0, "size");
      same(text("empty.txt"), "", "contents");
      "#,
    )],
  ),
  case(
    "minimal.write-nested",
    Level::Minimal,
    "create directories, then a file inside them",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("out/2024"), { recursive: true });
      fs.writeFileSync(p("out/2024/report.txt"), "deep");
      same(text("out/2024/report.txt"), "deep", "contents");
      "#,
    )],
  ),
  case(
    "minimal.large",
    Level::Minimal,
    "a 2 MiB file round-trips",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      const size = 2 * 1024 * 1024;
      const data = Buffer.alloc(size);
      for (let i = 0; i < size; i += 4093) data[i] = i % 251;
      fs.writeFileSync(p("large.bin"), data);
      const back = fs.readFileSync(p("large.bin"));
      same(back.length, size, "length");
      for (let i = 0; i < size; i += 4093) {
        if (back[i] !== i % 251) throw new Error(`byte ${i} differs`);
      }
      "#,
    )],
  ),
  case(
    "basic.readdir",
    Level::Basic,
    "list files and subdirectories",
    READS,
    &[
      ("list/a.txt", "a"),
      ("list/b.txt", "b"),
      ("list/sub/c.txt", "c"),
    ],
    &[Step::Js(
      r#"
      same(names("list"), ["a.txt", "b.txt", "sub"], "names");
      const kinds = fs
        .readdirSync(p("list"), { withFileTypes: true })
        .map((entry) => [entry.name, entry.isDirectory()])
        .sort();
      same(kinds, [["a.txt", false], ["b.txt", false], ["sub", true]], "kinds");
      "#,
    )],
  ),
  case(
    "basic.readdir-errors",
    Level::Basic,
    "listing a missing name or a file fails",
    READS,
    ALPHA,
    &[Step::Js(
      r#"
      fails("ENOENT", () => fs.readdirSync(p("missing")), "listing a missing directory");
      fails("ENOTDIR", () => fs.readdirSync(p("a.txt")), "listing a file");
      "#,
    )],
  ),
  case(
    "basic.stat-directory",
    Level::Basic,
    "stat reports directories",
    READS,
    &[("dir/x.txt", "x")],
    &[Step::Js(
      r#"
      const stats = fs.statSync(p("dir"));
      check(stats.isDirectory(), "dir should be a directory");
      check(!stats.isFile(), "dir should not be a file");
      "#,
    )],
  ),
  case(
    "basic.fd-read",
    Level::Basic,
    "read at offsets through a descriptor",
    READS,
    &[("f.txt", "hello world")],
    &[Step::Js(
      r#"
      const fd = fs.openSync(p("f.txt"), "r");
      const buffer = Buffer.alloc(5);
      same(fs.readSync(fd, buffer, 0, 5, 6), 5, "positioned read length");
      same(buffer.toString(), "world", "positioned read");
      same(fs.readSync(fd, buffer, 0, 5, null), 5, "sequential read length");
      same(buffer.toString(), "hello", "sequential read");
      same(fs.readSync(fd, buffer, 0, 5, 100), 0, "read past the end");
      fs.closeSync(fd);
      "#,
    )],
  ),
  case(
    "basic.many-entries",
    Level::Basic,
    "a directory with 300 entries lists completely",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("many"));
      for (let i = 0; i < 300; i++) fs.writeFileSync(p(`many/file-${i}.txt`), String(i));
      same(fs.readdirSync(p("many")).length, 300, "entries");
      "#,
    )],
  ),
  case(
    "basic.mkdir",
    Level::Basic,
    "mkdir, EEXIST, recursive mkdir and missing parents",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("d"));
      check(fs.statSync(p("d")).isDirectory(), "d should be a directory");
      fails("EEXIST", () => fs.mkdirSync(p("d")), "making an existing directory");
      fs.mkdirSync(p("d"), { recursive: true });
      fails("ENOENT", () => fs.mkdirSync(p("nope/child")), "mkdir under a missing parent");
      "#,
    )],
  ),
  case(
    "basic.unlink",
    Level::Basic,
    "remove a file",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("gone.txt"), "x");
      fs.unlinkSync(p("gone.txt"));
      check(!fs.existsSync(p("gone.txt")), "the file should be gone");
      fails("ENOENT", () => fs.unlinkSync(p("gone.txt")), "removing it again");
      "#,
    )],
  ),
  case(
    "basic.rmdir",
    Level::Basic,
    "remove empty directories, refuse non-empty ones",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("empty"));
      fs.rmdirSync(p("empty"));
      check(!fs.existsSync(p("empty")), "the empty directory should be gone");
      fs.mkdirSync(p("full"));
      fs.writeFileSync(p("full/x.txt"), "x");
      fails("ENOTEMPTY", () => fs.rmdirSync(p("full")), "removing a non-empty directory");
      "#,
    )],
  ),
  case(
    "basic.rm-recursive",
    Level::Basic,
    "remove a directory tree",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("tree/a/b"), { recursive: true });
      fs.writeFileSync(p("tree/a/b/c.txt"), "c");
      fs.writeFileSync(p("tree/d.txt"), "d");
      fs.rmSync(p("tree"), { recursive: true });
      check(!fs.existsSync(p("tree")), "the tree should be gone");
      "#,
    )],
  ),
  case(
    "basic.rename-file",
    Level::Basic,
    "rename a file within and across directories",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("a.txt"), "moving");
      fs.renameSync(p("a.txt"), p("b.txt"));
      check(!fs.existsSync(p("a.txt")), "the old name should be gone");
      same(text("b.txt"), "moving", "contents after a rename");
      fs.mkdirSync(p("dir"));
      fs.renameSync(p("b.txt"), p("dir/c.txt"));
      same(text("dir/c.txt"), "moving", "contents after a move");
      "#,
    )],
  ),
  case(
    "basic.rename-replace",
    Level::Basic,
    "renaming over a file replaces it",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("new.txt"), "new");
      fs.writeFileSync(p("old.txt"), "old");
      fs.renameSync(p("new.txt"), p("old.txt"));
      same(text("old.txt"), "new", "replaced contents");
      check(!fs.existsSync(p("new.txt")), "the source should be gone");
      "#,
    )],
  ),
  case(
    "basic.append",
    Level::Basic,
    "appendFile adds to the end",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("log.txt"), "a");
      fs.appendFileSync(p("log.txt"), "b");
      fs.appendFileSync(p("log.txt"), "c");
      fs.appendFileSync(p("fresh.txt"), "created");
      same(text("log.txt"), "abc", "appended contents");
      same(text("fresh.txt"), "created", "append creates");
      "#,
    )],
  ),
  case(
    "basic.fd-write",
    Level::Basic,
    "write at offsets through a descriptor",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      const fd = fs.openSync(p("f.txt"), "w+");
      fs.writeSync(fd, "hello world");
      fs.writeSync(fd, "WORLD", 6);
      same(fs.fstatSync(fd).size, 11, "size through the descriptor");
      fs.writeSync(fd, "!", 14);
      fs.fsyncSync(fd);
      fs.closeSync(fd);
      same(Array.from(fs.readFileSync(p("f.txt"))), [...Buffer.from("hello WORLD"), 0, 0, 0, 33], "bytes with a gap");
      "#,
    )],
  ),
  case(
    "basic.truncate",
    Level::Basic,
    "truncate shortens and zero-extends",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("t.txt"), "hello world");
      fs.truncateSync(p("t.txt"), 5);
      same(text("t.txt"), "hello", "shortened");
      fs.truncateSync(p("t.txt"), 8);
      same(Array.from(fs.readFileSync(p("t.txt"))), [...Buffer.from("hello"), 0, 0, 0], "extended");
      "#,
    )],
  ),
  case(
    "basic.copy",
    Level::Basic,
    "copyFile duplicates contents",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("source.txt"), "copy me");
      fs.copyFileSync(p("source.txt"), p("copy.txt"));
      same(text("copy.txt"), "copy me", "copied contents");
      fs.writeFileSync(p("source.txt"), "changed");
      same(text("copy.txt"), "copy me", "the copy is independent");
      "#,
    )],
  ),
  case(
    "basic.errors",
    Level::Basic,
    "EISDIR, ENOENT and EEXIST where POSIX says",
    WRITES,
    &[("dir/x.txt", "x"), ("file.txt", "f")],
    &[Step::Js(
      r#"
      fails("EISDIR", () => fs.readFileSync(p("dir")), "reading a directory");
      fails("EISDIR", () => fs.writeFileSync(p("dir"), "x"), "writing over a directory");
      fails("ENOENT", () => fs.writeFileSync(p("nope/f.txt"), "x"), "writing under a missing directory");
      fails("EEXIST", () => fs.mkdirSync(p("file.txt")), "mkdir over a file");
      fails("ENOTDIR", () => fs.writeFileSync(p("file.txt/child"), "x"), "a file used as a directory");
      "#,
    )],
  ),
  case(
    "basic.abort",
    Level::Basic,
    "abort undoes writes exactly when they are staged",
    WRITES,
    NONE,
    &[
      Step::Js(r#"fs.writeFileSync(p("draft.txt"), "draft");"#),
      Step::Abort,
      Step::Js(
        r#"
        same(fs.existsSync(p("draft.txt")), !staged, staged ? "a staged write after abort" : "an immediate write after abort");
        "#,
      ),
    ],
  ),
  case(
    "basic.restore-committed",
    Level::Basic,
    "committed writes survive a restore unless the mount is transient",
    WRITES,
    NONE,
    &[
      Step::Js(r#"fs.writeFileSync(p("kept.txt"), "kept");"#),
      Step::Commit,
      Step::Restore,
      Step::Js(
        r#"
        const expected = !staged || publishes;
        same(fs.existsSync(p("kept.txt")), expected, "a committed write after restore");
        if (expected) same(text("kept.txt"), "kept", "contents after restore");
        "#,
      ),
    ],
  ),
  case(
    "basic.restore-uncommitted",
    Level::Basic,
    "uncommitted writes survive a restore only when they are immediate",
    WRITES,
    NONE,
    &[
      Step::Js(r#"fs.writeFileSync(p("loose.txt"), "loose");"#),
      Step::Restore,
      Step::Js(
        r#"
        same(fs.existsSync(p("loose.txt")), !staged, "an uncommitted write after restore");
        "#,
      ),
    ],
  ),
  case(
    "full.symlink",
    Level::Full,
    "symlinks: create, readlink, follow, lstat",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("target.txt"), "pointed at");
      fs.symlinkSync("target.txt", p("link"));
      same(fs.readlinkSync(p("link")), "target.txt", "link target");
      same(text("link"), "pointed at", "reading through the link");
      check(fs.lstatSync(p("link")).isSymbolicLink(), "lstat should see a symlink");
      check(fs.statSync(p("link")).isFile(), "stat should follow the link");
      "#,
    )],
  ),
  case(
    "full.dangling-symlink",
    Level::Full,
    "dangling symlinks exist but don't resolve",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.symlinkSync("nowhere.txt", p("dangling"));
      check(fs.lstatSync(p("dangling")).isSymbolicLink(), "lstat of a dangling link");
      fails("ENOENT", () => fs.statSync(p("dangling")), "stat through a dangling link");
      "#,
    )],
  ),
  case(
    "full.realpath",
    Level::Full,
    "realpath resolves symlinked directories",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("real"));
      fs.writeFileSync(p("real/f.txt"), "f");
      fs.symlinkSync("real", p("alias"));
      same(fs.realpathSync(p("alias/f.txt")), p("real/f.txt"), "resolved path");
      "#,
    )],
  ),
  case(
    "full.hard-link",
    Level::Full,
    "hard links share contents and count links",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("one.txt"), "shared");
      fs.linkSync(p("one.txt"), p("two.txt"));
      same(fs.statSync(p("one.txt")).nlink, 2, "link count");
      fs.appendFileSync(p("two.txt"), "!");
      same(text("one.txt"), "shared!", "a write through the other name");
      same(fs.statSync(p("one.txt")).ino, fs.statSync(p("two.txt")).ino, "inode numbers");
      "#,
    )],
  ),
  case(
    "full.chmod",
    Level::Full,
    "permission bits persist",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("secret.txt"), "s");
      fs.chmodSync(p("secret.txt"), 0o640);
      same(fs.statSync(p("secret.txt")).mode & 0o777, 0o640, "mode");
      "#,
    )],
  ),
  case(
    "full.utimes",
    Level::Full,
    "modification times can be set",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("old.txt"), "o");
      fs.utimesSync(p("old.txt"), 1000000, 2000000);
      same(fs.statSync(p("old.txt")).mtimeMs, 2000000000, "mtime in milliseconds");
      "#,
    )],
  ),
  case(
    "full.rename-directory",
    Level::Full,
    "rename a directory with its contents",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("src/inner"), { recursive: true });
      fs.writeFileSync(p("src/inner/f.txt"), "moved with its parent");
      fs.renameSync(p("src"), p("dst"));
      check(!fs.existsSync(p("src")), "the old directory should be gone");
      same(text("dst/inner/f.txt"), "moved with its parent", "contents after the move");
      "#,
    )],
  ),
  case(
    "full.rename-errors",
    Level::Full,
    "rename refuses file-over-directory and directory-over-file",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.mkdirSync(p("dir"));
      fs.writeFileSync(p("file.txt"), "f");
      fails("EISDIR", () => fs.renameSync(p("file.txt"), p("dir")), "a file over a directory");
      fails("ENOTDIR", () => fs.renameSync(p("dir"), p("file.txt")), "a directory over a file");
      fails("ENOTDIR", () => fs.rmdirSync(p("file.txt")), "rmdir of a file");
      "#,
    )],
  ),
  case(
    "full.exclusive-create",
    Level::Full,
    "the wx flag refuses existing files",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("taken.txt"), "first");
      fails("EEXIST", () => fs.writeFileSync(p("taken.txt"), "second", { flag: "wx" }), "exclusive create over a file");
      same(text("taken.txt"), "first", "the original is untouched");
      fs.writeFileSync(p("free.txt"), "mine", { flag: "wx" });
      same(text("free.txt"), "mine", "exclusive create of a new name");
      "#,
    )],
  ),
  case(
    "full.unlinked-open",
    Level::Full,
    "an open file outlives its name",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      const fd = fs.openSync(p("temp.txt"), "w+");
      fs.writeSync(fd, "still here");
      fs.unlinkSync(p("temp.txt"));
      check(!fs.existsSync(p("temp.txt")), "the name should be gone");
      const buffer = Buffer.alloc(10);
      same(fs.readSync(fd, buffer, 0, 10, 0), 10, "bytes read after unlink");
      same(buffer.toString(), "still here", "contents after unlink");
      fs.closeSync(fd);
      "#,
    )],
  ),
  case(
    "full.stable-inode",
    Level::Full,
    "inode numbers survive a rename",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("before.txt"), "x");
      const before = fs.statSync(p("before.txt")).ino;
      fs.renameSync(p("before.txt"), p("after.txt"));
      same(fs.statSync(p("after.txt")).ino, before, "inode number");
      "#,
    )],
  ),
  case(
    "full.case-matches-features",
    Level::Full,
    "names differing only in case behave as `case_sensitive` declares, or are refused",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      fs.writeFileSync(p("Case.txt"), "upper");
      let refused = false;
      try {
        fs.writeFileSync(p("case.txt"), "lower");
      } catch (error) {
        if (features.caseSensitive || error.code !== "EEXIST") throw error;
        refused = true;
      }
      if (features.caseSensitive) {
        same(text("Case.txt"), "upper", "Case.txt on a case-sensitive mount");
        same(text("case.txt"), "lower", "case.txt on a case-sensitive mount");
      } else if (refused) {
        // A mount that holds names only as spelled refuses another spelling
        // of one it has, rather than reach the same file through it.
        same(text("Case.txt"), "upper", "Case.txt when case.txt is refused");
      } else {
        same(text("Case.txt"), "lower", "Case.txt on a case-insensitive mount");
      }
      "#,
    )],
  ),
  case(
    "full.unicode-names",
    Level::Full,
    "Unicode, spaces and dots in names",
    WRITES,
    NONE,
    &[Step::Js(
      r#"
      const files = ["héllo wörld.txt", "日本語.md", "spaces and..dots.txt", ".hidden"];
      for (const name of files) fs.writeFileSync(p(name), name);
      for (const name of files) same(text(name), name, name);
      same(fs.readdirSync(root).filter((name) => files.includes(name)).sort(), [...files].sort(), "names");
      "#,
    )],
  ),
];

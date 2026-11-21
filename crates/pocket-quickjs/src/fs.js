const kernel = globalThis.__tick;
const { bytesOf, decode, runSync, runAsync } = kernel;

const S_IFMT = 0o170000;
const S_IFREG = 0o100000;
const S_IFDIR = 0o040000;
const S_IFLNK = 0o120000;
const S_IFIFO = 0o010000;
const S_IFSOCK = 0o140000;
// The most one read asks for when it reads to the end; `pocket_abi::READ_CHUNK`.
const READ_CHUNK = 65536;
// The permission, setuid, setgid and sticky bits of a mode.
const S_IPERMS = 0o7777;

export const constants = {
  F_OK: 0,
  R_OK: 4,
  W_OK: 2,
  X_OK: 1,
  COPYFILE_EXCL: 1,
  O_RDONLY: 0,
  O_WRONLY: 1,
  O_RDWR: 2,
  O_CREAT: 0o100,
  O_EXCL: 0o200,
  O_TRUNC: 0o1000,
  O_APPEND: 0o2000,
  O_DIRECTORY: 0o200000,
  O_NOFOLLOW: 0o400000,
  S_IFMT,
  S_IFREG,
  S_IFDIR,
  S_IFLNK,
};

const TYPE_BITS = {
  file: S_IFREG,
  directory: S_IFDIR,
  symlink: S_IFLNK,
  pipe: S_IFIFO,
  stream: S_IFSOCK,
};

function encodingOf(options) {
  if (typeof options === "string") {
    return options;
  }

  return options?.encoding ?? null;
}

function pathOf(path) {
  if (typeof URL !== "undefined" && path instanceof URL) {
    return decodeURIComponent(path.pathname);
  }
  if (ArrayBuffer.isView(path)) {
    return Buffer.from(path.buffer, path.byteOffset, path.byteLength).toString("utf8");
  }

  return String(path);
}

function millis(timestamp) {
  return timestamp.seconds * 1000 + timestamp.nanos / 1e6;
}

function timeSet(value) {
  if (value === undefined || value === null) {
    return "omit";
  }
  const ms = value instanceof Date ? value.getTime() : Number(value) * 1000;
  const seconds = Math.floor(ms / 1000);
  return { at: { seconds, nanos: Math.round((ms - seconds * 1000) * 1e6) } };
}

export class Stats {
  constructor(metadata) {
    this.dev = metadata.dev;
    this.ino = metadata.ino;
    this.mode = TYPE_BITS[metadata.kind] | (metadata.mode & S_IPERMS);
    this.nlink = metadata.nlink;
    this.uid = metadata.uid;
    this.gid = metadata.gid;
    this.rdev = 0;
    this.size = metadata.size;
    this.blksize = 4096;
    this.blocks = Math.ceil(metadata.size / 512);
    this.mtimeMs = millis(metadata.modified);
    this.ctimeMs = millis(metadata.changed);
    this.atimeMs = metadata.accessed ? millis(metadata.accessed) : this.mtimeMs;
    this.birthtimeMs = this.ctimeMs;
    this.mtimeNs = metadata.modified;
    this.ctimeNs = metadata.changed;
    this.mtime = new Date(this.mtimeMs);
    this.ctime = new Date(this.ctimeMs);
    this.atime = new Date(this.atimeMs);
    this.birthtime = new Date(this.birthtimeMs);
  }

  isFile() {
    return (this.mode & S_IFMT) === S_IFREG;
  }

  isDirectory() {
    return (this.mode & S_IFMT) === S_IFDIR;
  }

  isSymbolicLink() {
    return (this.mode & S_IFMT) === S_IFLNK;
  }

  isFIFO() {
    return (this.mode & S_IFMT) === S_IFIFO;
  }

  isSocket() {
    return (this.mode & S_IFMT) === S_IFSOCK;
  }

  isBlockDevice() {
    return false;
  }

  isCharacterDevice() {
    return false;
  }
}

export class Dirent {
  constructor(entry, parentPath) {
    this.name = entry.name;
    this.parentPath = parentPath;
    this.path = parentPath;
    this.kind = entry.kind;
  }

  isFile() {
    return this.kind === "file";
  }

  isDirectory() {
    return this.kind === "directory";
  }

  isSymbolicLink() {
    return this.kind === "symlink";
  }

  isFIFO() {
    return this.kind === "pipe";
  }

  isSocket() {
    return this.kind === "stream";
  }

  isBlockDevice() {
    return false;
  }

  isCharacterDevice() {
    return false;
  }
}

// The flag strings Node accepts; any other is EINVAL.
const STRING_FLAGS = new Set([
  ...["r", "rs", "sr", "r+", "rs+", "sr+"],
  ...["w", "wx", "xw", "w+", "wx+", "xw+"],
  ...["a", "ax", "xa", "as", "sa", "a+", "ax+", "xa+", "as+", "sa+"],
]);

function openFlags(flags) {
  if (typeof flags === "number") {
    const access = flags & 3;
    return {
      read: access === 0 || access === 2,
      write: access === 1 || access === 2,
      create: Boolean(flags & constants.O_CREAT),
      exclusive: Boolean(flags & constants.O_EXCL),
      truncate: Boolean(flags & constants.O_TRUNC),
      append: Boolean(flags & constants.O_APPEND),
      directory: Boolean(flags & constants.O_DIRECTORY),
      noFollow: Boolean(flags & constants.O_NOFOLLOW),
    };
  }

  const given = String(flags ?? "r");
  if (!STRING_FLAGS.has(given)) {
    throw kernel.fail("EINVAL", `invalid open flags '${given}'`, "open");
  }
  // Node takes "x" before or after the mode letter ("wx", "xw"), so the mode
  // is whichever of w, a or r the string holds.
  const exclusive = given.includes("x");
  const plus = given.includes("+");
  if (given.includes("w")) {
    return { read: plus, write: true, create: true, truncate: true, exclusive };
  }
  if (given.includes("a")) {
    return { read: plus, write: true, append: true, create: true, exclusive };
  }
  return { read: true, write: plus };
}

function define(syscall, operation) {
  return {
    sync: (...args) => runSync(syscall, pathArgument(args), operation(...args)),
    async: (...args) => runAsync(syscall, pathArgument(args), operation(...args)),
  };
}

function pathArgument(args) {
  const first = args[0];
  return typeof first === "string" || (typeof URL !== "undefined" && first instanceof URL)
    ? pathOf(first)
    : undefined;
}

function* writeAll(fd, bytes) {
  let offset = 0;
  while (offset < bytes.length) {
    const remaining = bytes.subarray(offset);
    const reply = yield { op: "write", fd, data: remaining };
    const written = reply.value;
    if (!Number.isInteger(written) || written <= 0 || written > remaining.length) {
      throw kernel.fail("EIO", "write returned an invalid byte count", "write");
    }
    offset += written;
  }
}

const operations = {
  readFile: define("open", function* (path, options) {
    if (typeof path === "number") {
      const chunks = [];
      for (;;) {
        const reply = yield { op: "read", fd: path, len: READ_CHUNK };
        if (reply.value.length === 0) {
          break;
        }
        chunks.push(reply.value);
      }
      return decode(Buffer.concat(chunks), encodingOf(options));
    }
    const reply = yield { op: "readFile", path: pathOf(path) };
    return decode(reply.value, encodingOf(options));
  }),
  writeFile: define("open", function* (path, data, options) {
    const encoding = encodingOf(options);
    if (typeof path === "number") {
      yield* writeAll(path, bytesOf(data, encoding));
      return undefined;
    }
    yield {
      op: "writeFile",
      path: pathOf(path),
      data: bytesOf(data, encoding),
      flags: openFlags(options?.flag ?? "w"),
      mode: options?.mode ?? undefined,
    };
    return undefined;
  }),
  control: define("control", function* (path, name, value) {
    const request = { op: "control", path: pathOf(path), name: String(name) };
    if (value !== undefined) {
      request.value = value;
    }
    const reply = yield request;
    return reply.value;
  }),
  appendFile: define("open", function* (path, data, options) {
    if (typeof path === "number") {
      yield* writeAll(path, bytesOf(data, encodingOf(options)));
      return undefined;
    }
    yield {
      op: "writeFile",
      path: pathOf(path),
      data: bytesOf(data, encodingOf(options)),
      flags: openFlags(options?.flag ?? "a"),
      mode: options?.mode ?? undefined,
    };
    return undefined;
  }),
  stat: define("stat", function* (path) {
    const reply = yield { op: "stat", path: pathOf(path), follow: true };
    return new Stats(reply.value);
  }),
  lstat: define("lstat", function* (path) {
    const reply = yield { op: "stat", path: pathOf(path), follow: false };
    return new Stats(reply.value);
  }),
  fstat: define("fstat", function* (fd) {
    const reply = yield { op: "fstat", fd };
    return new Stats(reply.value);
  }),
  readdir: define("scandir", function* (path, options) {
    const directory = pathOf(path);
    const entries = [];
    let cursor = null;
    do {
      const reply = yield { op: "readdir", path: directory, cursor };
      entries.push(...reply.value.entries);
      cursor = reply.value.next;
    } while (cursor !== null);
    if (options?.withFileTypes) {
      return entries.map((entry) => new Dirent(entry, directory));
    }
    return entries.map((entry) => entry.name);
  }),
  mkdir: define("mkdir", function* (path, options) {
    const recursive = typeof options === "object" && options !== null && Boolean(options.recursive);
    const mode = typeof options === "number" ? options : (options?.mode ?? undefined);
    yield { op: "mkdir", path: pathOf(path), recursive, mode };
    return undefined;
  }),
  mkdtemp: define("mkdtemp", function* (prefix) {
    for (;;) {
      const reply = yield { op: "random", len: 6 };
      const suffix = reply.value
        .map((byte) => "abcdefghijklmnopqrstuvwxyz0123456789"[byte % 36])
        .join("");
      const path = `${pathOf(prefix)}${suffix}`;
      try {
        yield { op: "mkdir", path, recursive: false, mode: 0o700 };
        return path;
      } catch (error) {
        if (error.code !== "EEXIST") {
          throw error;
        }
      }
    }
  }),
  rm: define("rm", function* (path, options) {
    try {
      yield { op: "remove", path: pathOf(path), kind: options?.recursive ? "recursive" : "file" };
    } catch (error) {
      if (!(options?.force && error.code === "ENOENT")) {
        throw error;
      }
    }
    return undefined;
  }),
  rmdir: define("rmdir", function* (path, options) {
    yield { op: "remove", path: pathOf(path), kind: options?.recursive ? "recursive" : "emptyDir" };
    return undefined;
  }),
  unlink: define("unlink", function* (path) {
    yield { op: "remove", path: pathOf(path), kind: "file" };
    return undefined;
  }),
  rename: define("rename", function* (from, to) {
    yield { op: "rename", from: pathOf(from), to: pathOf(to), mode: "replace" };
    return undefined;
  }),
  copyFile: define("copyfile", function* (from, to, mode) {
    yield {
      op: "copy",
      from: pathOf(from),
      to: pathOf(to),
      recursive: false,
      noReplace: Boolean((mode ?? 0) & constants.COPYFILE_EXCL),
    };
    return undefined;
  }),
  cp: define("cp", function* (from, to, options) {
    yield {
      op: "copy",
      from: pathOf(from),
      to: pathOf(to),
      recursive: Boolean(options?.recursive),
      noReplace: options?.force === false || Boolean(options?.errorOnExist),
    };
    return undefined;
  }),
  symlink: define("symlink", function* (target, path) {
    yield { op: "symlink", target: pathOf(target), path: pathOf(path) };
    return undefined;
  }),
  readlink: define("readlink", function* (path) {
    const reply = yield { op: "readlink", path: pathOf(path) };
    return reply.value;
  }),
  link: define("link", function* (existing, path) {
    yield { op: "link", existing: pathOf(existing), new: pathOf(path) };
    return undefined;
  }),
  realpath: define("realpath", function* (path) {
    let input = pathOf(path);
    if (!input.startsWith("/")) {
      const cwd = (yield { op: "cwd" }).value;
      input = `${cwd === "/" ? "" : cwd}/${input}`;
    }
    let pending = input.split("/");
    const resolved = [];
    let hops = 0;
    while (pending.length > 0) {
      const segment = pending.shift();
      if (segment === "" || segment === ".") {
        continue;
      }
      if (segment === "..") {
        resolved.pop();
        continue;
      }
      const current = `/${[...resolved, segment].join("/")}`;
      const metadata = yield { op: "stat", path: current, follow: false };
      if (metadata.value.kind !== "symlink") {
        resolved.push(segment);
        continue;
      }
      hops += 1;
      if (hops > 40) {
        throw kernel.fail("ELOOP", "too many symbolic links", "realpath", input);
      }
      const target = (yield { op: "readlink", path: current }).value;
      if (target.startsWith("/")) {
        resolved.length = 0;
      }
      pending = [...target.split("/"), ...pending];
    }
    return `/${resolved.join("/")}`;
  }),
  chmod: define("chmod", function* (path, mode) {
    yield {
      op: "setAttr",
      target: { path: { path: pathOf(path), follow: true } },
      mode: typeof mode === "string" ? parseInt(mode, 8) : mode,
    };
    return undefined;
  }),
  fchmod: define("fchmod", function* (fd, mode) {
    yield { op: "setAttr", target: { fd }, mode: typeof mode === "string" ? parseInt(mode, 8) : mode };
    return undefined;
  }),
  utimes: define("utime", function* (path, atime, mtime) {
    yield {
      op: "setAttr",
      target: { path: { path: pathOf(path), follow: true } },
      atime: timeSet(atime),
      mtime: timeSet(mtime),
    };
    return undefined;
  }),
  futimes: define("futime", function* (fd, atime, mtime) {
    yield { op: "setAttr", target: { fd }, atime: timeSet(atime), mtime: timeSet(mtime) };
    return undefined;
  }),
  truncate: define("open", function* (path, len) {
    yield { op: "setAttr", target: { path: { path: pathOf(path), follow: true } }, size: len ?? 0 };
    return undefined;
  }),
  ftruncate: define("ftruncate", function* (fd, len) {
    yield { op: "setAttr", target: { fd }, size: len ?? 0 };
    return undefined;
  }),
  access: define("access", function* (path, mode) {
    const bits = mode ?? constants.F_OK;
    yield {
      op: "access",
      path: pathOf(path),
      mode: {
        read: Boolean(bits & constants.R_OK),
        write: Boolean(bits & constants.W_OK),
        execute: Boolean(bits & constants.X_OK),
      },
    };
    return undefined;
  }),
  exists: define("stat", function* (path) {
    try {
      yield { op: "stat", path: pathOf(path), follow: true };
      return true;
    } catch {
      return false;
    }
  }),
  open: define("open", function* (path, flags, mode) {
    const reply = yield { op: "open", path: pathOf(path), flags: openFlags(flags), mode: mode ?? undefined };
    return reply.value;
  }),
  close: define("close", function* (fd) {
    yield { op: "close", fd };
    return undefined;
  }),
  read: define("read", function* (fd, buffer, offset, length, position) {
    const start = offset ?? 0;
    const len = length ?? buffer.byteLength - start;
    const reply = yield {
      op: "read",
      fd,
      len,
      offset: typeof position === "number" && position >= 0 ? position : null,
    };
    const view = new Uint8Array(buffer.buffer ?? buffer, buffer.byteOffset ?? 0, buffer.byteLength);
    view.set(reply.value, start);
    return reply.value.length;
  }),
  write: define("write", function* (fd, data, offset, length, position) {
    let bytes;
    let at = null;
    if (typeof data === "string") {
      bytes = bytesOf(data, typeof length === "string" ? length : "utf8");
      at = typeof offset === "number" ? offset : null;
    } else {
      const all = bytesOf(data);
      const start = offset ?? 0;
      bytes = all.subarray(start, start + (length ?? all.length - start));
      at = typeof position === "number" ? position : null;
    }
    const reply = yield { op: "write", fd, data: bytes, offset: at };
    return reply.value;
  }),
  fsync: define("fsync", function* (fd) {
    yield { op: "sync", fd, dataOnly: false };
    return undefined;
  }),
  fdatasync: define("fdatasync", function* (fd) {
    yield { op: "sync", fd, dataOnly: true };
    return undefined;
  }),
};

function callbackOf(args) {
  return typeof args[args.length - 1] === "function" ? args.pop() : null;
}

function withCallback(asyncOperation) {
  return (...args) => {
    const callback = callbackOf(args);
    const promise = asyncOperation(...args);
    if (callback) {
      promise.then(
        (value) => callback(null, value),
        (error) => callback(error),
      );
    }
  };
}

const names = Object.keys(operations);
const syncs = Object.fromEntries(names.map((name) => [`${name}Sync`, operations[name].sync]));
const callbacks = Object.fromEntries(
  names.map((name) => [name, name === "exists" ? exists : withCallback(operations[name].async)]),
);

// Node's `exists` calls back with a bare boolean, not an error and a value.
function exists(path, callback) {
  operations.exists.async(path).then((found) => callback?.(found));
}

// The operations on a file name; the rest take an open fd or aren't promises.
const OPERATIONS_BY_FD = new Set([
  "fstat",
  "fchmod",
  "futimes",
  "ftruncate",
  "exists",
  "open",
  "close",
  "read",
  "write",
  "fsync",
  "fdatasync",
]);

export const promises = {
  ...Object.fromEntries(
    names.filter((name) => !OPERATIONS_BY_FD.has(name)).map((name) => [name, operations[name].async]),
  ),
  constants,
};

// The names below must match `operations`: ES modules can't export a computed
// list, so each name is listed once more here.
export const {
  readFileSync,
  writeFileSync,
  appendFileSync,
  controlSync,
  statSync,
  lstatSync,
  fstatSync,
  readdirSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  rmdirSync,
  unlinkSync,
  renameSync,
  copyFileSync,
  cpSync,
  symlinkSync,
  readlinkSync,
  linkSync,
  realpathSync,
  chmodSync,
  fchmodSync,
  utimesSync,
  futimesSync,
  truncateSync,
  ftruncateSync,
  accessSync,
  existsSync,
  openSync,
  closeSync,
  readSync,
  writeSync,
  fsyncSync,
  fdatasyncSync,
} = syncs;

export const {
  readFile,
  writeFile,
  appendFile,
  control,
  stat,
  lstat,
  fstat,
  readdir,
  mkdir,
  mkdtemp,
  rm,
  rmdir,
  unlink,
  rename,
  copyFile,
  cp,
  symlink,
  readlink,
  link,
  realpath,
  chmod,
  fchmod,
  utimes,
  futimes,
  truncate,
  ftruncate,
  access,
  open,
  close,
  read,
  write,
  fsync,
  fdatasync,
} = callbacks;

export { exists };

export default {
  constants,
  Stats,
  Dirent,
  ...syncs,
  ...callbacks,
  promises,
};

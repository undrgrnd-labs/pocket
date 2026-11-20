import { EventEmitter } from "events";

const kernel = globalThis.__tick;
const { bytesOf, decode } = kernel;
// The most one read or write moves; `pocket_abi::READ_CHUNK`.
const CHUNK = 65536;
const SIGNALS = { int: "SIGINT", term: "SIGTERM", kill: "SIGKILL" };
const WIRE = { SIGINT: "int", 2: "int", SIGTERM: "term", 15: "term", SIGKILL: "kill", 9: "kill" };

function signalOf(status) {
  return status.signal ? SIGNALS[status.signal] : null;
}

function codeOf(status) {
  return status.signal ? null : status.code;
}

function normalize(args, options) {
  if (!Array.isArray(args)) {
    return [[], args ?? {}];
  }

  return [args.map(String), options ?? {}];
}

function stdioOf(options, fallback) {
  const stdio = options.stdio ?? fallback;
  const list = typeof stdio === "string" ? [stdio, stdio, stdio] : [...stdio];
  while (list.length < 3) {
    list.push("pipe");
  }

  return list.slice(0, 3).map((entry) => {
    if (entry === undefined || entry === null || entry === "pipe" || entry === "overlapped") {
      return "pipe";
    }
    if (entry === "inherit") {
      return "inherit";
    }
    if (entry === "ignore") {
      return "null";
    }
    if (typeof entry === "number") {
      return { fd: entry };
    }
    if (typeof entry === "object" && typeof entry.fd === "number") {
      return { fd: entry.fd };
    }

    throw new TypeError(`unsupported stdio: ${entry}`);
  });
}

function spawnRequest(file, args, options, stdio) {
  const env = Object.entries(options.env ?? process.env).map(([name, value]) => [name, String(value)]);
  return {
    op: "spawn",
    program: String(file),
    args,
    env,
    cwd: options.cwd === undefined || options.cwd === null ? null : String(options.cwd),
    stdio,
    fds: [],
  };
}

function* exchange(file, args, options, fallback) {
  const input = options.input === undefined || options.input === null ? null : bytesOf(options.input, options.encoding);
  const stdio = stdioOf(options, fallback);
  if (input !== null) {
    stdio[0] = "pipe";
  }
  const spawned = (yield spawnRequest(file, args, options, stdio)).value;
  let [stdin, stdout, stderr] = spawned.pipes;
  const data = input ?? new Uint8Array(0);
  const out = [];
  const err = [];
  let offset = 0;

  while (stdin !== null || stdout !== null || stderr !== null) {
    if (stdin !== null && offset >= data.length) {
      yield { op: "close", fd: stdin };
      stdin = null;
      continue;
    }
    const interests = [];
    if (stdin !== null) {
      interests.push([stdin, "writable"]);
    }
    if (stdout !== null) {
      interests.push([stdout, "readable"]);
    }
    if (stderr !== null) {
      interests.push([stderr, "readable"]);
    }
    const ready = (yield { op: "poll", interests }).value;
    for (const [fd] of ready) {
      if (fd === stdin) {
        try {
          offset += (yield { op: "write", fd, data: data.subarray(offset, offset + CHUNK) }).value;
        } catch (error) {
          if (error.code !== "EPIPE") {
            throw error;
          }
          offset = data.length;
        }
        continue;
      }
      const chunk = (yield { op: "read", fd, len: CHUNK }).value;
      if (chunk.length > 0) {
        (fd === stdout ? out : err).push(chunk);
        continue;
      }
      yield { op: "close", fd };
      if (fd === stdout) {
        stdout = null;
      } else {
        stderr = null;
      }
    }
  }

  const [, status] = (yield { op: "wait", pid: spawned.pid }).value;
  return { pid: spawned.pid, status: codeOf(status), signal: signalOf(status), stdout: Buffer.concat(out), stderr: Buffer.concat(err) };
}

// Runs a command to completion. Errors from the kernel carry `syscall` and
// `path`, naming the program, as they do for `fs`.
function runSync(file, args, options, fallback) {
  return kernel.runSync("spawn", String(file), exchange(file, args, options, fallback));
}

function runAsync(file, args, options, fallback) {
  return kernel.runAsync("spawn", String(file), exchange(file, args, options, fallback));
}

function describe(file, args) {
  return [file, ...args].join(" ");
}

function failure(file, args, result, encoding) {
  const stderr = decode(result.stderr, encoding);
  const error = new Error(`Command failed: ${describe(file, args)}${stderr.length > 0 ? `\n${stderr}` : ""}`);
  error.status = result.status;
  error.code = result.status;
  error.signal = result.signal;
  error.pid = result.pid;
  error.stdout = decode(result.stdout, encoding);
  error.stderr = stderr;
  return error;
}

function shaped(result, encoding) {
  const stdout = decode(result.stdout, encoding);
  const stderr = decode(result.stderr, encoding);
  return { ...result, stdout, stderr, output: [null, stdout, stderr] };
}

function failed(error) {
  return { pid: 0, status: null, signal: null, stdout: null, stderr: null, output: null, error };
}

export function spawnSync(file, args, options) {
  [args, options] = normalize(args, options);
  try {
    return shaped(runSync(file, args, options, "pipe"), options.encoding);
  } catch (error) {
    return failed(error);
  }
}

export function execFileSync(file, args, options) {
  [args, options] = normalize(args, options);
  const result = runSync(file, args, options, ["pipe", "pipe", "inherit"]);
  if (result.status !== 0) {
    throw failure(file, args, result, options.encoding);
  }

  return decode(result.stdout, options.encoding);
}

export function execFile(file, args, options, callback) {
  if (typeof args === "function") {
    callback = args;
    args = [];
    options = {};
  } else if (typeof options === "function") {
    callback = options;
    options = undefined;
  }
  [args, options] = normalize(args, options);
  const encoding = options.encoding ?? "utf8";
  const outcome = runAsync(file, args, options, "pipe").then((result) => {
    if (result.status !== 0) {
      throw failure(file, args, result, encoding);
    }
    return { stdout: decode(result.stdout, encoding), stderr: decode(result.stderr, encoding) };
  });
  if (typeof callback !== "function") {
    return outcome;
  }
  outcome.then(
    ({ stdout, stderr }) => callback(null, stdout, stderr),
    (error) => callback(error, error.stdout, error.stderr),
  );
  return undefined;
}

class Readable extends EventEmitter {
  constructor(fd) {
    super();
    this.fd = fd;
    this.encoding = null;
  }

  setEncoding(encoding) {
    this.encoding = encoding;
    return this;
  }

  async pump() {
    for (;;) {
      const chunk = (await kernel.submit({ op: "read", fd: this.fd, len: CHUNK })).value;
      if (chunk.length === 0) {
        await kernel.submit({ op: "close", fd: this.fd });
        this.emit("end");
        this.emit("close");
        return;
      }
      const bytes = Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
      this.emit("data", this.encoding ? bytes.toString(this.encoding) : bytes);
    }
  }
}

class Writable extends EventEmitter {
  constructor(fd) {
    super();
    this.fd = fd;
    this.queue = Promise.resolve();
    this.ended = false;
  }

  // Reports a failed write as Node does: to the callback, to an `error`
  // listener, and as an uncaught exception when neither is there to hear it.
  raise(error, callback) {
    callback?.(error);
    if (this.listenerCount("error") > 0) {
      this.emit("error", error);
    } else if (!callback) {
      setTimeout(() => {
        throw error;
      }, 0);
    }
  }

  write(data, encoding, callback) {
    if (typeof encoding === "function") {
      callback = encoding;
      encoding = undefined;
    }
    if (this.ended) {
      const error = new Error("write after end");
      error.code = "ERR_STREAM_WRITE_AFTER_END";
      Promise.resolve().then(() => this.raise(error, callback));
      return false;
    }
    const bytes = bytesOf(data, encoding);
    this.queue = this.queue.then(async () => {
      let rest = bytes;
      try {
        while (rest.length > 0) {
          rest = rest.subarray((await kernel.submit({ op: "write", fd: this.fd, data: rest })).value);
        }
        callback?.();
      } catch (error) {
        this.raise(error, callback);
      }
    });
    return true;
  }

  end(data, encoding, callback) {
    if (typeof data === "function") {
      callback = data;
      data = undefined;
    }
    if (data !== undefined && data !== null) {
      this.write(data, encoding);
    }
    if (this.ended) {
      return this;
    }
    // Ending closes the fd behind every write queued so far; a write after
    // this point is refused instead of reaching a closed or reused fd.
    this.ended = true;
    this.queue = this.queue.then(async () => {
      await kernel.submit({ op: "close", fd: this.fd });
      this.emit("finish");
      this.emit("close");
      callback?.();
    });
    return this;
  }
}

class ChildProcess extends EventEmitter {
  constructor() {
    super();
    this.pid = undefined;
    this.exitCode = null;
    this.signalCode = null;
    this.stdin = null;
    this.stdout = null;
    this.stderr = null;
    this.killed = false;
  }

  kill(signal = "SIGTERM") {
    const wire = Object.hasOwn(WIRE, signal) ? WIRE[signal] : undefined;
    if (wire === undefined) {
      const error = new TypeError(`Unknown signal: ${signal}`);
      error.code = "ERR_UNKNOWN_SIGNAL";
      throw error;
    }
    if (this.pid === undefined || this.exitCode !== null || this.signalCode !== null) {
      return false;
    }
    try {
      kernel.block({ op: "kill", pid: this.pid, signal: wire });
    } catch (error) {
      if (error.code !== "ESRCH") {
        Promise.resolve().then(() => this.emit("error", error));
      }
      return false;
    }
    this.killed = true;
    return true;
  }
}

export function spawn(file, args, options) {
  [args, options] = normalize(args, options);
  const child = new ChildProcess();
  let spawned;
  try {
    spawned = kernel.block(spawnRequest(file, args, options, stdioOf(options, "pipe"))).value;
  } catch (error) {
    Promise.resolve().then(() => child.emit("error", error));
    return child;
  }
  child.pid = spawned.pid;
  const [stdin, stdout, stderr] = spawned.pipes;
  child.stdin = stdin === null ? null : new Writable(stdin);
  child.stdout = stdout === null ? null : new Readable(stdout);
  child.stderr = stderr === null ? null : new Readable(stderr);
  Promise.resolve()
    .then(() => Promise.all([child.stdout?.pump(), child.stderr?.pump()]))
    .then(() => kernel.submit({ op: "wait", pid: spawned.pid }))
    .then(
      (reply) => {
        const status = reply.value[1];
        const code = codeOf(status);
        const signal = signalOf(status);
        child.exitCode = code;
        child.signalCode = signal;
        child.emit("exit", code, signal);
        child.emit("close", code, signal);
      },
      (error) => child.emit("error", error),
    );
  return child;
}

export default { spawn, spawnSync, execFile, execFileSync, ChildProcess };

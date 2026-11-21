(() => {
  const kernel = globalThis.__tick;
  const format = globalThis.__tick_format;
  let argv = null;
  let env = null;
  let exitCode;

  function writer(fd) {
    return {
      fd,
      isTTY: false,
      write(data, encoding, callback) {
        if (typeof encoding === "function") {
          callback = encoding;
          encoding = undefined;
        }
        let rest = kernel.bytesOf(data, encoding);
        while (rest.length > 0) {
          rest = rest.subarray(kernel.block({ op: "write", fd, data: rest }).value);
        }
        callback?.();
        return true;
      },
    };
  }

  class ProcessExit extends Error {
    constructor(code) {
      super(`process.exit(${code})`);
      this.name = "ProcessExit";
      this.code = code;
    }
  }

  // An exit status is an integer, or a string of one, as in Node.
  function statusOf(code) {
    if (code === undefined || code === null) {
      return 0;
    }
    const number = typeof code === "string" && code.trim() !== "" ? Number(code) : code;
    if (!Number.isInteger(number)) {
      const error = new TypeError(`The "code" argument must be an integer. Received ${String(code)}`);
      error.code = "ERR_INVALID_ARG_TYPE";
      throw error;
    }

    return number | 0;
  }

  function record(code) {
    const status = statusOf(code);
    kernel.block({ op: "exit", code: status });
    return status;
  }

  globalThis.process = {
    get argv() {
      argv ??= kernel.block({ op: "args" }).value;
      return argv;
    },
    get env() {
      env ??= Object.fromEntries(kernel.block({ op: "environ" }).value);
      return env;
    },
    get exitCode() {
      return exitCode;
    },
    set exitCode(code) {
      exitCode = record(code);
    },
    cwd() {
      return kernel.block({ op: "cwd" }).value;
    },
    chdir(path) {
      kernel.block({ op: "chdir", path: String(path) });
    },
    exit(code) {
      const status = record(code ?? exitCode);
      kernel.halt();
      throw new ProcessExit(status);
    },
    platform: "linux",
    stdin: { fd: 0, isTTY: false },
    stdout: writer(1),
    stderr: writer(2),
  };

  const print = (stream) => (...values) => {
    stream.write(`${format(...values)}\n`);
  };
  globalThis.console = {
    log: print(process.stdout),
    info: print(process.stdout),
    debug: print(process.stdout),
    warn: print(process.stderr),
    error: print(process.stderr),
  };
})();

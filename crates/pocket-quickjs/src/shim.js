(() => {
"use strict";
const WeakMapType = WeakMap;
const rememberTransaction = Function.prototype.call.bind(WeakMap.prototype.set);
const transactionFailure = Function.prototype.call.bind(WeakMap.prototype.get);
const decodeError = JSON.parse;
const encodeRequest = JSON.stringify;
const defineProperty = Object.defineProperty;
const isArray = Array.isArray;
const isView = ArrayBuffer.isView;
const ErrorType = Error;
const submitCall = globalThis.__tick_submit;
const blockCall = globalThis.__tick_block;
const invokeLibrary = globalThis.__tick_invoke;
let transactionFailures = new WeakMapType();

const state = {
  nextId: 1,
  pending: new Map(),
  result: { status: "pending" },
  fault: null,
  timers: new Map(),
  rejections: new Map(),
  exited: false,
  untilIdle: false,
};

globalThis.__tick = {};
defineProperty(globalThis.__tick, "untilIdle", {
  get() { return state.untilIdle; },
  set(value) { state.untilIdle = value; },
});

// After process.exit nothing more may happen: timers stop firing, completions
// are dropped, and any code still queued can't reach the kernel.
function refuseAfterExit(state) {
  if (state.exited) {
    throw new Error("the process has exited");
  }
}

// Typed arrays in a request travel beside its JSON, not inside it: each is
// swapped for a `{ $buf: index }` marker and pushed onto `buffers`.
function detach(request, buffers) {
  let detached = request;
  if (ArrayBuffer.isView(request.data)) {
    buffers.push(request.data);
    detached = { ...detached, data: { $buf: buffers.length - 1 } };
  }
  if (request.body !== null && typeof request.body === "object" && ArrayBuffer.isView(request.body.bytes)) {
    buffers.push(request.body.bytes);
    detached = { ...detached, body: { bytes: { $buf: buffers.length - 1 } } };
  }
  return detached;
}

function attach(value, buffers) {
  if (value === null || typeof value !== "object") {
    return value;
  }
  if (Array.isArray(value)) {
    for (let index = 0; index < value.length; index++) {
      value[index] = attach(value[index], buffers);
    }
    return value;
  }
  if (typeof value.$buf === "number") {
    return buffers[value.$buf];
  }
  for (const key of Object.keys(value)) {
    value[key] = attach(value[key], buffers);
  }
  return value;
}

function decodeReply(delivered) {
  if (typeof delivered === "string") {
    return decodeError(delivered).Ok;
  }
  if (!isArray(delivered)) throw delivered;
  const [header, buffers] = delivered;
  return attach(decodeError(header), buffers).Ok;
}

function exception(original, transaction) {
  const error = decodeError(original);
  const exception = new ErrorType(error.message);
  for (const [name, value] of [["code", error.errno], ["errno", error.errno]]) {
    defineProperty(exception, name, { value, writable: true, configurable: true, enumerable: true });
  }
  if (transaction) {
    rememberTransaction(transactionFailures, exception, original);
    defineProperty(exception, "transaction", { value: error.transaction, writable: true, configurable: true, enumerable: true });
  }
  return exception;
}

globalThis.__tick_invoke = function (library, request) {
  const result = invokeLibrary(library, request);
  if (!isView(result)) throw result;
  return result;
};

globalThis.__tick.submit = function (request) {
  refuseAfterExit(state);
  const id = state.nextId++;
  const buffers = [];
  const ready = submitCall(id, encodeRequest(detach(request, buffers)), buffers);
  if (ready !== null && ready !== undefined) {
    try {
      return Promise.resolve(decodeReply(ready));
    } catch (error) {
      return Promise.reject(error);
    }
  }

  return new Promise((resolve, reject) => {
    state.pending.set(id, { resolve, reject });
  });
};

globalThis.__tick.block = function (request) {
  refuseAfterExit(state);
  const buffers = [];
  return decodeReply(blockCall(encodeRequest(detach(request, buffers)), buffers));
};

// Helpers the other shims share. A program's own source never needs them.

// The bytes of a string, buffer or view, without copying a view.
globalThis.__tick.bytesOf = function (data, encoding) {
  if (typeof data === "string") {
    return Buffer.from(data, encoding ?? "utf8");
  }
  if (data instanceof ArrayBuffer) {
    return new Uint8Array(data);
  }
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }

  return Buffer.from(String(data), "utf8");
};

// Bytes as a Buffer, or as a string when an encoding is asked for.
globalThis.__tick.decode = function (bytes, encoding) {
  const buffer = ArrayBuffer.isView(bytes)
    ? Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    : Buffer.from(bytes);
  return encoding && encoding !== "buffer" ? buffer.toString(encoding) : buffer;
};

// Gives a failed syscall Node's shape: `syscall`, `path` and a message that
// starts with the errno.
function annotate(error, syscall, path) {
  if (error && typeof error === "object" && error.code) {
    error.syscall = syscall;
    if (path !== undefined) {
      error.path = path;
    }
    if (!String(error.message).startsWith(error.code)) {
      error.message = `${error.code}: ${error.message}, ${syscall}${path === undefined ? "" : ` '${path}'`}`;
    }
  }

  return error;
}

// An error the shim itself raises, with a string errno like the kernel's.
globalThis.__tick.fail = function (code, message, syscall, path) {
  const error = new Error(message);
  error.code = code;
  error.errno = code;
  return annotate(error, syscall, path);
};

// Drives a generator of requests: each yielded request is sent to the
// kernel, and its reply, or its error with `syscall` and `path` attached, goes
// back into the generator.
globalThis.__tick.runSync = function (syscall, path, steps) {
  const kernel = globalThis.__tick;
  let step = steps.next();
  while (!step.done) {
    let reply;
    let failure;
    try {
      reply = kernel.block(step.value);
    } catch (error) {
      failure = annotate(error, syscall, path);
    }
    step = failure === undefined ? steps.next(reply) : steps.throw(failure);
  }

  return step.value;
};

globalThis.__tick.runAsync = async function (syscall, path, steps) {
  const kernel = globalThis.__tick;
  let step = steps.next();
  while (!step.done) {
    let reply;
    let failure;
    try {
      reply = await kernel.submit(step.value);
    } catch (error) {
      failure = annotate(error, syscall, path);
    }
    step = failure === undefined ? steps.next(reply) : steps.throw(failure);
  }

  return step.value;
};

// Ends the program: timers stop and nothing more reaches the kernel.
globalThis.__tick.halt = function () {
  state.exited = true;
  state.timers.clear();
};

globalThis.setTimeout = function (callback, delay, ...args) {
  const id = state.nextId++;
  state.timers.set(id, {
    due: Date.now() + Math.max(0, delay || 0),
    callback,
    args,
  });

  return id;
};

globalThis.clearTimeout = function (id) {
  state.timers.delete(id);
};

globalThis.setInterval = function (callback, delay, ...args) {
  const id = state.nextId++;
  const period = Math.max(1, delay || 0);
  const arm = () => state.timers.set(id, { due: Date.now() + period, callback: repeat, args });
  const repeat = (...values) => {
    arm();
    callback(...values);
  };
  arm();

  return id;
};

globalThis.clearInterval = globalThis.clearTimeout;

for (const name of ["setImmediate", "clearImmediate"]) {
  delete globalThis[name];
}

{
  const listeners = new WeakMap();

  globalThis.AbortSignal = class AbortSignal {
    aborted = false;
    reason = undefined;
    onabort = null;

    constructor() {
      listeners.set(this, new Set());
    }

    addEventListener(type, listener) {
      if (type === "abort") {
        listeners.get(this).add(listener);
      }
    }

    removeEventListener(type, listener) {
      if (type === "abort") {
        listeners.get(this).delete(listener);
      }
    }

    throwIfAborted() {
      if (this.aborted) {
        throw this.reason;
      }
    }
  };

  globalThis.AbortController = class AbortController {
    signal = new AbortSignal();

    abort(reason) {
      const signal = this.signal;
      if (signal.aborted) {
        return;
      }
      signal.aborted = true;
      if (reason === undefined) {
        signal.reason = new Error("This operation was aborted");
        signal.reason.name = "AbortError";
      } else {
        signal.reason = reason;
      }
      const event = { type: "abort", target: signal };
      for (const listener of [...listeners.get(signal), signal.onabort]) {
        listener?.call(signal, event);
      }
    }
  };
}

globalThis.crypto = {
  getRandomValues(array) {
    if (!ArrayBuffer.isView(array) || array instanceof DataView || array instanceof Float32Array || array instanceof Float64Array) {
      throw new TypeError("getRandomValues takes an integer typed array");
    }
    const bytes = new Uint8Array(array.buffer, array.byteOffset, array.byteLength);
    for (let filled = 0; filled < bytes.length; ) {
      const random = globalThis.__tick.block({ op: "random", len: bytes.length - filled }).value;
      bytes.set(random, filled);
      filled += random.length;
    }

    return array;
  },

  randomUUID() {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = [...bytes].map((byte) => byte.toString(16).padStart(2, "0")).join("");

    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
  },
};

function fire() {
  if (state.exited) {
    return 0;
  }
  const now = Date.now();
  const due = [...state.timers.entries()].filter(([, timer]) => timer.due <= now);
  due.sort((left, right) => left[1].due - right[1].due);
  for (const [id, timer] of due) {
    if (state.exited) {
      break;
    }
    if (state.timers.get(id) !== timer) {
      continue;
    }
    state.timers.delete(id);
    try {
      timer.callback(...timer.args);
    } catch (error) {
      state.fault = state.fault ?? failure(error);
    }
  }

  return due.length;
};

globalThis.call = function (name, args, effect) {
  return globalThis.__tick
    .submit({ op: "call", name, arguments: args ?? null, effect: effect ?? null })
    .then((reply) => reply.value);
};

function utf8(text) {
  return Buffer.from(String(text), "utf8");
}

function bodyBytes(body) {
  if (body instanceof ArrayBuffer) {
    return new Uint8Array(body.slice(0));
  }
  if (ArrayBuffer.isView(body)) {
    return new Uint8Array(body.buffer.slice(body.byteOffset, body.byteOffset + body.byteLength));
  }
  return utf8(body);
}

// Headers are an object or a list of [name, value] pairs; a list can repeat a
// name. The response's headers keep the network's pairs in order: `get` joins
// repeats with ", " and `entries` yields each pair as it came.
globalThis.fetch = async function (input, init = {}) {
  const source = init.headers ?? {};
  const given = typeof source[Symbol.iterator] === "function" ? [...source] : Object.entries(source);
  const headers = given.map(([name, value]) => [String(name), String(value)]);
  const body =
    init.body === undefined || init.body === null ? "empty" : { bytes: bodyBytes(init.body) };
  const reply = await globalThis.__tick.submit({
    op: "fetch",
    method: (init.method ?? "GET").toUpperCase(),
    url: String(input),
    headers,
    body,
    response: "buffered",
    effect: init.effect ?? null,
  });
  const { status, headers: pairs, body: bytes } = reply.value;
  const all = (name) => {
    const wanted = String(name).toLowerCase();
    return pairs.filter(([key]) => key.toLowerCase() === wanted).map(([, value]) => value);
  };
  const text = () => Buffer.from(bytes).toString("utf8");

  return {
    status,
    ok: status >= 200 && status < 300,
    headers: {
      get: (name) => {
        const values = all(name);
        return values.length === 0 ? null : values.join(", ");
      },
      has: (name) => all(name).length > 0,
      getSetCookie: () => all("set-cookie"),
      entries: () => pairs.map(([name, value]) => [name, value])[Symbol.iterator](),
      [Symbol.iterator]() {
        return this.entries();
      },
    },
    text: async () => text(),
    json: async () => JSON.parse(text()),
    arrayBuffer: async () => Uint8Array.from(bytes).buffer,
  };
};

{
  const codes = {
    IndexSizeError: 1,
    HierarchyRequestError: 3,
    WrongDocumentError: 4,
    InvalidCharacterError: 5,
    NoModificationAllowedError: 7,
    NotFoundError: 8,
    NotSupportedError: 9,
    InvalidStateError: 11,
    SyntaxError: 12,
    InvalidModificationError: 13,
    NamespaceError: 14,
    InvalidAccessError: 15,
    TypeMismatchError: 17,
    SecurityError: 18,
    NetworkError: 19,
    AbortError: 20,
    URLMismatchError: 21,
    QuotaExceededError: 22,
    TimeoutError: 23,
    InvalidNodeTypeError: 24,
    DataCloneError: 25,
  };
  globalThis.DOMException = class DOMException extends Error {
    #name;

    constructor(message = "", name = "Error") {
      super(String(message));
      this.#name = String(name);
    }

    get name() {
      return this.#name;
    }

    get code() {
      return codes[this.#name] ?? 0;
    }
  };
}

{
  const lists = new WeakMap();
  const valid = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;
  const named = (name) => {
    const text = String(name);
    if (!valid.test(text)) {
      throw new TypeError(`Invalid header name: "${text}"`);
    }
    return text.toLowerCase();
  };
  const trimmed = (value) => {
    const text = String(value).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, "");
    if (/[\0\r\n]/.test(text)) {
      throw new TypeError(`Invalid header value: "${text}"`);
    }
    return text;
  };

  globalThis.Headers = class Headers {
    constructor(init) {
      lists.set(this, []);
      if (init === undefined || init === null) {
        return;
      }
      const pairs = typeof init[Symbol.iterator] === "function" ? init : Object.entries(init);
      for (const pair of pairs) {
        const [name, value, ...rest] = pair;
        if (value === undefined || rest.length > 0) {
          throw new TypeError("Each header pair must be a [name, value] list");
        }
        this.append(name, value);
      }
    }

    append(name, value) {
      lists.get(this).push([named(name), trimmed(value)]);
    }

    set(name, value) {
      const key = named(name);
      const list = lists.get(this).filter(([other]) => other !== key);
      list.push([key, trimmed(value)]);
      lists.set(this, list);
    }

    delete(name) {
      const key = named(name);
      lists.set(this, lists.get(this).filter(([other]) => other !== key));
    }

    get(name) {
      const key = named(name);
      const values = lists.get(this).filter(([other]) => other === key).map(([, value]) => value);
      return values.length === 0 ? null : values.join(", ");
    }

    has(name) {
      const key = named(name);
      return lists.get(this).some(([other]) => other === key);
    }

    getSetCookie() {
      return lists.get(this).filter(([key]) => key === "set-cookie").map(([, value]) => value);
    }

    forEach(callback, self) {
      for (const [name, value] of this) {
        callback.call(self, value, name, this);
      }
    }

    *entries() {
      const names = [...new Set(lists.get(this).map(([name]) => name))].sort();
      for (const name of names) {
        if (name === "set-cookie") {
          for (const value of this.getSetCookie()) {
            yield [name, value];
          }
        } else {
          yield [name, this.get(name)];
        }
      }
    }

    *keys() {
      for (const [name] of this.entries()) {
        yield name;
      }
    }

    *values() {
      for (const [, value] of this.entries()) {
        yield value;
      }
    }

    [Symbol.iterator]() {
      return this.entries();
    }
  };
}

for (const [name, operation] of [
  ["CompressionStream", "compress"],
  ["DecompressionStream", "decompress"],
]) {
  globalThis[name] = class {
    constructor(format) {
      if (!["gzip", "deflate", "deflate-raw"].includes(format)) {
        throw new TypeError(`Unsupported compression format: '${format}'`);
      }
      const codec = __zlibStream(operation, format);
      const pair = new TransformStream({
        transform(chunk, controller) {
          let bytes;
          if (chunk instanceof ArrayBuffer) {
            bytes = new Uint8Array(chunk);
          } else if (ArrayBuffer.isView(chunk)) {
            bytes = new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
          } else {
            throw new TypeError("The chunk must be an ArrayBuffer or a view of one");
          }
          const output = codec.push(bytes);
          if (output.length > 0) {
            controller.enqueue(output);
          }
        },
        flush(controller) {
          const output = codec.finish();
          if (output.length > 0) {
            controller.enqueue(output);
          }
        },
      });
      this.readable = pair.readable;
      this.writable = pair.writable;
    }
  };
}

function settle(id, payload) {
  const entry = state.pending.get(id);
  if (!entry || state.exited) {
    return;
  }

  state.pending.delete(id);
  try {
    entry.resolve(decodeReply(payload));
  } catch (error) {
    entry.reject(error);
  }
};

function reject(promise, reason, handled) {
  if (handled) {
    state.rejections.delete(promise);
    return;
  }

  state.rejections.set(promise, failure(reason));
};

function earliest(state) {
  let soonest = null;
  for (const timer of state.timers.values()) {
    if (soonest === null || timer.due < soonest) {
      soonest = timer.due;
    }
  }

  return soonest;
}

function status() {
  if (state.exited) {
    return { status: "done", output: "null" };
  }
  if (state.fault !== null) {
    return state.fault;
  }
  if (state.result.status === "failed") {
    return state.result;
  }
  // A rejection can still be handled while work is outstanding, unless the
  // result has settled: then the program is over and nothing can handle it.
  const settled = state.result.status !== "pending";
  const idle = state.pending.size === 0 && state.timers.size === 0;
  if (settled || idle) {
    for (const result of state.rejections.values()) {
      return result;
    }
  }
  if (settled && (idle || !state.untilIdle)) {
    return state.result;
  }

  return {
    status: "running",
    wakeAt: earliest(state),
    outstanding: state.pending.size,
  };
}

function failure(error, brief = false) {
  return { status: "failed", message: describe(error, brief), error };
}

function fault(error) {
  state.fault ??= failure(error);
}

function transaction(error) {
  return transactionFailure(transactionFailures, error);
}

function describe(error, brief = false) {
  try {
    if (error instanceof ErrorType) {
      const message = error.message;
      if (brief) return String(message);
      const name = error.name;
      const stack = error.stack;
      return stack ? `${name}: ${message}\n${stack}` : `${name}: ${message}`;
    }
    return String(error);
  } catch {
    return "an exception could not be described";
  }
}

function reset() {
  transactionFailures = new WeakMapType();
  state.result = { status: "pending" };
  state.exited = false;
  state.untilIdle = false;
  state.fault = null;
  state.pending.clear();
  state.timers.clear();
  state.rejections.clear();
};

function start(promise) {
  promise.then(
    (completion) => {
      const value = completion === undefined ? undefined : completion.value;
      let output;
      try {
        output = JSON.stringify(value);
      } catch (error) {
        const failed = failure(error, true);
        if (failed.status === "failed") {
          failed.message = `the program's result can't be represented as JSON: ${failed.message}`;
        }
        state.result = failed;
        return;
      }
      state.result = { status: "done", output: output ?? "null" };
    },
    (error) => {
      state.result = failure(error);
    },
  );
};

return { fire, settle, reject, status, reset, start, fault, exception, transaction };
})();

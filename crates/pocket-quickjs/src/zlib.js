const constants = Object.freeze({
  Z_NO_FLUSH: 0,
  Z_PARTIAL_FLUSH: 1,
  Z_SYNC_FLUSH: 2,
  Z_FULL_FLUSH: 3,
  Z_FINISH: 4,
  Z_BLOCK: 5,
  Z_OK: 0,
  Z_STREAM_END: 1,
  Z_NEED_DICT: 2,
  Z_ERRNO: -1,
  Z_STREAM_ERROR: -2,
  Z_DATA_ERROR: -3,
  Z_MEM_ERROR: -4,
  Z_BUF_ERROR: -5,
  Z_VERSION_ERROR: -6,
  Z_NO_COMPRESSION: 0,
  Z_BEST_SPEED: 1,
  Z_BEST_COMPRESSION: 9,
  Z_DEFAULT_COMPRESSION: -1,
  Z_FILTERED: 1,
  Z_HUFFMAN_ONLY: 2,
  Z_RLE: 3,
  Z_FIXED: 4,
  Z_DEFAULT_STRATEGY: 0,
});

function bytes(data) {
  if (typeof data === "string") {
    return Buffer.from(data, "utf8");
  }
  if (data instanceof ArrayBuffer) {
    return new Uint8Array(data);
  }
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  throw new TypeError('The "buffer" argument must be a string, Buffer, TypedArray, DataView or ArrayBuffer');
}

function run(operation, format, data, options) {
  const option =
    operation === "compress" ? (options?.level ?? constants.Z_DEFAULT_COMPRESSION) : (options?.maxOutputLength ?? Infinity);
  const output = __zlib(operation, format, bytes(data), option);
  if (operation === "compress" && options?.maxOutputLength !== undefined && output.length > options.maxOutputLength) {
    const error = new RangeError(`Cannot create a Buffer larger than ${options.maxOutputLength} bytes`);
    error.code = "ERR_BUFFER_TOO_LARGE";
    throw error;
  }
  return Buffer.from(output.buffer, output.byteOffset, output.byteLength);
}

function unzipFormat(data) {
  const view = bytes(data);
  return view[0] === 0x1f && view[1] === 0x8b ? "gzip" : "deflate";
}

const syncs = {
  gzipSync: (data, options) => run("compress", "gzip", data, options),
  gunzipSync: (data, options) => run("decompress", "gzip", data, options),
  deflateSync: (data, options) => run("compress", "deflate", data, options),
  inflateSync: (data, options) => run("decompress", "deflate", data, options),
  deflateRawSync: (data, options) => run("compress", "deflate-raw", data, options),
  inflateRawSync: (data, options) => run("decompress", "deflate-raw", data, options),
  unzipSync: (data, options) => run("decompress", unzipFormat(data), data, options),
};

function callback(sync) {
  return (data, options, done) => {
    if (typeof options === "function") {
      done = options;
      options = undefined;
    }
    let result;
    let failure = null;
    try {
      result = sync(data, options);
    } catch (error) {
      failure = error;
    }
    Promise.resolve().then(() => done(failure, result));
  };
}

export const { gzipSync, gunzipSync, deflateSync, inflateSync, deflateRawSync, inflateRawSync, unzipSync } = syncs;
export const gzip = callback(gzipSync);
export const gunzip = callback(gunzipSync);
export const deflate = callback(deflateSync);
export const inflate = callback(inflateSync);
export const deflateRaw = callback(deflateRawSync);
export const inflateRaw = callback(inflateRawSync);
export const unzip = callback(unzipSync);
export { constants };

export default {
  constants,
  ...syncs,
  gzip,
  gunzip,
  deflate,
  inflate,
  deflateRaw,
  inflateRaw,
  unzip,
};

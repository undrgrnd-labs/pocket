// libpocket: what a WASI guest links to run correctly under pocket-wasi.
//
// Link it whole into every C or Rust guest, before libc:
//
//   clang ... -Wl,--whole-archive libpocket.a -Wl,--no-whole-archive
//
// --whole-archive matters: libc only refers to some of these overrides weakly,
// and a weak reference never pulls a member out of an archive. pocket-wasi
// refuses modules that lack libpocket's __pocket_v1 export (src/abi.c).
//
// The imports below are the "pocket" Wasm import module that pocket-wasi
// provides next to wasi_snapshot_preview1. Each returns 0 or a WASI errno, which
// wasi-libc's errno values match.
#ifndef POCKET_H
#define POCKET_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// The fd a guest passes to a path_* call to resolve the path against the
// process's working directory, as the kernel keeps it. It is wasi-libc's
// AT_FDCWD, which no real descriptor can take.
#define POCKET_CWD_FD ((uint32_t)-2)

// Sets the process's working directory, like chdir(2). `path` need not be
// NUL-terminated.
__attribute__((import_module("pocket"), import_name("chdir")))
uint32_t __pocket_chdir(const char *path, size_t len);

// Stores the length of the working directory's absolute path in `*len` and, if
// it fits in `size` bytes, copies it to `buf` without a NUL. Returns ERANGE
// when it does not fit.
__attribute__((import_module("pocket"), import_name("getcwd")))
uint32_t __pocket_getcwd(char *buf, size_t size, size_t *len);

#ifdef __cplusplus
}
#endif

#endif

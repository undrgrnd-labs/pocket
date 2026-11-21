// The working directory belongs to the kernel, not to wasi-libc.
//
// wasi-libc keeps its own cwd string, starting at "/", and makes relative paths
// absolute against it before choosing a preopen, so a guest spawned in
// /workspace would open "input.json" as "/input.json". These overrides send
// relative paths to pocket-wasi untouched, against POCKET_CWD_FD, and route
// chdir and getcwd to the kernel, so the spawn's cwd and later chdirs are what
// relative paths mean.
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "pocket.h"

// From <wasi/libc-find-relpath.h>, which declares the override weak; including
// it would make this definition weak too.
int __wasilibc_find_abspath(const char *abspath, const char **abs_prefix,
                            const char **relative_path);

// wasi-libc calls this, when it is defined, for every path it resolves (libc's
// own definition lives in its chdir.o, which these overrides keep out).
// Absolute paths still go to the preopen that holds them.
int __wasilibc_find_relpath_alloc(const char *path, const char **abs_prefix,
                                  char **relative_buf,
                                  size_t *relative_buf_len, int can_realloc) {
  const char *relative = path;
  int fd = (int)POCKET_CWD_FD;
  if (path[0] == '/') {
    fd = __wasilibc_find_abspath(path, abs_prefix, &relative);
    if (fd == -1) {
      return -1;
    }
  } else {
    *abs_prefix = "";
  }
  size_t len = strlen(relative) + 1;
  if (*relative_buf_len < len) {
    if (!can_realloc) {
      errno = ERANGE;
      return -1;
    }
    char *grown = realloc(*relative_buf, len);
    if (grown == NULL) {
      errno = ENOMEM;
      return -1;
    }
    *relative_buf = grown;
    *relative_buf_len = len;
  }
  memcpy(*relative_buf, relative, len);
  return fd;
}

int chdir(const char *path) {
  uint32_t error = __pocket_chdir(path, strlen(path));
  if (error != 0) {
    errno = (int)error;
    return -1;
  }
  return 0;
}

char *getcwd(char *buf, size_t size) {
  char *owned = NULL;
  size_t len = 0;
  if (buf == NULL) {
    uint32_t error = __pocket_getcwd(NULL, 0, &len);
    if (error != 0 && error != ERANGE) {
      errno = (int)error;
      return NULL;
    }
    if (size == 0) {
      size = len + 1;
    }
    owned = buf = malloc(size);
    if (buf == NULL) {
      errno = ENOMEM;
      return NULL;
    }
  }
  if (size == 0) {
    errno = EINVAL;
    return NULL;
  }
  uint32_t error = __pocket_getcwd(buf, size - 1, &len);
  if (error != 0) {
    free(owned);
    errno = (int)error;
    return NULL;
  }
  buf[len] = '\0';
  return buf;
}

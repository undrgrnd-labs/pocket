// A small WASI command for tests: a program that isn't JavaScript, built the
// way any C program for a pocket machine is (wasi-sdk, libpocket, Asyncify).
//
//   fixture cat [FILE...]    copy each FILE, or stdin, to stdout as it arrives
//   fixture upper            copy stdin to stdout in upper case
//   fixture echo [WORD...]   print the words, separated by spaces
//   fixture sum              add up the integers in stdin and print the total
//   fixture exit CODE [MSG]  print MSG to stderr and exit with CODE
//   fixture spin             loop forever
//
// Output goes straight to write(2), never through stdio's buffer, so a reader
// sees each chunk as soon as it's read.

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int put(int fd, const char *data, size_t len) {
  while (len > 0) {
    ssize_t n = write(fd, data, len);
    if (n < 0) {
      if (errno == EINTR) continue;
      return -1;
    }
    data += n;
    len -= (size_t)n;
  }
  return 0;
}

static int puts2(int fd, const char *s) { return put(fd, s, strlen(s)); }

static int fail(const char *what, const char *name) {
  puts2(2, "fixture: ");
  puts2(2, what);
  if (name) {
    puts2(2, ": ");
    puts2(2, name);
    puts2(2, ": ");
    puts2(2, strerror(errno));
  }
  puts2(2, "\n");
  return 1;
}

// Copies fd to stdout, upper-casing it if `upper` is set.
static int copy(int fd, int upper, const char *name) {
  char buf[4096];
  for (;;) {
    ssize_t n = read(fd, buf, sizeof buf);
    if (n < 0) {
      if (errno == EINTR) continue;
      return fail("read", name);
    }
    if (n == 0) return 0;
    if (upper)
      for (ssize_t i = 0; i < n; i++) buf[i] = (char)toupper((unsigned char)buf[i]);
    if (put(1, buf, (size_t)n) < 0) return fail("write", "stdout");
  }
}

static int cat(int argc, char **argv) {
  if (argc == 0) return copy(0, 0, "stdin");
  for (int i = 0; i < argc; i++) {
    int fd = open(argv[i], O_RDONLY);
    if (fd < 0) return fail("open", argv[i]);
    int status = copy(fd, 0, argv[i]);
    close(fd);
    if (status) return status;
  }
  return 0;
}

static int echo(int argc, char **argv) {
  for (int i = 0; i < argc; i++) {
    if (i > 0) put(1, " ", 1);
    puts2(1, argv[i]);
  }
  return put(1, "\n", 1) < 0;
}

// Every run of digits, with a `-` right before it for a negative number,
// counts; everything else separates them. So `[1, 2]` and `{"sum": 3}` both
// work as input.
static int sum(void) {
  long long total = 0, value = 0;
  int digits = 0, negative = 0, minus = 0;
  char buf[4096];
  for (;;) {
    ssize_t n = read(0, buf, sizeof buf);
    if (n < 0) {
      if (errno == EINTR) continue;
      return fail("read", "stdin");
    }
    if (n == 0) break;
    for (ssize_t i = 0; i < n; i++) {
      char c = buf[i];
      if (isdigit((unsigned char)c)) {
        if (!digits) negative = minus;
        value = value * 10 + (c - '0');
        digits = 1;
      } else {
        if (digits) total += negative ? -value : value;
        value = 0;
        digits = 0;
        minus = c == '-';
      }
    }
  }
  if (digits) total += negative ? -value : value;
  char out[32];
  char *p = out + sizeof out;
  *--p = '\n';
  unsigned long long magnitude = total < 0 ? -(unsigned long long)total : (unsigned long long)total;
  do *--p = (char)('0' + magnitude % 10); while (magnitude /= 10);
  if (total < 0) *--p = '-';
  return put(1, p, (size_t)(out + sizeof out - p)) < 0;
}

static int spin(void) {
  volatile unsigned long long n = 0;
  for (;;) n++;
}

int main(int argc, char **argv) {
  if (argc < 2) {
    puts2(2, "usage: fixture cat|upper|echo|sum|exit|spin [ARG...]\n");
    return 2;
  }
  const char *command = argv[1];
  argc -= 2;
  argv += 2;
  if (!strcmp(command, "cat")) return cat(argc, argv);
  if (!strcmp(command, "upper")) return copy(0, 1, "stdin");
  if (!strcmp(command, "echo")) return echo(argc, argv);
  if (!strcmp(command, "sum")) return sum();
  if (!strcmp(command, "spin")) return spin();
  if (!strcmp(command, "exit") && argc >= 1) {
    if (argc >= 2) {
      puts2(2, argv[1]);
      puts2(2, "\n");
    }
    return atoi(argv[0]);
  }
  puts2(2, "fixture: unknown command: ");
  puts2(2, command);
  puts2(2, "\n");
  return 2;
}

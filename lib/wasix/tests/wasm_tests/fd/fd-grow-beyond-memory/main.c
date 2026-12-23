//#ExpectedStdout: ftruncate: no space
//#ExpectedStdout: write far out: no space
//#ExpectedStdout: the file is as before
//#ExpectedStdout: a long hole: ok

// A file that lives in memory is asked to become larger than any file can be:
// the program gets an error and goes on. A long hole is no such thing, only
// what is written takes memory.

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define HUGE_SIZE ((off_t)INT64_MAX - 1)
#define LONG_HOLE ((off_t)1 << 40)

static const char* told(int failed) {
  if (!failed) return "ok";
  return errno == ENOSPC ? "no space" : strerror(errno);
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  int fd = open("/tmp/grows", O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (fd < 0 || write(fd, "abc", 3) != 3) return 2;
  printf("ftruncate: %s\n", told(ftruncate(fd, HUGE_SIZE) != 0));
  printf("write far out: %s\n", told(pwrite(fd, "d", 1, HUGE_SIZE) != 1));
  struct stat st;
  char b[4] = {0};
  int same = fstat(fd, &st) == 0 && st.st_size == 3 && pread(fd, b, 3, 0) == 3 && !strcmp(b, "abc");
  printf("the file is %s\n", same ? "as before" : "damaged");
  int hole = ftruncate(fd, LONG_HOLE) == 0 && pwrite(fd, "end", 3, LONG_HOLE) == 3 &&
             fstat(fd, &st) == 0 && st.st_size == LONG_HOLE + 3 &&
             pread(fd, b, 4, LONG_HOLE - 1) == 4 && !memcmp(b, "\0end", 4);
  printf("a long hole: %s\n", hole ? "ok" : strerror(errno));
  return !same || !hole;
}

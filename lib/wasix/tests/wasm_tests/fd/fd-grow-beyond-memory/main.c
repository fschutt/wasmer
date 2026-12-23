//#ExpectedStdout: ftruncate: no space
//#ExpectedStdout: write far out: no space
//#ExpectedStdout: the file is as before

// A file that lives in memory is asked to become larger than any memory: the
// program gets an error and goes on.

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define HUGE_SIZE ((off_t)1 << 60)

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
  return !same;
}

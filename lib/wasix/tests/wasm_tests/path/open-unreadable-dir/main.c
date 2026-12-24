// A folder on the disk without the permission to read it is not opened for
// reading. It can be opened to look names up in, and read again later.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(what)                                  \
  if (!(what)) {                                     \
    printf("line %d: errno %d\n", __LINE__, errno);  \
    return 1;                                        \
  }

int main(void) {
  chmod("closed.tmp", 0700);
  unlink("closed.tmp/file");
  rmdir("closed.tmp");
  CHECK(mkdir("closed.tmp", 0700) == 0);
  int file = open("closed.tmp/file", O_CREAT | O_WRONLY, 0600);
  CHECK(file >= 0 && close(file) == 0);

  CHECK(chmod("closed.tmp", 0300) == 0);
  errno = 0;
  CHECK(open("closed.tmp", O_RDONLY | O_DIRECTORY) == -1 && errno == EACCES);
  errno = 0;
  CHECK(opendir("closed.tmp") == NULL && errno == EACCES);
  int folder = open("closed.tmp", O_SEARCH | O_DIRECTORY);
  CHECK(folder >= 0);
  struct stat st;
  CHECK(fstatat(folder, "file", &st, 0) == 0 && close(folder) == 0);

  CHECK(chmod("closed.tmp", 0700) == 0);
  DIR* dir = opendir("closed.tmp");
  CHECK(dir != NULL);
  int entries = 0;
  while (readdir(dir)) entries++;
  CHECK(entries == 3 && closedir(dir) == 0);
  CHECK(unlink("closed.tmp/file") == 0 && rmdir("closed.tmp") == 0);
  printf("ok\n");
  return 0;
}

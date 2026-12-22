//#MappedDirectory: .:/a
//#MappedDirectory: .:/b
//#ExpectedStdout: ok

// One folder under two names: what goes away through /b is for /a as if a program of
// the machine, or of another engine, had deleted it. The name is free again. SQLite
// makes and deletes a journal that way, and its database stayed locked for ever.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int bad;

static void check(const char *what, int ok) {
  if (!ok) bad++, printf("%s: %s\n", what, strerror(errno));
}

static void put(const char *path, int flags) {
  int fd = open(path, O_WRONLY | O_CREAT | flags, 0644);
  check(path, fd >= 0 && write(fd, "x", 1) == 1);
  close(fd);
}

int main(void) {
  struct stat st;
  put("/a/journal", 0);
  check("seen", !access("/a/journal", F_OK));
  check("unlink", !unlink("/b/journal"));
  check("gone", access("/a/journal", F_OK) == -1);
  put("/a/journal", O_EXCL);
  check("unlink again", !unlink("/b/journal"));
  put("/a/journal", 0);
  check("there", !stat("/b/journal", &st) && st.st_size == 1);
  // while it is there O_EXCL refuses it
  check("exclusive", open("/a/journal", O_WRONLY | O_CREAT | O_EXCL, 0644) == -1 && errno == EEXIST);
  // a file that somebody has open: the new one is another
  int fd = open("/a/journal", O_RDONLY);
  check("unlink the open one", !unlink("/b/journal"));
  put("/a/journal", O_EXCL);
  struct stat other;
  check("two files", !fstat(fd, &st) && !stat("/a/journal", &other) && st.st_ino != other.st_ino);
  close(fd);
  unlink("/a/journal");
  check("mkdir", !mkdir("/a/dir", 0755));
  check("rmdir", !rmdir("/b/dir"));
  check("mkdir again", !mkdir("/a/dir", 0755));
  check("rmdir again", !rmdir("/a/dir"));
  // a folder that /b has not named yet, and one that /a has seen full
  check("mkdir for the other", !mkdir("/a/new", 0755) && !rmdir("/b/new"));
  mkdir("/a/dir", 0755);
  put("/a/dir/x", 0);
  check("rmdir of a full one", rmdir("/b/dir") == -1 && errno == ENOTEMPTY);
  check("empty it", !unlink("/b/dir/x") && !rmdir("/a/dir"));
  // what another program makes longer or changes
  put("/a/data", 0);
  fd = open("/a/data", O_RDWR);
  int by = open("/b/data", O_WRONLY | O_APPEND);
  check("append", write(by, "yz", 2) == 2);
  close(by);
  check("size", !fstat(fd, &st) && st.st_size == 3);
  check("end", lseek(fd, 0, SEEK_END) == 3);
  close(fd);
  // also at a new open, and when another file takes the name
  fd = open("/a/data", O_RDONLY);
  check("size of a new open", !fstat(fd, &st) && st.st_size == 3);
  close(fd);
  by = open("/b/new", O_WRONLY | O_CREAT, 0644);
  check("write", write(by, "longer", 6) == 6);
  close(by);
  check("rename", !rename("/b/new", "/b/data"));
  fd = open("/a/data", O_RDONLY);
  check("size of the file in its place", !fstat(fd, &st) && st.st_size == 6);
  close(fd);
  unlink("/a/data");
  if (bad) return 1;
  printf("ok");
  return 0;
}

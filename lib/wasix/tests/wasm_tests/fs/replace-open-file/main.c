//#MappedDirectory: $temp:/host
//#ExpectedStdout: ok

// A file that is moved over another one, and files that are deleted, while
// somebody has them open: a name leads to the file that has it now, and an open
// descriptor keeps the file it was opened for.
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int bad;

static void put(const char *path, const char *text) {
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0 || write(fd, text, strlen(text)) != (ssize_t)strlen(text)) bad++, printf("write %s: %s\n", path, strerror(errno));
  close(fd);
}

static void holds(const char *what, int fd, const char *want) {
  char got[32] = {0};
  if (fd < 0 || pread(fd, got, sizeof got - 1, 0) < 0 || strcmp(got, want)) bad++, printf("%s: \"%s\", want \"%s\"\n", what, got, want);
}

static void name_holds(const char *path, const char *want) {
  int fd = open(path, O_RDONLY);
  holds(path, fd, want);
  close(fd);
}

static void *swap(void *stop) {
  while (!*(volatile int *)stop) {
    rename("x", "y");
    rename("y", "x");
  }
  return NULL;
}

int main(void) {
  const char *folders[] = {"/tmp", "/host"};
  for (int i = 0; i < 2; i++) {
    mkdir(folders[i], 0755);
    if (chdir(folders[i])) return 2;
    // moved over a file that is open
    put("a", "new");
    put("b", "old");
    int fd = open("b", O_RDONLY);
    if (rename("a", "b")) bad++, printf("rename: %s\n", strerror(errno));
    name_holds("b", "new");
    holds("the open b", fd, "old");
    close(fd);
    // moved while open, and another file takes the old name: rm reaches the moved one
    put("c", "one");
    fd = open("c", O_RDONLY);
    rename("c", "d");
    put("c", "two");
    if (unlink("d")) bad++, printf("unlink d: %s\n", strerror(errno));
    name_holds("c", "two");
    holds("the open d", fd, "one");
    close(fd);
    if (access("d", F_OK) == 0) bad++, printf("d is still there\n");
    // in a folder that moved
    mkdir("e", 0755);
    put("e/f", "f");
    fd = open("e/f", O_RDONLY);
    rename("e", "g");
    if (unlink("g/f")) bad++, printf("unlink g/f: %s\n", strerror(errno));
    close(fd);
    if (rmdir("g")) bad++, printf("rmdir g: %s\n", strerror(errno));
    // links go along with their folder
    struct stat st;
    mkdir("h", 0755);
    mkdir("h/k", 0755);
    put("h/t", "t");
    if (symlink("t", "h/l") || symlink("../t", "h/k/m")) bad++, printf("symlink: %s\n", strerror(errno));
    name_holds("h/k/m", "t");
    rename("h", "i");
    name_holds("i/l", "t");
    name_holds("i/k/m", "t");
    if (lstat("i/l", &st) || !S_ISLNK(st.st_mode)) bad++, printf("i/l is no link\n");
    if (unlink("i/l") || unlink("i/k/m") || rmdir("i/k") || unlink("i/t") || rmdir("i"))
      bad++, printf("clearing i: %s\n", strerror(errno));
    // two threads and one name
    int stop = 0;
    pthread_t thread;
    put("x", "x");
    pthread_create(&thread, NULL, swap, &stop);
    for (int n = 0; n < 3000; n++) {
      fd = open("y", O_RDONLY);
      if (fd >= 0) close(fd);
      rename("y", "z");
      rename("z", "y");
    }
    stop = 1;
    pthread_join(thread, NULL);
  }
  if (bad) return 1;
  printf("ok");
  return 0;
}

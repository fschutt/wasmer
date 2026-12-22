//#MappedDirectory: $temp:/host
//#ExpectedStdout: ok

// Programs take two names with one inode number for one file: `mv` and `cp` refuse
// them, `diff` and `cmp` call them equal without a look. So a file that was moved
// takes its number along, and the next one under the old name has another.
#include <dirent.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int bad;

static ino_t number(const char *path) {
  struct stat st;
  if (stat(path, &st)) return bad++, printf("no %s\n", path), 0;
  return st.st_ino;
}

static void make(const char *path) { close(open(path, O_WRONLY | O_CREAT, 0644)); }

static ino_t listed(const char *name) {
  ino_t found = 0;
  DIR *dir = opendir(".");
  for (struct dirent *e; dir && (e = readdir(dir));)
    if (!strcmp(e->d_name, name)) found = e->d_ino;
  if (dir) closedir(dir);
  return found;
}

#define CHECK(cond) ((cond) ? 0 : (bad++, printf("%s: %s\n", folder, #cond)))

int main(void) {
  const char *folders[] = {"/tmp", "/host"};
  for (int i = 0; i < 2; i++) {
    const char *folder = folders[i];
    mkdir(folder, 0755);
    if (chdir(folder)) return 2;
    make("a");
    ino_t a = number("a");
    rename("a", "b");
    make("a");
    CHECK(number("b") == a);
    CHECK(number("a") != a);
    CHECK(listed("a") == number("a") && listed("b") == number("b"));
    struct stat st;
    if (link("b", "c") == 0) {
      CHECK(number("c") == number("b"));
      CHECK(!stat("b", &st) && st.st_nlink == 2);
      CHECK(!stat("c", &st) && st.st_nlink == 2);
      unlink("c");
    }
    CHECK(!stat("b", &st) && st.st_nlink == 1);
    int fd = open("d", O_RDWR | O_CREAT, 0644);
    fstat(fd, &st);
    CHECK(st.st_ino == number("d"));
    close(fd);
    mkdir("e", 0755);
    make("e/a");
    CHECK(number("e/a") != number("a"));
    CHECK(number("e") != number("."));
  }
  if (bad) return 1;
  printf("ok");
  return 0;
}

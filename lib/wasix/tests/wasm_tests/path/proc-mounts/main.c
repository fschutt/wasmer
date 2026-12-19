//#MappedDirectory: $temp:/hostdir
//#ExpectedStdout: proc mounts ok

// The engine's /proc/mounts and /proc/self/mounts list the guest's mounts in
// Linux's format ("fsname dir type opts freq passno" per line); /proc is listed in
// / and refuses writes. The lines are parsed here, so the test needs no mntent.h.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int fails;
#define CHECK(cond, ...)                                                                           \
  do {                                                                                             \
    if (!(cond)) {                                                                                 \
      printf(__VA_ARGS__);                                                                         \
      printf("\n");                                                                                \
      fails++;                                                                                     \
    }                                                                                              \
  } while (0)

static char *slurp(const char *path) {
  FILE *f = fopen(path, "r");
  if (!f) return NULL;
  static char bufs[2][8192];
  static int which;
  char *buf = bufs[which++ & 1];
  size_t n = fread(buf, 1, 8191, f);
  buf[n] = 0;
  fclose(f);
  return buf;
}

// True if the comma-separated option list has the option `opt`.
static int has_opt(const char *opts, const char *opt) {
  size_t n = strlen(opt);
  for (const char *p = opts; *p;) {
    if (!strncmp(p, opt, n) && (p[n] == ',' || p[n] == 0)) return 1;
    const char *comma = strchr(p, ',');
    if (!comma) break;
    p = comma + 1;
  }
  return 0;
}

int main(void) {
  FILE *m = fopen("/proc/mounts", "r");
  CHECK(m != NULL, "open /proc/mounts: %s", strerror(errno));
  int saw_root = 0, saw_host = 0, saw_proc = 0;
  if (m) {
    char line[1024], fsname[256], dir[256], type[64], opts[256];
    int freq, passno;
    while (fgets(line, sizeof line, m)) {
      int got = sscanf(line, "%255s %255s %63s %255s %d %d", fsname, dir, type, opts, &freq,
                       &passno);
      CHECK(got == 6, "a malformed mounts line: %s", line);
      if (got != 6) continue;
      if (!strcmp(dir, "/")) saw_root = 1;
      if (!strcmp(dir, "/hostdir")) {
        saw_host = 1;
        CHECK(has_opt(opts, "rw"), "/hostdir is not rw: %s", opts);
      }
      if (!strcmp(dir, "/proc")) {
        saw_proc = 1;
        CHECK(!strcmp(type, "proc"), "/proc type %s", type);
      }
    }
    fclose(m);
  }
  CHECK(saw_root && saw_host && saw_proc, "mounts: / %d, /hostdir %d, /proc %d", saw_root, saw_host,
        saw_proc);

  char *a = slurp("/proc/mounts");
  char *b = slurp("/proc/self/mounts");
  CHECK(a && b && !strcmp(a, b), "/proc/mounts and /proc/self/mounts differ");

  DIR *d = opendir("/");
  int listed = 0;
  if (d) {
    struct dirent *e;
    while ((e = readdir(d)) != NULL)
      if (!strcmp(e->d_name, "proc")) listed = 1;
    closedir(d);
  }
  CHECK(listed, "/ does not list proc");

  d = opendir("/proc");
  int saw_mounts = 0, saw_self = 0;
  if (d) {
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
      if (!strcmp(e->d_name, "mounts")) saw_mounts = 1;
      if (!strcmp(e->d_name, "self")) saw_self = 1;
    }
    closedir(d);
  }
  CHECK(saw_mounts && saw_self, "/proc lists mounts %d self %d", saw_mounts, saw_self);

  int fd = open("/proc/mounts", O_WRONLY);
  CHECK(fd < 0, "/proc/mounts opened for writing");

  if (fails) return 1;
  printf("proc mounts ok\n");
  return 0;
}

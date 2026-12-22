//#MappedDirectory: $temp:/hostdir
//#CurrentDirectory: /hostdir
//#ExpectedStdout: statfs ok

// fd_statfs and path_statfs report the file system that holds a path: the
// host's real numbers for a mapped host directory, tmpfs for /tmp, proc for
// /proc and pipefs for a pipe. The calls are made directly, so the test does
// not depend on a libc that already wraps them.
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

typedef struct {
  uint64_t fs_type, bsize, frsize, blocks, bfree, bavail, files, ffree, fsid, namemax, flags;
} fsstat_t;

_Static_assert(sizeof(fsstat_t) == 88, "Fsstat is 88 bytes");

__attribute__((import_module("wasix_32v1"), import_name("fd_statfs"))) int
__wasix_fd_statfs(int fd, fsstat_t *buf);
__attribute__((import_module("wasix_32v1"), import_name("path_statfs"))) int
__wasix_path_statfs(int fd, int flags, const char *path, unsigned long path_len, fsstat_t *buf);

#define TMPFS_MAGIC 0x01021994u
#define PROC_MAGIC 0x9FA0u
#define PIPEFS_MAGIC 0x50495045u
#define ST_RDONLY 1u

static int fails;
#define CHECK(cond, ...)                                                                           \
  do {                                                                                             \
    if (!(cond)) {                                                                                 \
      printf(__VA_ARGS__);                                                                         \
      printf("\n");                                                                                \
      fails++;                                                                                     \
    }                                                                                              \
  } while (0)

static int fd_of(const char *dir) {
  int fd = open(dir, O_RDONLY | O_DIRECTORY);
  if (fd < 0) printf("open %s: %s\n", dir, strerror(errno));
  return fd;
}

int main(void) {
  fsstat_t a, b;

  // A mapped host directory: real blocks, writable.
  int host = fd_of("/hostdir");
  if (host < 0) return 1;
  int r = __wasix_fd_statfs(host, &a);
  CHECK(r == 0, "fd_statfs(/hostdir) = %d", r);
  CHECK(a.blocks > 0, "host blocks = 0");
  CHECK(a.bfree <= a.blocks && a.bavail <= a.blocks, "host free > total");
  CHECK(a.bsize > 0 && a.frsize > 0 && a.namemax > 0, "host sizes are 0");
  CHECK(!(a.flags & ST_RDONLY), "host dir is read-only");

  // The same file system by path, relative to the directory fd.
  r = __wasix_path_statfs(host, 1, ".", 1, &b);
  CHECK(r == 0, "path_statfs(.) = %d", r);
  CHECK(b.fsid == a.fsid && b.fs_type == a.fs_type && b.blocks == a.blocks,
        "path_statfs and fd_statfs differ");

  // A missing path is ENOENT.
  r = __wasix_path_statfs(host, 1, "no-such-entry", 13, &b);
  CHECK(r == ENOENT, "path_statfs(missing) = %d, want ENOENT", r);

  // /tmp is the engine's in-memory tmpfs.
  int tmp = fd_of("/tmp");
  if (tmp < 0) return 1;
  r = __wasix_fd_statfs(tmp, &b);
  CHECK(r == 0 && b.fs_type == TMPFS_MAGIC, "fd_statfs(/tmp) = %d type 0x%llx", r,
        (unsigned long long)b.fs_type);
  CHECK(b.blocks > 0 && b.bfree <= b.blocks, "tmpfs blocks %llu free %llu",
        (unsigned long long)b.blocks, (unsigned long long)b.bfree);

  // /proc is the engine's read-only proc view.
  int proc = fd_of("/proc");
  if (proc < 0) return 1;
  r = __wasix_fd_statfs(proc, &b);
  CHECK(r == 0 && b.fs_type == PROC_MAGIC && (b.flags & ST_RDONLY), "fd_statfs(/proc) = %d type 0x%llx",
        r, (unsigned long long)b.fs_type);

  // An open file answers after it is unlinked, on the host and in /tmp, and
  // reports the same file system as its directory (and a stable tmpfs id).
  const char *gone[] = {"/hostdir/statfs-gone", "/tmp/statfs-gone"};
  int dirs[] = {host, tmp};
  for (int i = 0; i < 2; i++) {
    fsstat_t dir, file;
    int fd = open(gone[i], O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0, "open %s: %s", gone[i], strerror(errno));
    if (fd < 0) continue;
    CHECK(unlink(gone[i]) == 0, "unlink %s", gone[i]);
    r = __wasix_fd_statfs(fd, &file);
    CHECK(r == 0, "fd_statfs(%s after unlink) = %d", gone[i], r);
    r = __wasix_fd_statfs(dirs[i], &dir);
    CHECK(r == 0 && dir.fsid == file.fsid && dir.fs_type == file.fs_type,
          "%s: the unlinked file and its directory differ", gone[i]);
    close(fd);
  }

  // A pipe reports pipefs.
  int p[2];
  if (pipe(p) != 0) return 1;
  r = __wasix_fd_statfs(p[0], &b);
  CHECK(r == 0 && b.fs_type == PIPEFS_MAGIC, "fd_statfs(pipe) = %d type 0x%llx", r,
        (unsigned long long)b.fs_type);

  if (fails) return 1;
  printf("statfs ok\n");
  return 0;
}

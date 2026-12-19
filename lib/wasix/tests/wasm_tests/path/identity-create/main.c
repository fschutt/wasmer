// Creating with a mode, and dropping from root to a user: an instance that
// starts as 0:0 creates files with path_open3 and path_create_directory2
// (exact modes, the host's umask does not apply, O_CREAT on a directory is
// EISDIR), then drops to 1234:4321 with proc_credentials_set in one call.
// Files made after the drop belong to 1234:4321, those made before stay
// root's, and the drop cannot be undone. The calls are imported directly,
// so the test does not depend on a libc that already uses them.
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define IMPORT(name) __attribute__((import_module("wasix_32v1"), import_name(#name)))
typedef struct { uint32_t mode, uid, gid, valid; } ext_t;
typedef struct { uint32_t uid, gid, euid, egid, suid, sgid; } creds_t;
IMPORT(proc_credentials_get) int wx_creds(creds_t *ret);
IMPORT(proc_credentials_set)
int wx_setcreds(uint32_t ruid, uint32_t euid, uint32_t suid, uint32_t rgid, uint32_t egid,
                uint32_t sgid);
IMPORT(path_filestat_get2)
int wx_pstat(int fd, uint32_t flags, const char *path, size_t len, uint64_t *filestat, ext_t *ext);
IMPORT(path_open3)
int wx_open3(int fd, uint32_t dirflags, const char *path, size_t len, uint32_t oflags,
             uint64_t rights, uint64_t inheriting, uint32_t fdflags, uint32_t fdflagsext,
             uint32_t mode, int *ret_fd);
IMPORT(path_create_directory2) int wx_mkdir2(int fd, const char *path, size_t len, uint32_t mode);
IMPORT(fd_chmod) int wx_chmod(int fd, uint32_t mode);

enum { MODE = 1, UID = 2, GID = 4, FOLLOW = 1 };
enum { O3_CREAT = 1, O3_DIRECTORY = 2, O3_EXCL = 4 };
enum { WASI_EEXIST = 20, WASI_EISDIR = 31, WASI_EPERM = 63 };
#define KEEP 0xFFFFFFFFu

static int open3(int dfd, const char *path, uint32_t oflags, uint32_t mode, int *fd) {
  return wx_open3(dfd, FOLLOW, path, strlen(path), oflags, ~0ull, ~0ull, 0, 0, mode, fd);
}

// path under dfd has `mode` and belongs to uid:gid.
static int check(int dfd, const char *path, long mode, uint32_t uid, uint32_t gid) {
  uint64_t filestat[8];
  ext_t ext;
  if (wx_pstat(dfd, FOLLOW, path, strlen(path), filestat, &ext) != 0) {
    fprintf(stderr, "%s: no stat\n", path);
    return 1;
  }
  if (mode >= 0 && (!(ext.valid & MODE) || ext.mode != (uint32_t)mode)) {
    fprintf(stderr, "%s: mode %o valid %u, want %lo\n", path, ext.mode, ext.valid, mode);
    return 1;
  }
  if (ext.uid != uid || ext.gid != gid) {
    fprintf(stderr, "%s: owner %u:%u, want %u:%u\n", path, ext.uid, ext.gid, uid, gid);
    return 1;
  }
  return 0;
}

static int make(int dfd, const char *path, uint32_t mode) {
  int fd = -1, err = open3(dfd, path, O3_CREAT | O3_EXCL, mode, &fd);
  if (err != 0) {
    fprintf(stderr, "%s: path_open3 errno %d\n", path, err);
    return -1;
  }
  return fd;
}

int main(void) {
  creds_t c;
  if (wx_creds(&c) != 0) return 1;
  if (c.uid || c.gid || c.euid || c.egid || c.suid || c.sgid) {
    fprintf(stderr, "credentials %u %u %u %u %u %u\n", c.uid, c.gid, c.euid, c.egid, c.suid, c.sgid);
    return 2;
  }

  int tmp = open("/tmp", O_RDONLY | O_DIRECTORY), home = open("/home", O_RDONLY | O_DIRECTORY);
  if (tmp < 0 || home < 0) return 3;

  // Created with a mode, in memory and on the host (0666 is not cut by a umask).
  int fd = make(tmp, "a", 0640);
  if (fd < 0) return 10;
  close(fd);
  if (check(tmp, "a", 0640, 0, 0)) return 11;
  if ((fd = make(home, "made.txt", 0666)) < 0) return 12;
  close(fd);
  if (check(home, "made.txt", 0666, 0, 0)) return 13;

  // An existing file keeps its mode; O_CREAT on a directory is EISDIR.
  int err = open3(tmp, "a", O3_CREAT, 0600, &fd);
  if (err != 0) return 14;
  close(fd);
  if (check(tmp, "a", 0640, 0, 0)) return 15;
  if ((err = open3(home, ".", O3_CREAT, 0600, &fd)) != WASI_EISDIR) {
    fprintf(stderr, "O_CREAT on a directory: errno %d, want EISDIR\n", err);
    return 16;
  }
  if ((err = open3(tmp, "a", O3_CREAT | O3_EXCL, 0600, &fd)) != WASI_EEXIST) return 17;

  // A directory with the sticky bit.
  if (wx_mkdir2(tmp, "d", 1, 01750) != 0) return 20;
  if (check(tmp, "d", 01750, 0, 0)) return 21;

  // Root drops to 1234:4321 in one call, and cannot come back.
  if (wx_setcreds(1234, 1234, 1234, 4321, 4321, 4321) != 0) return 30;
  if (wx_creds(&c) != 0) return 31;
  if (c.uid != 1234 || c.euid != 1234 || c.suid != 1234 || c.gid != 4321 || c.egid != 4321 ||
      c.sgid != 4321)
    return 32;
  if ((err = wx_setcreds(KEEP, 0, KEEP, KEEP, KEEP, KEEP)) != WASI_EPERM) {
    fprintf(stderr, "seteuid(0) after the drop: errno %d, want EPERM\n", err);
    return 33;
  }

  // Made after the drop: the new ids. Made before: still root's.
  if ((fd = make(tmp, "after", 0600)) < 0) return 40;
  if (check(tmp, "after", 0600, 1234, 4321)) return 41;
  if (wx_chmod(fd, 0640) != 0) return 42;
  close(fd);
  if ((fd = make(home, "after.txt", 0600)) < 0) return 43;
  close(fd);
  if (check(home, "after.txt", 0600, 1234, 4321)) return 44;
  if (wx_mkdir2(tmp, "afterdir", 8, 0700) != 0) return 45;
  if (check(tmp, "afterdir", 0700, 1234, 4321)) return 46;
  if (check(tmp, "a", 0640, 0, 0)) return 47;
  if ((fd = open("/tmp/a", O_RDONLY)) < 0) return 48;
  if ((err = wx_chmod(fd, 0600)) != WASI_EPERM) {
    fprintf(stderr, "chmod of root's file as 1234: errno %d, want EPERM\n", err);
    return 49;
  }
  close(fd);
  // A host file the instance made before the drop is the instance's (root's).
  if (check(home, "made.txt", -1, 0, 0)) return 50;

  if (unlink("/home/made.txt") != 0 || unlink("/home/after.txt") != 0) return 60;
  printf("identity-create ok\n");
  return 0;
}

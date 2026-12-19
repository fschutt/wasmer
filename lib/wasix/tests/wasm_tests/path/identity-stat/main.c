// The instance's identity and what stat shows of it: proc_credentials_get
// answers 1000:1000; a host file of the engine's own user and a memory
// directory belong to it and take fd_chmod through a read-only fd; a host
// file of another owner (root's /etc/passwd) shows as 65534 and refuses
// fd_chmod with EPERM. The calls are imported directly, so the test does
// not depend on a libc that already uses them.
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define IMPORT(name) __attribute__((import_module("wasix_32v1"), import_name(#name)))
typedef struct { uint32_t mode, uid, gid, valid; } ext_t;
typedef struct { uint32_t uid, gid, euid, egid; } creds_t;
IMPORT(proc_credentials_get) int wx_creds(creds_t *ret);
IMPORT(fd_filestat_get2) int wx_fstat(int fd, uint64_t *filestat, ext_t *ext);
IMPORT(fd_chmod) int wx_chmod(int fd, uint32_t mode);

enum { MODE = 1, UID = 2, GID = 4, WASI_EPERM = 63 };

static int ext_of(int fd, ext_t *ext) {
  uint64_t filestat[8];
  memset(ext, 0xff, sizeof *ext);
  return wx_fstat(fd, filestat, ext);
}

// fd is owned by the instance and takes chmod `mode`.
static int owned_and_chmod(const char *what, int fd, uint32_t mode, int base) {
  ext_t ext;
  if (ext_of(fd, &ext) != 0) return base + 1;
  if (!(ext.valid & UID) || !(ext.valid & GID) || ext.uid != 1000 || ext.gid != 1000) {
    fprintf(stderr, "%s: owner %u:%u valid %u\n", what, ext.uid, ext.gid, ext.valid);
    return base + 2;
  }
  int err = wx_chmod(fd, mode);
  if (err != 0) {
    fprintf(stderr, "%s: fd_chmod %o: errno %d\n", what, mode, err);
    return base + 3;
  }
  if (ext_of(fd, &ext) != 0 || !(ext.valid & MODE) || ext.mode != mode) {
    fprintf(stderr, "%s: mode %o valid %u, want %o\n", what, ext.mode, ext.valid, mode);
    return base + 4;
  }
  return 0;
}

int main(void) {
  creds_t c;
  if (wx_creds(&c) != 0) return 1;
  if (c.uid != 1000 || c.gid != 1000 || c.euid != 1000 || c.egid != 1000) {
    fprintf(stderr, "credentials %u %u %u %u\n", c.uid, c.gid, c.euid, c.egid);
    return 2;
  }

  // A host file of the engine's own user, through a read-only fd.
  int fd = open("/home/owned.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0) return 10;
  close(fd);
  fd = open("/home/owned.txt", O_RDONLY);
  if (fd < 0) return 11;
  int r = owned_and_chmod("/home/owned.txt", fd, 0640, 20);
  close(fd);
  if (r) return r;

  // A memory directory, through an O_RDONLY|O_DIRECTORY fd; 0 is a real mode.
  if (mkdir("/tmp/owned", 0755) != 0) return 30;
  int dfd = open("/tmp/owned", O_RDONLY | O_DIRECTORY);
  if (dfd < 0) return 31;
  if ((r = owned_and_chmod("/tmp/owned", dfd, 0700, 40))) return r;
  if ((r = owned_and_chmod("/tmp/owned", dfd, 0, 50))) return r;
  close(dfd);

  // Root's file: nobody's to this instance, and no chmod.
  fd = open("/hostetc/passwd", O_RDONLY);
  if (fd < 0) return 60;
  ext_t ext;
  if (ext_of(fd, &ext) != 0 || !(ext.valid & MODE)) return 61;
  if (ext.uid == c.euid) {
    // The engine runs as root: the file is the instance's own. Keep its mode.
    if (wx_chmod(fd, ext.mode) != 0) return 62;
  } else {
    if (ext.uid != 65534 || ext.gid != 65534) {
      fprintf(stderr, "/etc/passwd: owner %u:%u\n", ext.uid, ext.gid);
      return 63;
    }
    int err = wx_chmod(fd, ext.mode);
    if (err != WASI_EPERM) {
      fprintf(stderr, "/etc/passwd: fd_chmod errno %d, want EPERM\n", err);
      return 64;
    }
  }
  close(fd);

  printf("identity-stat ok\n");
  return 0;
}

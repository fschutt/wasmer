//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#MappedDirectory: $temp:/host
//#ExpectedStdout: file: shared writes reach the file
//#ExpectedStdout: file: pwrite is seen through the mapping
//#ExpectedStdout: file: a fork child shares the shared mapping
//#ExpectedStdout: file: a fork child gets a copy of the private mapping
//#ExpectedStdout: file: syscalls on truncated pages give EFAULT
//#ExpectedStdout: file: wasm code on a truncated page traps, the parent lives
//#ExpectedStdout: engine file: private mapping is a copy
//#ExpectedStdout: engine file: shared by mapping, descriptor and fork child
//#ExpectedStdout: named object: opened apart, one memory, one set of waiters
//#ExpectedStdout: named object: the mapping outlives the name
//#ExpectedStdout: errors: ok
//#SkipEngine:V8:memory objects need the sys backend
//#UnixOnly:true

// File mappings through the engine's mmap (wasix_32v1), called directly:
// the wasix-libc that calls it is v2 PR 6. argv[1] is a directory of host
// files (a --volume or a mapped dir); /tmp lives in the engine.

#include <errno.h>
#include <fcntl.h>
#include <semaphore.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wasi/api.h>

#define PAGE 65536u
#define PROT_R 1u
#define PROT_RW 3u
#define M_SHARED 0x01u
#define M_PRIVATE 0x02u
#define MS_SYNC_ 4u

__attribute__((import_module("wasix_32v1"), import_name("mmap"))) int32_t
wx_mmap(void* addr, size_t len, uint32_t prot, uint32_t flags, uint32_t fd, uint64_t offset,
        void** ret);
__attribute__((import_module("wasix_32v1"), import_name("munmap"))) int32_t
wx_munmap(void* addr, size_t len);
__attribute__((import_module("wasix_32v1"), import_name("mprotect"))) int32_t
wx_mprotect(void* addr, size_t len, uint32_t prot);
__attribute__((import_module("wasix_32v1"), import_name("msync"))) int32_t
wx_msync(void* addr, size_t len, uint32_t flags);

static int failures = 0;

static void check(int ok, const char* what) {
  if (ok) {
    printf("%s\n", what);
  } else {
    printf("FAILED %s\n", what);
    failures++;
  }
}

static unsigned char* map(int fd, size_t len, uint32_t prot, uint32_t flags, uint64_t off) {
  void* p = NULL;
  int32_t err = wx_mmap(NULL, len, prot, flags, (uint32_t)fd, off, &p);
  if (err != 0) {
    printf("mmap failed: errno %d\n", err);
    exit(2);
  }
  return p;
}

static int wait_child(pid_t pid) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) return 200;
  return WIFEXITED(st) ? WEXITSTATUS(st) : 201;
}

static int fill(int fd, unsigned char c, size_t len) {
  unsigned char* buf = malloc(len);
  memset(buf, c, len);
  int ok = pwrite(fd, buf, len, 0) == (ssize_t)len;
  free(buf);
  return ok;
}

static unsigned char at(int fd, off_t off) {
  unsigned char c = 0;
  if (pread(fd, &c, 1, off) != 1) return 0xee;
  return c;
}

static void host_files(const char* dir) {
  char path[256];
  snprintf(path, sizeof path, "%s/shared.bin", dir);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (fd < 0 || !fill(fd, 'a', 2 * PAGE)) {
    printf("cannot make %s: %s\n", path, strerror(errno));
    exit(2);
  }
  unsigned char* p = map(fd, 2 * PAGE, PROT_RW, M_SHARED, 0);
  p[0] = 'X';
  check(wx_msync(p, 2 * PAGE, MS_SYNC_) == 0 && at(fd, 0) == 'X',
        "file: shared writes reach the file");

  unsigned char y = 'Y';
  pwrite(fd, &y, 1, 100);
  check(p[100] == 'Y' && p[PAGE + 1] == 'a', "file: pwrite is seen through the mapping");

  pid_t pid = fork();
  if (pid == 0) {
    p[200] = 'C';
    _exit(p[100] == 'Y' ? 0 : 1);
  }
  int code = wait_child(pid);
  check(code == 0 && p[200] == 'C' && at(fd, 200) == 'C', "file: a fork child shares the shared mapping");

  // Private: the parent's writes go to the child, nobody's to the file.
  unsigned char* q = map(fd, 2 * PAGE, PROT_RW, M_PRIVATE, 0);
  q[300] = 'P';
  pid = fork();
  if (pid == 0) {
    int ok = q[300] == 'P' && q[0] == 'X';
    q[301] = 'Q';
    _exit(ok ? 0 : 1);
  }
  code = wait_child(pid);
  check(code == 0 && q[301] == 'a' && at(fd, 300) == 'a',
        "file: a fork child gets a copy of the private mapping");

  // Another descriptor shrinks the file to one page: the second page of
  // both mappings is past its end now.
  int fd2 = open(path, O_RDWR);
  int truncated = fd2 >= 0 && ftruncate(fd2, PAGE) == 0;
  int devnull = open("/dev/null", O_WRONLY);
  errno = 0;
  ssize_t w = write(devnull, p + PAGE + 8, 16);
  int werr = errno;
  errno = 0;
  ssize_t r = read(fd2, q + PAGE + 8, 16);
  int rerr = errno;
  check(truncated && w == -1 && werr == EFAULT && r <= 0 && (r == 0 || rerr == EFAULT) &&
            p[1] == 'a' && write(devnull, p, 16) == 16,
        "file: syscalls on truncated pages give EFAULT");

  pid = fork();
  if (pid == 0) {
    volatile unsigned char* v = p;
    unsigned char c = v[PAGE + 5]; // past the end of the file: a trap
    _exit(c == 0x77 ? 3 : 4);
  }
  code = wait_child(pid);
  check(code != 0 && code != 3 && code != 4 && p[0] == 'X',
        "file: wasm code on a truncated page traps, the parent lives");
  wx_munmap(p, 2 * PAGE);
  wx_munmap(q, 2 * PAGE);
  close(fd);
  close(fd2);
  close(devnull);
}

static void engine_files(void) {
  int fd = open("/tmp/engine.bin", O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (fd < 0 || !fill(fd, 'v', 1000)) {
    printf("cannot make /tmp/engine.bin: %s\n", strerror(errno));
    exit(2);
  }
  unsigned char* p = map(fd, PAGE, PROT_RW, M_PRIVATE, 0);
  p[0] = 'w';
  check(p[1] == 'v' && p[999] == 'v' && p[1000] == 0 && at(fd, 0) == 'v',
        "engine file: private mapping is a copy");
  wx_munmap(p, PAGE);

  // Shared: the mapping, the descriptor and a fork child see one file.
  unsigned char* s = map(fd, PAGE, PROT_RW, M_SHARED, 0);
  s[0] = 'x';
  unsigned char y = 'y';
  int ok = at(fd, 0) == 'x' && pwrite(fd, &y, 1, 1) == 1 && s[1] == 'y' && s[999] == 'v';
  pid_t pid = fork();
  if (pid == 0) {
    s[2] = 'z';
    _exit(0);
  }
  ok &= wait_child(pid) == 0 && s[2] == 'z' && at(fd, 2) == 'z';
  check(ok, "engine file: shared by mapping, descriptor and fork child");
  wx_munmap(s, PAGE);
  close(fd);
}

struct post {
  sem_t to_child, to_parent;
  int value;
};

// What shm_open does: a file in /dev/shm. Two processes open it apart, so
// each has an object of its own for it; they share the bytes and the waiters.
static struct post* open_post(int flags) {
  int fd = open("/dev/shm/file-mappings", flags, 0600);
  if (fd < 0 || ((flags & O_CREAT) && ftruncate(fd, PAGE) != 0)) {
    printf("cannot open the shared object: %s\n", strerror(errno));
    exit(2);
  }
  struct post* p = (struct post*)map(fd, PAGE, PROT_RW, M_SHARED, 0);
  close(fd);
  return p;
}

static int down(sem_t* s) {
  struct timespec ts;
  clock_gettime(CLOCK_REALTIME, &ts);
  ts.tv_sec += 10;
  return sem_timedwait(s, &ts);
}

static void named_object(void) {
  pid_t pid = fork();
  if (pid == 0) {
    usleep(200000); // the parent makes the object after the fork
    struct post* c = open_post(O_RDWR);
    if (down(&c->to_child) != 0 || c->value != 41) _exit(1);
    c->value = 42;
    sem_post(&c->to_parent);
    _exit(0);
  }
  struct post* p = open_post(O_RDWR | O_CREAT | O_EXCL);
  sem_init(&p->to_child, 1, 0);
  sem_init(&p->to_parent, 1, 0);
  usleep(500000); // the child waits by now
  p->value = 41;
  sem_post(&p->to_child);
  int ok = down(&p->to_parent) == 0 && p->value == 42;
  check(wait_child(pid) == 0 && ok, "named object: opened apart, one memory, one set of waiters");
  unlink("/dev/shm/file-mappings");
  check(p->value == 42 && open("/dev/shm/file-mappings", O_RDWR) < 0,
        "named object: the mapping outlives the name");
  wx_munmap(p, PAGE);
}

static void errors(const char* dir) {
  char path[256];
  snprintf(path, sizeof path, "%s/shared.bin", dir);
  int ro = open(path, O_RDONLY);
  int dirfd = open(dir, O_RDONLY | O_DIRECTORY);
  void* q = NULL;
  int ok = ro >= 0 && dirfd >= 0;
  ok &= wx_mmap(NULL, PAGE, PROT_R, M_SHARED, (uint32_t)ro, 4096, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_mmap(NULL, PAGE, PROT_RW, M_SHARED, (uint32_t)ro, 0, &q) == __WASI_ERRNO_ACCES;
  ok &= wx_mmap(NULL, PAGE, PROT_RW, M_PRIVATE, (uint32_t)ro, 0, &q) == 0;
  ok &= wx_munmap(q, PAGE) == 0;
  // Shared and read-only on a read-only descriptor: readable.
  ok &= wx_mmap(NULL, PAGE, PROT_R, M_SHARED, (uint32_t)ro, 0, &q) == 0 &&
        ((unsigned char*)q)[0] == 'X';
  ok &= wx_munmap(q, PAGE) == 0;
  ok &= wx_mmap(NULL, PAGE, PROT_R, M_PRIVATE, (uint32_t)dirfd, 0, &q) == __WASI_ERRNO_NODEV;
  ok &= wx_mmap(NULL, PAGE, PROT_R, M_PRIVATE, 999, 0, &q) == __WASI_ERRNO_BADF;
  check(ok, "errors: ok");
  close(ro);
  close(dirfd);
}

int main(int argc, char** argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  const char* dir = argc > 1 ? argv[1] : "/host";
  host_files(dir);
  engine_files();
  named_object();
  errors(dir);
  return failures == 0 ? 0 : 1;
}

//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: shm: child->parent ok
//#ExpectedStdout: shm: a child attaches by key
//#ExpectedStdout: shm: stat counts attachments across fork and exit
//#ExpectedStdout: shm: rmid frees with the last detach
//#ExpectedStdout: shm: shmdt gives zero pages
//#ExpectedStdout: shm: fixed attach, SHM_RND and SHM_REMAP
//#ExpectedStdout: shm errors: ok
//#SkipEngine:V8:memory objects need the sys backend
//#UnixOnly:true

// The engine's System V shared memory (wasix_32v1 shm_get, shm_at, shm_dt,
// shm_ctl), called directly: the wasix-libc that calls them is v2 PR 6.

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <wasi/api.h>

#define PAGE 65536u
#define K_PRIVATE 0
#define K_CREAT 01000u
#define K_EXCL 02000u
#define K_RMID 0u
#define K_SET 1u
#define K_STAT 2u
#define K_64 0x100u
#define K_RDONLY 010000u
#define K_RND 020000u
#define K_REMAP 040000u
#define K_DEST 01000u

struct wx_shmid_ds {
  int32_t key;
  uint32_t mode, uid, gid, cuid, cgid, cpid, lpid;
  uint64_t segsz;
  int64_t atime, dtime, ctime;
  uint64_t nattch;
};

__attribute__((import_module("wasix_32v1"), import_name("shm_get"))) int32_t
wx_shm_get(int32_t key, size_t size, uint32_t flags, int32_t* ret_id);
__attribute__((import_module("wasix_32v1"), import_name("shm_at"))) int32_t
wx_shm_at(int32_t id, void* addr, uint32_t flags, void** ret_addr);
__attribute__((import_module("wasix_32v1"), import_name("shm_dt"))) int32_t
wx_shm_dt(void* addr);
__attribute__((import_module("wasix_32v1"), import_name("shm_ctl"))) int32_t
wx_shm_ctl(int32_t id, uint32_t cmd, struct wx_shmid_ds* buf);

static int failures = 0;

static void check(int ok, const char* what) {
  if (ok) {
    printf("%s\n", what);
  } else {
    printf("FAILED %s\n", what);
    failures++;
  }
}

static int32_t get(int32_t key, size_t size, uint32_t flags) {
  int32_t id = -1;
  int32_t err = wx_shm_get(key, size, flags, &id);
  if (err != 0) {
    printf("shm_get failed: errno %d\n", err);
    exit(2);
  }
  return id;
}

static unsigned char* at(int32_t id) {
  void* p = NULL;
  int32_t err = wx_shm_at(id, NULL, 0, &p);
  if (err != 0) {
    printf("shm_at failed: errno %d\n", err);
    exit(2);
  }
  return p;
}

static uint64_t nattch(int32_t id) {
  struct wx_shmid_ds ds;
  memset(&ds, 0xff, sizeof ds);
  if (wx_shm_ctl(id, K_STAT | K_64, &ds) != 0) return 999;
  return ds.nattch;
}

static int wait_child(pid_t pid) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) return 200;
  return WIFEXITED(st) ? WEXITSTATUS(st) : 201;
}

static void across_fork(void) {
  int32_t id = get(K_PRIVATE, 100000, K_CREAT | 0600);
  unsigned char* p = at(id);
  p[0] = 1;
  pid_t pid = fork();
  if (pid == 0) {
    p[0] = 42;
    p[100000 - 1] = 43;
    _exit(0);
  }
  int code = wait_child(pid);
  check(code == 0 && p[0] == 42 && p[100000 - 1] == 43, "shm: child->parent ok");
  wx_shm_dt(p);
  wx_shm_ctl(id, K_RMID, NULL);
}

static void by_key(void) {
  const int32_t key = 0x5eed;
  int32_t id = get(key, PAGE, K_CREAT | K_EXCL | 0600);
  pid_t pid = fork();
  if (pid == 0) {
    int32_t again = -1;
    if (wx_shm_get(key, 0, 0, &again) != 0 || again != id) _exit(1);
    unsigned char* q = at(again);
    q[5] = 77;
    _exit(wx_shm_dt(q) == 0 ? 0 : 3);
  }
  int code = wait_child(pid);
  unsigned char* p = at(id);
  check(code == 0 && p[5] == 77, "shm: a child attaches by key");
  wx_shm_dt(p);
  wx_shm_ctl(id, K_RMID, NULL);
}

static void counts(void) {
  int32_t id = get(K_PRIVATE, PAGE, K_CREAT | 0600);
  int ok = nattch(id) == 0;
  unsigned char* p = at(id);
  ok &= nattch(id) == 1;
  pid_t pid = fork();
  if (pid == 0) {
    // The child inherits the attachment and keeps it until it exits.
    _exit(nattch(id) == 2 ? 0 : 1);
  }
  ok &= wait_child(pid) == 0;
  ok &= nattch(id) == 1;
  ok &= wx_shm_dt(p) == 0 && nattch(id) == 0;
  check(ok, "shm: stat counts attachments across fork and exit");
  wx_shm_ctl(id, K_RMID, NULL);
}

static void rmid(void) {
  const int32_t key = 0x7e57;
  int32_t id = get(key, PAGE, K_CREAT | 0640);
  unsigned char* p = at(id);
  p[1] = 9;
  int ok = wx_shm_ctl(id, K_RMID, NULL) == 0;
  int32_t other = -1;
  // The key is gone at once; the attached segment stays.
  ok &= wx_shm_get(key, PAGE, 0, &other) == __WASI_ERRNO_NOENT;
  struct wx_shmid_ds ds;
  ok &= wx_shm_ctl(id, K_STAT, &ds) == 0;
  ok &= ds.mode == (K_DEST | 0640) && ds.nattch == 1 && ds.segsz == PAGE;
  ok &= p[1] == 9;
  ok &= wx_shm_dt(p) == 0;
  ok &= wx_shm_ctl(id, K_STAT, &ds) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_at(id, NULL, 0, (void**)&p) == __WASI_ERRNO_INVAL;
  check(ok, "shm: rmid frees with the last detach");
}

static void detach(void) {
  int32_t id = get(K_PRIVATE, 2 * PAGE, K_CREAT | 0600);
  unsigned char* p = at(id);
  memset(p, 0x5a, 2 * PAGE);
  unsigned char* q = at(id);
  int ok = q != p && q[PAGE + 3] == 0x5a;
  ok &= wx_shm_dt(p) == 0 && p[0] == 0 && p[2 * PAGE - 1] == 0;
  ok &= q[0] == 0x5a; // the other attachment keeps the bytes
  ok &= wx_shm_dt(q) == 0;
  check(ok, "shm: shmdt gives zero pages");
  wx_shm_ctl(id, K_RMID, NULL);
}

static void fixed(void) {
  int32_t a = get(K_PRIVATE, PAGE, K_CREAT | 0600);
  int32_t b = get(K_PRIVATE, PAGE, K_CREAT | 0600);
  unsigned char* p = at(a);
  p[0] = 1;
  int ok = wx_shm_dt(p) == 0;
  void* q = NULL;
  ok &= wx_shm_at(a, p + 8, K_RND, &q) == 0 && q == p && p[0] == 1;
  ok &= wx_shm_at(b, p + 8, 0, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_at(b, p, 0, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_at(b, p, K_REMAP | K_RDONLY, &q) == 0 && q == p && p[0] == 0;
  // a was replaced, so its attachment went.
  ok &= nattch(a) == 0 && nattch(b) == 1;
  ok &= wx_shm_dt(p) == 0;
  check(ok, "shm: fixed attach, SHM_RND and SHM_REMAP");
  wx_shm_ctl(a, K_RMID, NULL);
  wx_shm_ctl(b, K_RMID, NULL);
}

static void errors(void) {
  const int32_t key = 0xe770;
  int32_t id = -1;
  int ok = 1;
  ok &= wx_shm_get(key, PAGE, 0, &id) == __WASI_ERRNO_NOENT;
  ok &= wx_shm_get(key, 0, K_CREAT | 0600, &id) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_get(key, PAGE, K_CREAT | 0600, &id) == 0;
  int32_t again = -1;
  ok &= wx_shm_get(key, PAGE, K_CREAT | K_EXCL | 0600, &again) == __WASI_ERRNO_EXIST;
  ok &= wx_shm_get(key, PAGE + 1, 0, &again) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_get(key, 10, 0, &again) == 0 && again == id;
  void* q = NULL;
  ok &= wx_shm_at(-1, NULL, 0, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_at(id + 1, NULL, 0, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_dt((void*)PAGE) == __WASI_ERRNO_INVAL;
  ok &= wx_shm_ctl(id, 99, NULL) == __WASI_ERRNO_INVAL;
  struct wx_shmid_ds ds;
  memset(&ds, 0, sizeof ds);
  ds.uid = 5;
  ds.mode = 0644;
  ok &= wx_shm_ctl(id, K_SET, &ds) == 0;
  ok &= wx_shm_ctl(id, K_STAT, &ds) == 0 && ds.uid == 5 && ds.mode == 0644 && ds.cuid == 0;
  ok &= wx_shm_ctl(id, K_RMID, NULL) == 0;
  ok &= wx_shm_ctl(id, K_RMID, NULL) == __WASI_ERRNO_INVAL;
  check(ok, "shm errors: ok");
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  across_fork();
  by_key();
  counts();
  rmid();
  detach();
  fixed();
  errors();
  return failures == 0 ? 0 : 1;
}

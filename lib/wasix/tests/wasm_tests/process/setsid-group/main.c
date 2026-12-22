//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
// Process groups and sessions. A forked child calls setsid and forks a
// grandchild; one kill(-pgid, SIGTERM) from the first process ends both,
// while the first process, in another group, lives on. A child spawned with
// proc_spawn4 SETPGROUP leads a new group that kill(-pgid) reaches; one
// spawned with SETSID leads a new session; a spawned child has exec'd, so
// setpgid on it is EACCES. kill(pid, 0) on a process that ended and was
// waited for is ESRCH. The calls are imported directly, so the test does not
// depend on a libc that already uses them.
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define IMPORT(name) __attribute__((import_module("wasix_32v1"), import_name(#name)))
IMPORT(proc_setsid) int wx_setsid(uint32_t *ret);
IMPORT(proc_getsid) int wx_getsid(uint32_t pid, uint32_t *ret);
IMPORT(proc_getpgid) int wx_getpgid(uint32_t pid, uint32_t *ret);
IMPORT(proc_setpgid) int wx_setpgid(uint32_t pid, uint32_t pgid);
IMPORT(proc_signal) int wx_signal(uint32_t pid, uint32_t sig);
typedef struct { uint32_t flags, pgroup, reserved; } attrs_t;
IMPORT(proc_spawn4)
int wx_spawn4(const char *name, size_t name_len, char **args, size_t args_len, char **envs,
              size_t envs_len, void *fd_ops, size_t fd_ops_len, void *sigs, size_t sigs_len,
              uint32_t search_path, const char *path, size_t path_len, attrs_t *attrs,
              uint32_t *ret);

enum { SETPGROUP = 1, SETSID = 2 };
enum { WASI_EACCES = 2, WASI_EPERM = 63, WASI_ESRCH = 71 };
enum { WASI_SIGTERM = 15 };

static uint32_t id_of(int (*get)(uint32_t, uint32_t *), uint32_t pid) {
  uint32_t id = 0;
  return get(pid, &id) == 0 ? id : 0;
}

// Waits until pid is gone (kill(pid, 0) is ESRCH), at most ~5 s.
static int gone(uint32_t pid) {
  for (int i = 0; i < 500; i++) {
    if (wx_signal(pid, 0) == WASI_ESRCH) return 1;
    usleep(10000);
  }
  return 0;
}

static int spawn_sleeper(uint32_t flags, uint32_t *pid) {
  char *args[] = {"/home/main", "sleep", NULL};
  attrs_t attrs = {flags, 0, 0};
  return wx_spawn4("/home/main", strlen("/home/main"), args, 2, NULL, 0, NULL, 0, NULL, 0, 0,
                   NULL, 0, &attrs, pid);
}

int main(int argc, char **argv) {
  if (argc > 1 && strcmp(argv[1], "sleep") == 0) {
    sleep(60);
    return 3;
  }
  uint32_t me = getpid();
  uint32_t sid0 = id_of(wx_getsid, 0), pgid0 = id_of(wx_getpgid, 0);
  if (sid0 == 0 || pgid0 == 0) return 1;
  // The first process leads its group: setsid is EPERM.
  uint32_t ignored;
  if (wx_setsid(&ignored) != WASI_EPERM) return 2;

  int fds[2];
  if (pipe(fds) != 0) return 10;
  pid_t child = fork();
  if (child < 0) return 11;
  if (child == 0) {
    uint32_t sid;
    if (wx_setsid(&sid) != 0 || sid != (uint32_t)getpid()) _exit(20);
    pid_t grandchild = fork();
    if (grandchild < 0) _exit(21);
    if (grandchild == 0) {
      sleep(60);
      _exit(22);
    }
    uint32_t g = grandchild;
    if (write(fds[1], &g, sizeof g) != sizeof g) _exit(23);
    sleep(60);
    _exit(24);
  }
  uint32_t g;
  if (read(fds[0], &g, sizeof g) != sizeof g) return 12;
  uint32_t c = child;
  if (id_of(wx_getsid, c) != c || id_of(wx_getpgid, c) != c) return 13;
  if (id_of(wx_getpgid, g) != c || id_of(wx_getsid, g) != c) return 14;
  if (id_of(wx_getpgid, 0) != pgid0) return 15;

  // One signal to the group ends the child and the grandchild, not us.
  int err = wx_signal((uint32_t)(-(int32_t)c), WASI_SIGTERM);
  if (err != 0) {
    fprintf(stderr, "kill(-%u): errno %d\n", c, err);
    return 16;
  }
  int status;
  if (waitpid(child, &status, 0) != child) return 17;
  if (WIFEXITED(status) && WEXITSTATUS(status) == 24) return 18;  // it slept on
  if (!gone(g)) {
    fprintf(stderr, "the grandchild %u is still there\n", g);
    return 19;
  }
  if (!gone(c)) return 25;
  // A group with nobody left: ESRCH.
  if (wx_signal((uint32_t)(-(int32_t)c), WASI_SIGTERM) != WASI_ESRCH) return 26;

  // Spawned into a new group, then a new session.
  uint32_t p;
  if ((err = spawn_sleeper(SETPGROUP, &p)) != 0) {
    fprintf(stderr, "proc_spawn4 SETPGROUP: errno %d\n", err);
    return 30;
  }
  if (id_of(wx_getpgid, p) != p || id_of(wx_getsid, p) != sid0) return 31;
  if ((err = wx_setpgid(p, pgid0)) != WASI_EACCES) {
    fprintf(stderr, "setpgid on a spawned child: errno %d, want EACCES\n", err);
    return 32;
  }
  if (wx_signal((uint32_t)(-(int32_t)p), WASI_SIGTERM) != 0) return 33;
  if (waitpid(p, &status, 0) != (pid_t)p) return 34;
  if (WIFEXITED(status) && WEXITSTATUS(status) == 3) return 35;

  if ((err = spawn_sleeper(SETSID, &p)) != 0) return 40;
  if (id_of(wx_getsid, p) != p || id_of(wx_getpgid, p) != p) return 41;
  attrs_t bad = {SETSID | SETPGROUP, 0, 0};
  char *args[] = {"/home/main", "sleep", NULL};
  uint32_t unused;
  if (wx_spawn4("/home/main", 10, args, 2, NULL, 0, NULL, 0, NULL, 0, 0, NULL, 0, &bad, &unused) !=
      28 /* EINVAL */)
    return 42;
  if (wx_signal(p, WASI_SIGTERM) != 0) return 43;
  if (waitpid(p, &status, 0) != (pid_t)p) return 44;
  if (!gone(p)) return 45;

  if ((uint32_t)getpid() != me) return 50;
  printf("setsid-group ok\n");
  return 0;
}

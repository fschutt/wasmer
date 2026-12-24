// An empty list of variables is an empty environment for execve and
// proc_spawn4, which posix_spawn uses. The older calls of the engine cannot say
// that: there it means the environment of the caller, as system() of the older
// libcs needs it.
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <wasi/api_wasix.h>

extern char** environ;

// not in the headers of every libc
__attribute__((import_module("wasix_32v1"), import_name("proc_spawn4"))) int32_t
proc_spawn4(const char* name, size_t name_len, const uint8_t** args,
            size_t args_len, const uint8_t** envs, size_t envs_len,
            const void* fd_ops, size_t fd_ops_len, const void* signals,
            size_t signals_len, int32_t search_path, const char* path,
            size_t path_len, const void* attrs, __wasi_pid_t* child);

static char* const PROGRAM = "/code/main.wasm";
static char* const NOTHING[] = {NULL};
static char* const EMPTY[] = {"main", "empty", NULL};
static char* const SAME[] = {"main", "same", NULL};

enum call { EXECVE, EXECVE_ENVIRON, EXECV, EXEC3, SPAWN, SPAWN3, SPAWN4 };

static int start(enum call call, char* const argv[]) {
  const uint8_t** args = (const uint8_t**)argv;
  const uint8_t** none = (const uint8_t**)NOTHING;
  pid_t pid = -1;
  __wasi_pid_t child = 0;
  switch (call) {
    case SPAWN:
      return posix_spawn(&pid, PROGRAM, NULL, NULL, argv, environ) ? -1 : pid;
    case SPAWN3:
      return __wasi_proc_spawn3(PROGRAM, args, 2, none, 0, NULL, 0, NULL, 0,
                                __WASI_BOOL_FALSE, "", &child)
                 ? -1
                 : (pid_t)child;
    case SPAWN4:
      return proc_spawn4(PROGRAM, strlen(PROGRAM), args, 2, none, 0, NULL, 0,
                         NULL, 0, __WASI_BOOL_FALSE, "", 0, NULL, &child)
                 ? -1
                 : (pid_t)child;
    default:
      break;
  }
  pid = fork();
  if (pid != 0) return pid;
  if (call == EXECVE) execve(PROGRAM, argv, NOTHING);
  if (call == EXECVE_ENVIRON) execve(PROGRAM, argv, environ);
  if (call == EXECV) execv(PROGRAM, argv);
  if (call == EXEC3)
    (void)__wasi_proc_exec3(PROGRAM, "main\nsame", "", __WASI_BOOL_FALSE, "");
  _exit(99);
}

int main(int argc, char* argv[]) {
  if (argc > 1) {
    const char* value = getenv("OF_THE_CALLER");
    if (!strcmp(argv[1], "same")) return !value || strcmp(value, "1");
    return environ && environ[0] ? 3 : 0;
  }
  setenv("OF_THE_CALLER", "1", 1);

  const struct {
    const char* name;
    enum call call;
    char* const* argv;
  } cases[] = {
      {"execve with nothing", EXECVE, EMPTY},
      {"execve with environ", EXECVE_ENVIRON, SAME},
      {"execv", EXECV, SAME},
      {"proc_exec3 with an empty list", EXEC3, SAME},
      {"posix_spawn with environ", SPAWN, SAME},
      {"proc_spawn3 with an empty list", SPAWN3, SAME},
      {"proc_spawn4 with an empty list", SPAWN4, EMPTY},
  };
  int bad = 0;
  for (size_t i = 0; i < sizeof cases / sizeof *cases; i++) {
    int status = -1;
    pid_t pid = start(cases[i].call, cases[i].argv);
    if (pid <= 0 || waitpid(pid, &status, 0) != pid || status != 0) {
      printf("%s: pid %d, status %x\n", cases[i].name, (int)pid, status);
      bad = 1;
    }
  }
  if (!bad) printf("ok\n");
  return bad;
}

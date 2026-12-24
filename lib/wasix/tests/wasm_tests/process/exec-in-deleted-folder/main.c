// A program whose working folder was deleted can still start another one, after
// fork and after vfork.
#include <stdio.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static char* const PROGRAM = "/code/main.wasm";
static char* const ARGV[] = {"main", "child", NULL};
static char* const ENVP[] = {"A=1", NULL};

static int status_of(pid_t pid) {
  int status = -1;
  return waitpid(pid, &status, 0) == pid ? status : -1;
}

int main(int argc, char* argv[]) {
  (void)argv;
  if (argc > 1) return 7;
  if (mkdir("/code/deleted", 0755) || chdir("/code/deleted") ||
      rmdir("/code/deleted")) {
    perror("the folder");
    return 1;
  }

  pid_t pid = fork();
  if (pid == 0) {
    execve(PROGRAM, ARGV, ENVP);
    _exit(99);
  }
  int after_fork = status_of(pid);

  pid = vfork();
  if (pid == 0) {
    execve(PROGRAM, ARGV, ENVP);
    _exit(99);
  }
  int after_vfork = status_of(pid);

  if (after_fork != 7 << 8 || after_vfork != 7 << 8) {
    printf("after fork: %x, after vfork: %x\n", after_fork, after_vfork);
    return 1;
  }
  printf("ok\n");
  return 0;
}

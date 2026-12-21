//#ExpectedStdout: child-env: posix_spawn hands on the list and nothing else
//#ExpectedStdout: child-env: execve hands on the list and nothing else
//#ExpectedStdout: child-env: an empty list keeps the environment

// The list of execve and posix_spawn is the whole environment of the new
// program: a variable that the caller unset (a secret, for one) must not come
// back in its children.

#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char** environ;
#define SELF "./main.wasm"

// The child: 0 when it sees SHOWN and not SECRET (mode "list"), or both (mode "all").
static int child(const char* mode) {
  int shown = getenv("SHOWN") != NULL, secret = getenv("SECRET") != NULL;
  return shown && secret == (strcmp(mode, "all") == 0) ? 0 : 1;
}

static int status_of(pid_t pid) {
  int st = 0;
  return waitpid(pid, &st, 0) == pid && WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

int main(int argc, char** argv) {
  if (argc > 1) return child(argv[1]);
  setvbuf(stdout, NULL, _IONBF, 0);
  char* list[] = {SELF, "list", NULL};
  char* all[] = {SELF, "all", NULL};
  char* none[] = {NULL};
  pid_t pid;

  setenv("SHOWN", "1", 1);
  setenv("SECRET", "1", 1);
  // the environment of this process as the engine knows it holds SECRET from here on
  if (argc == 1 && getenv("AGAIN") == NULL) {
    setenv("AGAIN", "1", 1);
    char* again[] = {SELF, NULL};
    execve(SELF, again, environ);
    return 98;
  }
  unsetenv("SECRET");

  int r = posix_spawn(&pid, SELF, NULL, NULL, list, environ);
  printf("%schild-env: posix_spawn hands on the list and nothing else\n", r == 0 && status_of(pid) == 0 ? "" : "FAILED ");

  if ((pid = fork()) == 0) {
    execve(SELF, list, environ);
    _exit(98);
  }
  printf("%schild-env: execve hands on the list and nothing else\n", status_of(pid) == 0 ? "" : "FAILED ");

  r = posix_spawn(&pid, SELF, NULL, NULL, all, none);
  printf("%schild-env: an empty list keeps the environment\n", r == 0 && status_of(pid) == 0 ? "" : "FAILED ");
  return 0;
}

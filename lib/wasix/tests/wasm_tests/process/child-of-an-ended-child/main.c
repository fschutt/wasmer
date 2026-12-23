//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: the middle one ended with 0
//#ExpectedStdout: the last one lives on

// A program that starts another one and ends, as a daemon is started: the one
// it leaves behind goes on, also when somebody waits for the one that ended.

#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  int p[2];
  if (pipe(p) != 0) return 2;
  pid_t middle = fork();
  if (middle < 0) return 3;
  if (middle == 0) {
    pid_t last = fork();
    if (last < 0) _exit(4);
    if (last == 0) {
      close(p[0]);
      usleep(400000);
      _exit(write(p[1], "x", 1) != 1);
    }
    usleep(100000); // by now the first one waits for this one
    _exit(0);
  }
  close(p[1]);
  int status = 0;
  if (waitpid(middle, &status, 0) != middle) return 5;
  printf("the middle one ended with %d\n",
         WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  char c;
  int lives = read(p[0], &c, 1) == 1;
  printf("the last one %s\n", lives ? "lives on" : "is gone");
  return !lives;
}

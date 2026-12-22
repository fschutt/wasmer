//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: first late

// A program ends before its child, which still has something to say. A shell does
// not end its `>(tee log)`, and a job wants the whole log.
#include <stdio.h>
#include <unistd.h>

int main(void) {
  write(1, "first ", 6);
  if (fork() == 0) {
    usleep(300 * 1000);
    write(1, "late", 4);
  }
  _exit(0);
}

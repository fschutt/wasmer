//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: main: deep, then back
//#ExpectedStdout: child: deep, then back
//#SkipEngine:V8:the stack of V8 is its own

// thread_stack: a recursion without a byte in the memory of the program is
// ended by the program itself, in a process and in its fork child.

#include <stdint.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

__attribute__((import_module("wasix_32v1"), import_name("thread_stack"))) int32_t
wx_thread_stack(uint64_t* left, uint64_t* size);

static uint64_t left, size;

__attribute__((noinline)) static int down(int n) {
  if (wx_thread_stack(&left, &size) != 0) return -1;
  if (left < size / 4) return n;
  int deeper = down(n + 1);
  return deeper < 0 ? deeper : deeper + (n & 0);
}

static int check(const char* who) {
  if (wx_thread_stack(&left, &size) != 0) return 1;
  uint64_t before = left;
  int depth = down(0);
  wx_thread_stack(&left, &size);
  int ok = before <= size && before > size / 2 && depth > 100 && left == before;
  printf("%s: %s\n", who, ok ? "deep, then back" : "WRONG");
  return !ok;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  int bad = check("main");
  pid_t pid = fork();
  if (pid == 0) _exit(check("child"));
  int status = 1;
  waitpid(pid, &status, 0);
  return bad || status;
}

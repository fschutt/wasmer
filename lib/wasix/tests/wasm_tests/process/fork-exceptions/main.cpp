// fork() in a program built with wasm exceptions.
//
// Each test forks while exception handling state is live on the stack, and
// then uses that state in both processes.

#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <exception>
#include <stdexcept>
#include <string>
#include <sys/wait.h>
#include <unistd.h>
#include <wasi/api_wasix.h>

// wasix-libc declares no fork() in a build with wasm exceptions. This is the
// system call behind it.
static pid_t fork_process() {
  fflush(stdout);
  __wasi_pid_t pid = -1;
  __wasi_errno_t err = __wasi_proc_fork(__WASI_BOOL_TRUE, &pid);
  if (err != 0) {
    errno = err;
    return -1;
  }
  return pid;
}

// Waits for the child and returns its exit code.
static int wait_for(pid_t pid) {
  int status = 0;
  if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) {
    return -1;
  }
  return WEXITSTATUS(status);
}

// What both processes do behind a fork. The child leaves with `code`. The
// parent checks that it did.
static void finish(const char* name, pid_t pid, int code, bool ok) {
  if (pid == 0) {
    printf("%s: child %s\n", name, ok ? "ok" : "FAILED");
    exit(ok ? code : 1);
  }
  int got = wait_for(pid);
  printf("%s: parent %s, child exited with %d\n", name, ok ? "ok" : "FAILED",
         got);
  if (!ok || got != code) {
    exit(1);
  }
}

struct Tagged : std::runtime_error {
  int frames;
  Tagged(const std::string& who, int frames)
      : std::runtime_error(who), frames(frames) {}
};

// Forks below `depth` frames that each hold a handler and a cleanup. Then
// throws through all of them, in both processes.
__attribute__((noinline)) static void fork_below_handlers(int depth, pid_t* pid,
                                                          double salt) {
  std::string local = "frame " + std::to_string(depth);
  try {
    if (depth == 0) {
      *pid = fork_process();
      throw Tagged(*pid == 0 ? "child" : "parent", 0);
    }
    fork_below_handlers(depth - 1, pid, salt * 2.0);
  } catch (Tagged& e) {
    if (local != "frame " + std::to_string(depth) || salt < 1.5) {
      abort();
    }
    e.frames += 1;
    if (depth % 2 == 0) {
      throw;
    }
    throw Tagged(e.what(), e.frames);
  }
}

static void test_fork_in_try() {
  pid_t pid = -2;
  int frames = -1;
  std::string who;
  try {
    fork_below_handlers(8, &pid, 1.5);
  } catch (const Tagged& e) {
    frames = e.frames;
    who = e.what();
  }
  bool ok = frames == 9 && who == (pid == 0 ? "child" : "parent");
  finish("fork in try", pid, 11, ok);
}

static pid_t forked_in_destructor = -2;

struct ForksWhenDestroyed {
  ~ForksWhenDestroyed() {
    forked_in_destructor = fork_process();
  }
};

__attribute__((noinline)) static void throw_past_forking_destructor() {
  ForksWhenDestroyed guard;
  throw Tagged("in flight", 3);
}

// The fork runs in a cleanup, while an exception is in flight. Both
// processes carry on with the unwinding.
static void test_fork_during_unwinding() {
  int frames = -1;
  std::string what;
  try {
    throw_past_forking_destructor();
  } catch (const Tagged& e) {
    frames = e.frames;
    what = e.what();
  }
  bool ok = frames == 3 && what == "in flight";
  finish("fork during unwinding", forked_in_destructor, 12, ok);
}

struct Forker {
  virtual ~Forker() = default;
  virtual pid_t run(long long a, double b, const std::string& c) = 0;
};

struct RealForker : Forker {
  pid_t run(long long a, double b, const std::string& c) override {
    pid_t pid = fork_process();
    if (a != 0x1122334455667788LL || b != 2.5 || c != "kept") {
      abort();
    }
    return pid;
  }
};

// The fork runs inside a handler and is reached through a virtual call.
// Both processes throw the handled exception again, twice.
static void test_fork_in_handler() {
  Forker* volatile slot = new RealForker();
  Forker* forker = slot;
  std::exception_ptr saved;
  pid_t pid = -2;
  int value = 0;
  try {
    throw 41;
  } catch (...) {
    saved = std::current_exception();
    pid = forker->run(0x1122334455667788LL, 2.5, "kept");
    try {
      throw;
    } catch (int e) {
      value = e;
    }
  }
  try {
    std::rethrow_exception(saved);
  } catch (int e) {
    value += e;
  }
  delete forker;
  finish("fork in handler", pid, 13, value == 82);
}

int main() {
  test_fork_in_try();
  test_fork_during_unwinding();
  test_fork_in_handler();
  printf("all forks done\n");
  return 0;
}

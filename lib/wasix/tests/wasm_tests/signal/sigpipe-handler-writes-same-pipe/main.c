// The handler of SIGPIPE writes to the pipe that raised it, as the default
// action of the libc does when stderr is the same pipe as stdout (`2>&1`).
// The write that raised the signal must not hold the pipe while the handler
// runs: the second write has to come back with EPIPE.
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int fds[2];
static volatile sig_atomic_t calls;
static volatile sig_atomic_t second;

static void on_pipe(int sig) {
  (void)sig;
  // Only once: the signal of this write is blocked while the handler runs and
  // comes after it, and one that writes each time never ends, on Linux either.
  if (calls++ > 0) return;
  if (write(fds[1], "x", 1) < 0) second = errno;
}

int main(void) {
  if (pipe(fds) != 0) return 1;
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_pipe;
  if (sigaction(SIGPIPE, &sa, NULL) != 0) return 2;
  close(fds[0]);
  if (write(fds[1], "a", 1) >= 0) return 3;
  if (errno != EPIPE) return 4;
  if (calls == 0) return 5;
  if (second != EPIPE) return 6;
  puts("the handler wrote to the closed pipe and came back");
  return 0;
}

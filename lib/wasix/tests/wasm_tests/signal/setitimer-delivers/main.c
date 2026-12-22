//#ExpectedStdout: itimer ok

// A 1 ms interval timer raises SIGALRM while the process sleeps and while it
// spins through syscalls. setitimer passes the interval in nanoseconds; the
// runtime read it as milliseconds, so the timer fired after 16 minutes, and
// it raised its signal only from a syscall, never into a blocked one.

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>

static volatile sig_atomic_t alarms;

static void on_alarm(int sig) {
  (void)sig;
  alarms++;
}

static long long now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

int main(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  if (sigaction(SIGALRM, &sa, NULL) != 0) {
    printf("sigaction: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }
  struct itimerval every_ms = {{0, 1000}, {0, 1000}};
  if (setitimer(ITIMER_REAL, &every_ms, NULL) != 0) {
    printf("setitimer: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }

  // Sleeping: one nanosleep of 2 s. Linux would end it at the first alarm
  // with EINTR. WASIX runs the handler and keeps sleeping, so nanosleep
  // returns 0 after 2 s (measured: 2001 ms). Both pass: the test asks only
  // that the handler ran while the process slept.
  struct timespec two_s = {2, 0};
  long long start = now_ns();
  int slept = nanosleep(&two_s, NULL);
  int sleep_errno = errno;
  long long sleep_ms = (now_ns() - start) / 1000000;
  int while_sleeping = alarms;

  // Spinning: 200 ms of clock_gettime calls.
  alarms = 0;
  start = now_ns();
  while (now_ns() - start < 200000000LL) {
  }
  int while_spinning = alarms;

  struct itimerval off;
  memset(&off, 0, sizeof off);
  setitimer(ITIMER_REAL, &off, NULL);

  fprintf(stderr, "sleeping: %d alarms, nanosleep %d (%s) after %lld ms; spinning: %d alarms\n",
          while_sleeping, slept, slept ? strerror(sleep_errno) : "-", sleep_ms,
          while_spinning);
  if (while_sleeping == 0 || while_spinning == 0) {
    printf("no alarm: sleeping %d, spinning %d\n", while_sleeping, while_spinning);
    return EXIT_FAILURE;
  }
  printf("itimer ok\n");
  return EXIT_SUCCESS;
}

//#ExpectedStdout: spawn under itimer ok

// A 1 ms interval timer with a SIGALRM handler stays armed while the process
// spawns a child 20 times, waits for it, and resolves "localhost" 20 times.
// Each tick is a signal in every thread. The calls that blocked through
// __asyncify (resolve, which getaddrinfo uses, and the legacy proc_spawn)
// ended with EINTR or an unknown error as soon as one was queued.
// posix_spawn goes through proc_spawn3, and waitpid through proc_join: both
// must keep working under the timer too. Every spawn must start and pass the
// child's exit code back, and every lookup must succeed.

#include <errno.h>
#include <netdb.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

#define ROUNDS 20

static volatile sig_atomic_t alarms;

static void on_alarm(int sig) {
  (void)sig;
  alarms++;
}

static int spawn_and_wait(int round) {
  char code[16];
  snprintf(code, sizeof code, "%d", 10 + round);
  char* argv[] = {"main", "child", code, NULL};

  pid_t pid = 0;
  int err = posix_spawn(&pid, "./main", NULL, NULL, argv, NULL);
  if (err != 0) {
    printf("round %d: posix_spawn: %s\n", round, strerror(err));
    return 1;
  }

  int status = 0;
  pid_t waited;
  do {
    waited = waitpid(pid, &status, 0);
  } while (waited == -1 && errno == EINTR);
  if (waited != pid) {
    printf("round %d: waitpid: %s\n", round, strerror(errno));
    return 1;
  }
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 10 + round) {
    printf("round %d: expected exit %d, got status %d\n", round, 10 + round,
           status);
    return 1;
  }
  return 0;
}

static int resolve_localhost(int round) {
  struct addrinfo hints;
  struct addrinfo* res = NULL;
  memset(&hints, 0, sizeof hints);
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_DGRAM;

  int err = getaddrinfo("localhost", "65535", &hints, &res);
  if (err != 0) {
    printf("round %d: getaddrinfo: %s (errno %s)\n", round, gai_strerror(err),
           strerror(errno));
    return 1;
  }
  if (res == NULL) {
    printf("round %d: getaddrinfo returned no address\n", round);
    return 1;
  }
  freeaddrinfo(res);
  return 0;
}

int main(int argc, char** argv) {
  if (argc == 3 && strcmp(argv[1], "child") == 0) {
    return atoi(argv[2]);
  }

  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGALRM, &sa, NULL) != 0) {
    printf("sigaction: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }
  struct itimerval every_ms = {{0, 1000}, {0, 1000}};
  if (setitimer(ITIMER_REAL, &every_ms, NULL) != 0) {
    printf("setitimer: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }

  for (int round = 0; round < ROUNDS; round++) {
    if (spawn_and_wait(round) != 0) {
      return EXIT_FAILURE;
    }
  }
  int while_spawning = alarms;

  for (int round = 0; round < ROUNDS; round++) {
    if (resolve_localhost(round) != 0) {
      return EXIT_FAILURE;
    }
  }

  struct itimerval off;
  memset(&off, 0, sizeof off);
  setitimer(ITIMER_REAL, &off, NULL);

  fprintf(stderr, "%d alarms while spawning, %d in all\n", while_spawning,
          (int)alarms);
  if (while_spawning == 0) {
    printf("no alarm while spawning: the timer did not run\n");
    return EXIT_FAILURE;
  }
  printf("spawn under itimer ok\n");
  return EXIT_SUCCESS;
}

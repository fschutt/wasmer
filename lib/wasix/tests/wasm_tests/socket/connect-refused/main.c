//#ExpectedStdout: listening: ok
//#ExpectedStdout: closed: refused
//#ExpectedStdout: closed, from a bound socket: refused

// A connect that waits says itself that nobody listens at the port.

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static const char *attempt(const struct sockaddr_in *to, int bound) {
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (bound) {
    struct sockaddr_in own = {.sin_family = AF_INET,
                              .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    if (bind(s, (const struct sockaddr *)&own, sizeof own) != 0) return "bind";
  }
  int r = connect(s, (const struct sockaddr *)to, sizeof *to), e = errno;
  close(s);
  return r == 0 ? "ok" : e == ECONNREFUSED ? "refused" : strerror(e);
}

int main(void) {
  struct sockaddr_in at = {.sin_family = AF_INET,
                           .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  socklen_t n = sizeof at;
  int l = socket(AF_INET, SOCK_STREAM, 0);
  if (bind(l, (struct sockaddr *)&at, sizeof at) != 0) return 1;
  if (listen(l, 8) != 0) return 2;
  if (getsockname(l, (struct sockaddr *)&at, &n) != 0) return 3;
  printf("listening: %s\n", attempt(&at, 0));
  close(l);
  printf("closed: %s\n", attempt(&at, 0));
  printf("closed, from a bound socket: %s\n", attempt(&at, 1));
  return 0;
}

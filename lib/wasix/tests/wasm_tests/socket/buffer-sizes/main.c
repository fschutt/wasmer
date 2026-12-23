//#MinimalLibc: v2026-06-18.1
//#ExpectedStdout: the sizes of the buffers are right

// SO_SNDBUF and SO_RCVBUF: every socket of the network says a number, a size
// that is set is taken, also one from before connect(), listen() and bind(),
// and an accepted connection begins with the sizes of its listener.

#include <arpa/inet.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static void fail(const char* what, const char* why) {
  printf("%s: %s\n", what, why);
  exit(1);
}

static int get(int fd, int option, const char* what) {
  int size = 0;
  socklen_t len = sizeof(size);
  if (getsockopt(fd, SOL_SOCKET, option, &size, &len) != 0) {
    fail(what, strerror(errno));
  }
  return size;
}

static void set(int fd, int option, int size, const char* what) {
  if (setsockopt(fd, SOL_SOCKET, option, &size, sizeof(size)) != 0) {
    fail(what, strerror(errno));
  }
}

// Linux answers the double of what was set, other systems the number itself.
static void is(int fd, int option, int size, const char* what) {
  int got = get(fd, option, what);
  if (got < size || got > 2 * size) {
    printf("%s: %d instead of %d\n", what, got, size);
    exit(1);
  }
}

static void positive(int fd, const char* what) {
  if (get(fd, SO_SNDBUF, what) <= 0 || get(fd, SO_RCVBUF, what) <= 0) {
    fail(what, "no size");
  }
}

static int made(int fd, const char* what) {
  if (fd < 0) {
    fail(what, strerror(errno));
  }
  return fd;
}

// A listener on a free port of the loopback, whose address goes to `addr`.
static int listening(struct sockaddr_in* addr, int send, int recv) {
  int fd = made(socket(AF_INET, SOCK_STREAM, 0), "listener");
  memset(addr, 0, sizeof(*addr));
  addr->sin_family = AF_INET;
  addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (send != 0) {
    set(fd, SO_SNDBUF, send, "listener, send, before bind");
  }
  made(bind(fd, (struct sockaddr*)addr, sizeof(*addr)), "bind");
  if (recv != 0) {
    set(fd, SO_RCVBUF, recv, "listener, receive, before listen");
  }
  made(listen(fd, 4), "listen");
  socklen_t len = sizeof(*addr);
  made(getsockname(fd, (struct sockaddr*)addr, &len), "getsockname");
  return fd;
}

int main(void) {
  struct sockaddr_in addr;

  // nothing set: the numbers of the system
  int listener = listening(&addr, 0, 0);
  positive(listener, "a listener");
  int client = made(socket(AF_INET, SOCK_STREAM, 0), "client");
  made(connect(client, (struct sockaddr*)&addr, sizeof(addr)), "connect");
  int server = made(accept(listener, NULL, NULL), "accept");
  positive(client, "a connection");
  positive(server, "an accepted connection");

  // set on a connection
  set(server, SO_SNDBUF, 30000, "set, send");
  set(server, SO_RCVBUF, 20000, "set, receive");
  is(server, SO_SNDBUF, 30000, "accepted, send");
  is(server, SO_RCVBUF, 20000, "accepted, receive");
  close(server);
  close(client);
  close(listener);

  // set before the socket is connected or listens
  listener = listening(&addr, 50000, 40000);
  is(listener, SO_SNDBUF, 50000, "listener, send");
  is(listener, SO_RCVBUF, 40000, "listener, receive");
  client = made(socket(AF_INET, SOCK_STREAM, 0), "client");
  set(client, SO_SNDBUF, 24000, "set before connect, send");
  set(client, SO_RCVBUF, 22000, "set before connect, receive");
  made(connect(client, (struct sockaddr*)&addr, sizeof(addr)), "connect");
  is(client, SO_SNDBUF, 24000, "connected, send");
  is(client, SO_RCVBUF, 22000, "connected, receive");
  server = made(accept(listener, NULL, NULL), "accept");
  is(server, SO_SNDBUF, 50000, "from the listener, send");
  is(server, SO_RCVBUF, 40000, "from the listener, receive");
  char byte = 0;
  if (write(client, "x", 1) != 1 || read(server, &byte, 1) != 1 || byte != 'x') {
    fail("the connection", "no byte came");
  }
  close(server);
  close(client);
  close(listener);

  // datagrams
  int udp = made(socket(AF_INET, SOCK_DGRAM, 0), "udp");
  set(udp, SO_RCVBUF, 60000, "udp, set before bind");
  addr.sin_port = 0;
  made(bind(udp, (struct sockaddr*)&addr, sizeof(addr)), "udp, bind");
  positive(udp, "udp");
  is(udp, SO_RCVBUF, 60000, "udp, receive");
  set(udp, SO_SNDBUF, 26000, "udp, set");
  is(udp, SO_SNDBUF, 26000, "udp, send");
  close(udp);

  printf("the sizes of the buffers are right\n");
  return 0;
}

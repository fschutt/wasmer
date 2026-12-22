// AF_UNIX stream sockets on a path and on an abstract name, between two
// processes of one engine: bind, listen, accept, connect, the names both ends
// report, EADDRINUSE, ECONNREFUSED after close, ENOENT after unlink and
// ENAMETOOLONG. The *_path calls are imported directly, so the test does not
// depend on a libc that already uses them.
#include <errno.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#define IMPORT(name) __attribute__((import_module("wasix_32v1"), import_name(#name)))
IMPORT(sock_bind_path) int wx_bind(int fd, const char *name, unsigned long len);
IMPORT(sock_connect_path) int wx_connect(int fd, const char *name, unsigned long len);
IMPORT(sock_addr_local_path) int wx_local(int fd, char *buf, unsigned long len, unsigned long *ret);
IMPORT(sock_addr_peer_path) int wx_peer(int fd, char *buf, unsigned long len, unsigned long *ret);

extern char **environ;
static int fails;
#define CHECK(cond, ...)                                                                           \
  do {                                                                                             \
    if (!(cond)) {                                                                                 \
      printf(__VA_ARGS__);                                                                         \
      printf("\n");                                                                                \
      fails++;                                                                                     \
    }                                                                                              \
  } while (0)

static const char PATH[] = "/home/wasix-unix.sock";
static const char ABSTRACT[] = "\0wasix-unix-test";

static int name_is(int (*get)(int, char *, unsigned long, unsigned long *), int fd, const char *want,
                   unsigned long want_len) {
  char buf[128];
  unsigned long len = 99;
  int r = get(fd, buf, sizeof buf, &len);
  return r == 0 && len == want_len && memcmp(buf, want, want_len) == 0;
}

static int client(void) {
  int c = socket(AF_UNIX, SOCK_STREAM, 0);
  if (c < 0) return 10;
  if (wx_connect(c, PATH, strlen(PATH)) != 0) return 11;
  if (!name_is(wx_peer, c, PATH, strlen(PATH))) return 12;
  if (!name_is(wx_local, c, "", 0)) return 13;
  if (write(c, "ping", 4) != 4) return 14;
  char buf[4];
  if (read(c, buf, 4) != 4 || memcmp(buf, "pong", 4)) return 15;
  close(c);
  return 0;
}

int main(int argc, char **argv) {
  if (argc >= 2 && !strcmp(argv[1], "client")) return client();

  unlink(PATH);
  int s = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(s >= 0, "socket: %s", strerror(errno));
  CHECK(wx_bind(s, PATH, strlen(PATH)) == 0, "bind_path failed");
  CHECK(access(PATH, F_OK) == 0, "bind made no node at %s", PATH);
  CHECK(wx_bind(s, PATH, strlen(PATH)) == EINVAL, "binding a bound socket again is not EINVAL");
  int s2 = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(wx_bind(s2, PATH, strlen(PATH)) == EADDRINUSE, "second bind is not EADDRINUSE");
  close(s2);
  CHECK(listen(s, 4) == 0, "listen: %s", strerror(errno));
  CHECK(name_is(wx_local, s, PATH, strlen(PATH)), "listener name is wrong");

  pid_t pid;
  char *cargv[] = {"main.wasm", "client", NULL};
  CHECK(posix_spawn(&pid, "./main-not-asyncified.wasm", NULL, NULL, cargv, environ) == 0,
        "spawn failed");
  int a = accept(s, NULL, NULL);
  CHECK(a >= 0, "accept: %s", strerror(errno));
  char buf[4];
  CHECK(read(a, buf, 4) == 4 && !memcmp(buf, "ping", 4), "server read");
  CHECK(write(a, "pong", 4) == 4, "server write");
  CHECK(name_is(wx_local, a, PATH, strlen(PATH)), "accepted socket name is wrong");
  CHECK(name_is(wx_peer, a, "", 0), "accepted socket peer is not unnamed");
  int st = 0;
  waitpid(pid, &st, 0);
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "client status 0x%x", st);
  close(a);

  // Closing the listener frees the name; the node stays until unlink.
  close(s);
  int c = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(wx_connect(c, PATH, strlen(PATH)) == ECONNREFUSED, "connect after close is not ECONNREFUSED");
  CHECK(unlink(PATH) == 0, "unlink: %s", strerror(errno));
  CHECK(wx_connect(c, PATH, strlen(PATH)) == ENOENT, "connect after unlink is not ENOENT");
  close(c);

  // An abstract name has no node; connect and accept in one process.
  s = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(wx_bind(s, ABSTRACT, sizeof ABSTRACT - 1) == 0, "abstract bind");
  CHECK(listen(s, 1) == 0, "abstract listen");
  c = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(wx_connect(c, ABSTRACT, sizeof ABSTRACT - 1) == 0, "abstract connect");
  a = accept(s, NULL, NULL);
  CHECK(a >= 0 && write(c, "x", 1) == 1 && read(a, buf, 1) == 1 && buf[0] == 'x', "abstract data");
  CHECK(name_is(wx_peer, c, ABSTRACT, sizeof ABSTRACT - 1), "abstract peer name");

  // sun_path holds 107 bytes and a NUL.
  char longname[109];
  memset(longname, 'a', 108);
  longname[0] = '/';
  longname[108] = 0;
  int l = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(wx_bind(l, longname, 108) == ENAMETOOLONG, "108-byte name is not ENAMETOOLONG");

  // A TCP socket is not AF_UNIX.
  int t = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(wx_bind(t, PATH, strlen(PATH)) == EAFNOSUPPORT, "bind_path on AF_INET is not EAFNOSUPPORT");

  if (fails) return 1;
  printf("unix-socket-path ok\n");
  return 0;
}

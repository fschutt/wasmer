//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#FileSystems: host,inmemory,tmp
//#MappedDirectory: $temp:/locks
//#ExpectedStdout: flock ok

// fd_flock: advisory whole-file locks, owned by the open file description.
// A second open() of the file conflicts with the first, also in one
// process; a dup shares the lock. A forked child's LOCK_EX|LOCK_NB gets
// EAGAIN while the parent holds LOCK_EX, and its blocking LOCK_EX returns
// only after the parent unlocks. The lock dies with the description's last
// fd, also when that fd is closed in another process.
// The libc has no flock yet, so the fixture imports the engine call itself.

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

__attribute__((import_module("wasix_32v1"), import_name("fd_flock")))
uint16_t wasix_fd_flock(int fd, uint32_t op);

#define W_LOCK_SH 1
#define W_LOCK_EX 2
#define W_LOCK_NB 4
#define W_LOCK_UN 8

#define WASI_ESUCCESS 0
#define WASI_EAGAIN 6
#define WASI_EINVAL 28

#define PATH "/locks/flock.lock"

static void fail(const char* what, long got) {
  printf("FAIL %s: got %ld (errno %d)\n", what, got, errno);
  fflush(stdout);
  exit(1);
}

static void expect(const char* what, long got, long want) {
  if (got != want) {
    fail(what, got);
  }
}

static int open_lock_file(void) {
  int fd = open(PATH, O_CREAT | O_RDWR, 0644);
  if (fd < 0) {
    fail("open", fd);
  }
  return fd;
}

static void write_byte(int fd, char c) {
  expect("write to pipe", write(fd, &c, 1), 1);
}

static char read_byte(int fd) {
  char c = 0;
  expect("read from pipe", read(fd, &c, 1), 1);
  return c;
}

// Whether a byte is waiting in the pipe right now (no wait).
static int byte_is_waiting(int fd) {
  struct pollfd pfd = {.fd = fd, .events = POLLIN, .revents = 0};
  int ready = poll(&pfd, 1, 0);
  return ready == 1 && (pfd.revents & POLLIN);
}

static void bad_arguments(void) {
  int fd = open_lock_file();
  expect("op 0", wasix_fd_flock(fd, 0), WASI_EINVAL);
  expect("SH|EX", wasix_fd_flock(fd, W_LOCK_SH | W_LOCK_EX), WASI_EINVAL);
  expect("NB alone", wasix_fd_flock(fd, W_LOCK_NB), WASI_EINVAL);
  int pipefd[2];
  expect("pipe", pipe(pipefd), 0);
  expect("flock on a pipe", wasix_fd_flock(pipefd[0], W_LOCK_EX), WASI_EINVAL);
  close(pipefd[0]);
  close(pipefd[1]);
  close(fd);
}

static void second_open_conflicts_in_one_process(void) {
  int fd = open_lock_file();
  int other = open_lock_file();
  expect("EX on the first open", wasix_fd_flock(fd, W_LOCK_EX), WASI_ESUCCESS);
  expect("EX|NB on a second open", wasix_fd_flock(other, W_LOCK_EX | W_LOCK_NB),
         WASI_EAGAIN);
  expect("SH|NB on a second open", wasix_fd_flock(other, W_LOCK_SH | W_LOCK_NB),
         WASI_EAGAIN);
  // A dup shares the description, so it already holds the lock.
  int dup_fd = dup(fd);
  expect("EX|NB on a dup", wasix_fd_flock(dup_fd, W_LOCK_EX | W_LOCK_NB), WASI_ESUCCESS);
  expect("UN on the dup", wasix_fd_flock(dup_fd, W_LOCK_UN), WASI_ESUCCESS);
  expect("SH|NB after UN", wasix_fd_flock(other, W_LOCK_SH | W_LOCK_NB), WASI_ESUCCESS);
  expect("SH|NB beside SH", wasix_fd_flock(fd, W_LOCK_SH | W_LOCK_NB), WASI_ESUCCESS);
  close(dup_fd);
  close(other);
  close(fd);
}

static void child_waits_for_the_parent(void) {
  int fd = open_lock_file();
  expect("parent EX", wasix_fd_flock(fd, W_LOCK_EX), WASI_ESUCCESS);

  int to_child[2];
  int to_parent[2];
  expect("pipe", pipe(to_child), 0);
  expect("pipe", pipe(to_parent), 0);

  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", pid);
  }
  if (pid == 0) {
    close(to_child[1]);
    close(to_parent[0]);
    // The inherited fd shares the parent's description; a new open does not.
    int own = open_lock_file();
    expect("child EX|NB", wasix_fd_flock(own, W_LOCK_EX | W_LOCK_NB), WASI_EAGAIN);
    write_byte(to_parent[1], 'w');
    expect("child blocking EX", wasix_fd_flock(own, W_LOCK_EX), WASI_ESUCCESS);
    // The parent writes 'U' before it unlocks.
    if (!byte_is_waiting(to_child[0])) {
      fail("child got the lock before the parent unlocked", 0);
    }
    expect("unlock byte", read_byte(to_child[0]), 'U');
    expect("child UN", wasix_fd_flock(own, W_LOCK_UN), WASI_ESUCCESS);
    close(own);
    exit(0);
  }

  close(to_child[0]);
  close(to_parent[1]);
  expect("child is about to wait", read_byte(to_parent[0]), 'w');
  // Give the child time to block in its LOCK_EX.
  usleep(200 * 1000);
  write_byte(to_child[1], 'U');
  expect("parent UN", wasix_fd_flock(fd, W_LOCK_UN), WASI_ESUCCESS);

  int status = 0;
  expect("waitpid", waitpid(pid, &status, 0), pid);
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    fail("child status", status);
  }
  close(to_child[1]);
  close(to_parent[0]);
  close(fd);
}

static void lock_dies_with_the_last_fd(void) {
  int fd = open_lock_file();
  int probe = open_lock_file();
  expect("EX", wasix_fd_flock(fd, W_LOCK_EX), WASI_ESUCCESS);
  int dup_fd = dup(fd);
  close(fd);
  expect("held while a dup is open", wasix_fd_flock(probe, W_LOCK_EX | W_LOCK_NB),
         WASI_EAGAIN);
  close(dup_fd);
  expect("free after the last close", wasix_fd_flock(probe, W_LOCK_EX | W_LOCK_NB),
         WASI_ESUCCESS);
  expect("probe UN", wasix_fd_flock(probe, W_LOCK_UN), WASI_ESUCCESS);
  close(probe);
}

static void last_close_in_a_child_releases(void) {
  int fd = open_lock_file();
  int probe = open_lock_file();
  expect("EX", wasix_fd_flock(fd, W_LOCK_EX), WASI_ESUCCESS);

  int to_child[2];
  int to_parent[2];
  expect("pipe", pipe(to_child), 0);
  expect("pipe", pipe(to_parent), 0);

  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", pid);
  }
  if (pid == 0) {
    close(to_child[1]);
    close(to_parent[0]);
    close(probe);
    expect("go", read_byte(to_child[0]), 'g');
    // The child holds the last fd of the parent's description.
    close(fd);
    write_byte(to_parent[1], 'c');
    exit(0);
  }

  close(to_child[0]);
  close(to_parent[1]);
  close(fd);
  expect("held while the child has the fd", wasix_fd_flock(probe, W_LOCK_EX | W_LOCK_NB),
         WASI_EAGAIN);
  write_byte(to_child[1], 'g');
  expect("child closed", read_byte(to_parent[0]), 'c');
  expect("free after the child's close", wasix_fd_flock(probe, W_LOCK_EX | W_LOCK_NB),
         WASI_ESUCCESS);

  int status = 0;
  expect("waitpid", waitpid(pid, &status, 0), pid);
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    fail("child status", status);
  }
  close(probe);
  close(to_child[1]);
  close(to_parent[0]);
}

int main(void) {
  bad_arguments();
  second_open_conflicts_in_one_process();
  child_waits_for_the_parent();
  lock_dies_with_the_last_fd();
  last_close_in_a_child_releases();
  printf("flock ok\n");
  return 0;
}

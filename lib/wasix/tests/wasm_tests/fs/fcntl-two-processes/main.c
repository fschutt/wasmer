//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#FileSystems: host,inmemory,tmp
//#MappedDirectory: $temp:/locks
//#ExpectedStdout: fcntl ok

// fd_lock_range: POSIX record locks, owned by the process. Read locks of
// two processes share a range; a write lock conflicts (EAGAIN); GETLK
// reports the holder's pid and range. Closing any fd of the file, also a
// dup or a second open, releases the process's locks. A SETLKW cycle of two
// processes gives EDEADLK in one of them, and the other gets its lock once
// the first gives up.
// The libc does not expose these locks yet, so the fixture imports the
// engine call itself.

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

struct wasix_file_lock {
  uint16_t type;
  uint16_t whence;
  uint32_t reserved0;
  int64_t start;
  int64_t len;
  uint32_t pid;
  uint32_t reserved1;
};
_Static_assert(sizeof(struct wasix_file_lock) == 32, "FileLock is 32 bytes");

__attribute__((import_module("wasix_32v1"), import_name("fd_lock_range")))
uint16_t wasix_fd_lock_range(int fd, uint32_t cmd, struct wasix_file_lock* lock);

#define CMD_GETLK 0
#define CMD_SETLK 1
#define CMD_SETLKW 2

#define T_RDLCK 0
#define T_WRLCK 1
#define T_UNLCK 2

#define WASI_ESUCCESS 0
#define WASI_EAGAIN 6
#define WASI_EBADF 8
#define WASI_EDEADLK 16
#define WASI_EINVAL 28

#define PATH "/locks/fcntl.lock"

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

static int lock_range(int fd, uint32_t cmd, uint16_t type, int64_t start, int64_t len) {
  struct wasix_file_lock l;
  memset(&l, 0, sizeof l);
  l.type = type;
  l.whence = 0;
  l.start = start;
  l.len = len;
  return wasix_fd_lock_range(fd, cmd, &l);
}

static int open_file(int flags) {
  int fd = open(PATH, flags, 0644);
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

static void wait_ok(pid_t pid) {
  int status = 0;
  expect("waitpid", waitpid(pid, &status, 0), pid);
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    fail("child status", status);
  }
}

static void bad_arguments(void) {
  int ro = open_file(O_RDONLY);
  expect("WRLCK on a read-only fd", lock_range(ro, CMD_SETLK, T_WRLCK, 0, 1), WASI_EBADF);
  expect("cmd 3", lock_range(ro, 3, T_RDLCK, 0, 1), WASI_EINVAL);
  expect("type 3", lock_range(ro, CMD_SETLK, 3, 0, 1), WASI_EINVAL);
  expect("start below 0", lock_range(ro, CMD_SETLK, T_RDLCK, -1, 1), WASI_EINVAL);
  expect("range past i64", lock_range(ro, CMD_SETLK, T_RDLCK, INT64_MAX, 2), WASI_EINVAL);
  expect("GETLK of UNLCK", lock_range(ro, CMD_GETLK, T_UNLCK, 0, 1), WASI_EINVAL);

  struct wasix_file_lock l;
  memset(&l, 0, sizeof l);
  l.type = T_RDLCK;
  l.len = 1;
  l.reserved0 = 1;
  expect("reserved field set", wasix_fd_lock_range(ro, CMD_SETLK, &l), WASI_EINVAL);
  memset(&l, 0, sizeof l);
  l.type = T_RDLCK;
  l.whence = 3;
  expect("whence 3", wasix_fd_lock_range(ro, CMD_SETLK, &l), WASI_EINVAL);

  int pipefd[2];
  expect("pipe", pipe(pipefd), 0);
  expect("lock on a pipe", lock_range(pipefd[1], CMD_SETLK, T_WRLCK, 0, 0), WASI_EINVAL);
  close(pipefd[0]);
  close(pipefd[1]);
  close(ro);
}

// The child checks the parent's read lock on [0, 10).
static void shared_and_conflicting_locks(int fd, pid_t parent) {
  expect("parent RDLCK", lock_range(fd, CMD_SETLK, T_RDLCK, 0, 10), WASI_ESUCCESS);

  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", pid);
  }
  if (pid == 0) {
    int own = open_file(O_RDWR);
    expect("child RDLCK beside RDLCK", lock_range(own, CMD_SETLK, T_RDLCK, 0, 10),
           WASI_ESUCCESS);
    expect("child WRLCK", lock_range(own, CMD_SETLK, T_WRLCK, 5, 10), WASI_EAGAIN);

    struct wasix_file_lock l;
    memset(&l, 0, sizeof l);
    l.type = T_WRLCK;
    l.start = 0;
    l.len = 20;
    expect("GETLK", wasix_fd_lock_range(own, CMD_GETLK, &l), WASI_ESUCCESS);
    expect("GETLK type", l.type, T_RDLCK);
    expect("GETLK whence", l.whence, 0);
    expect("GETLK start", l.start, 0);
    expect("GETLK len", l.len, 10);
    expect("GETLK pid", l.pid, parent);

    memset(&l, 0, sizeof l);
    l.type = T_WRLCK;
    l.start = 50;
    l.len = 10;
    expect("GETLK, no conflict", wasix_fd_lock_range(own, CMD_GETLK, &l), WASI_ESUCCESS);
    expect("GETLK, no conflict type", l.type, T_UNLCK);
    exit(0);
  }
  wait_ok(pid);
}

// After the parent closed an fd of the file, a child can lock all of it.
static void child_can_lock_everything(const char* what) {
  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", pid);
  }
  if (pid == 0) {
    int own = open_file(O_RDWR);
    struct wasix_file_lock l;
    memset(&l, 0, sizeof l);
    l.type = T_WRLCK;
    expect(what, wasix_fd_lock_range(own, CMD_GETLK, &l), WASI_ESUCCESS);
    expect(what, l.type, T_UNLCK);
    expect(what, lock_range(own, CMD_SETLK, T_WRLCK, 0, 0), WASI_ESUCCESS);
    exit(0);
  }
  wait_ok(pid);
}

static void closing_any_fd_releases(int fd) {
  expect("WRLCK", lock_range(fd, CMD_SETLK, T_WRLCK, 20, 10), WASI_ESUCCESS);
  int dup_fd = dup(fd);
  close(dup_fd);
  child_can_lock_everything("after closing a dup");

  expect("WRLCK again", lock_range(fd, CMD_SETLK, T_WRLCK, 0, 0), WASI_ESUCCESS);
  int other = open_file(O_RDONLY);
  close(other);
  child_can_lock_everything("after closing a second open");
}

static void a_cycle_gives_edeadlk_in_one_process(int fd) {
  expect("parent holds byte 0", lock_range(fd, CMD_SETLK, T_WRLCK, 0, 1), WASI_ESUCCESS);

  int to_parent[2];
  expect("pipe", pipe(to_parent), 0);

  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", pid);
  }
  if (pid == 0) {
    close(to_parent[0]);
    int own = open_file(O_RDWR);
    expect("child holds byte 1", lock_range(own, CMD_SETLK, T_WRLCK, 1, 1), WASI_ESUCCESS);
    write_byte(to_parent[1], 'r');
    // Give the parent time to block on byte 1.
    usleep(200 * 1000);
    int r = lock_range(own, CMD_SETLKW, T_WRLCK, 0, 1);
    if (r == WASI_EDEADLK) {
      // Give up byte 1, so the parent gets it.
      expect("child UNLCK", lock_range(own, CMD_SETLK, T_UNLCK, 1, 1), WASI_ESUCCESS);
      write_byte(to_parent[1], 'D');
    } else if (r == WASI_ESUCCESS) {
      write_byte(to_parent[1], 'L');
    } else {
      fail("child SETLKW", r);
    }
    exit(0);
  }

  close(to_parent[1]);
  expect("child holds its byte", read_byte(to_parent[0]), 'r');
  int r = lock_range(fd, CMD_SETLKW, T_WRLCK, 1, 1);
  if (r == WASI_EDEADLK) {
    // Give up byte 0, so the child gets it.
    expect("parent UNLCK", lock_range(fd, CMD_SETLK, T_UNLCK, 0, 1), WASI_ESUCCESS);
  } else if (r != WASI_ESUCCESS) {
    fail("parent SETLKW", r);
  }
  char child = read_byte(to_parent[0]);
  wait_ok(pid);
  if (!((r == WASI_ESUCCESS && child == 'D') || (r == WASI_EDEADLK && child == 'L'))) {
    printf("FAIL cycle: parent %d, child %c\n", r, child);
    exit(1);
  }
  close(to_parent[0]);
  expect("parent UNLCK all", lock_range(fd, CMD_SETLK, T_UNLCK, 0, 0), WASI_ESUCCESS);
}

int main(void) {
  int fd = open_file(O_CREAT | O_RDWR);
  char data[100];
  memset(data, 'x', sizeof data);
  expect("write", write(fd, data, sizeof data), (long)sizeof data);

  bad_arguments();
  // bad_arguments closed a read-only fd of the file: no locks were held.
  pid_t parent = getpid();
  shared_and_conflicting_locks(fd, parent);
  closing_any_fd_releases(fd);
  a_cycle_gives_edeadlk_in_one_process(fd);
  close(fd);
  printf("fcntl ok\n");
  return 0;
}

// /proc/self/exe links to the program each process runs: the absolute path
// a spawn resolved (also for a relative one), the new program after an exec,
// and still the old one after an exec that failed. It reads as a symlink and
// opens the program file.
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static int fail(int code, const char *what) {
  fprintf(stderr, "%s (errno %d)\n", what, errno);
  return code;
}

// /proc/self/exe must link to `want` and lead to a wasm module.
static int check_exe(const char *want) {
  char buf[PATH_MAX];
  ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
  if (n < 0) return fail(10, "readlink /proc/self/exe");
  buf[n] = 0;
  if (strcmp(buf, want) != 0) {
    fprintf(stderr, "/proc/self/exe is %s, want %s\n", buf, want);
    return 11;
  }
  struct stat st;
  if (lstat("/proc/self/exe", &st) != 0 || !S_ISLNK(st.st_mode)) return fail(12, "lstat: no symlink");
  if (st.st_size != (off_t)strlen(want)) return fail(13, "lstat: size is not the target's length");
  if (stat("/proc/self/exe", &st) != 0 || !S_ISREG(st.st_mode)) return fail(14, "stat: no regular file");
  int fd = open("/proc/self/exe", O_RDONLY);
  if (fd < 0) return fail(15, "open /proc/self/exe");
  char magic[4];
  if (read(fd, magic, 4) != 4 || memcmp(magic, "\0asm", 4) != 0) return fail(16, "no wasm module");
  close(fd);
  return 0;
}

static int run(const char *path, char *const argv[]) {
  pid_t pid;
  int err = posix_spawn(&pid, path, NULL, NULL, argv, environ);
  if (err != 0) {
    errno = err;
    return fail(20, path);
  }
  int status;
  if (waitpid(pid, &status, 0) != pid) return fail(21, "waitpid");
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    fprintf(stderr, "%s %s: status 0x%x\n", path, argv[1], status);
    return 22;
  }
  return 0;
}

int main(int argc, char **argv) {
  if (argc == 3 && strcmp(argv[1], "check") == 0) return check_exe(argv[2]);
  if (argc == 4 && strcmp(argv[1], "exec") == 0) {
    // An exec that fails keeps this program's link.
    char *bad[] = {"bad.wasm", NULL};
    execv("./bad.wasm", bad);
    int r = check_exe(argv[2]);
    if (r != 0) return 30 + r;
    // An exec points it at the new program.
    char *next[] = {argv[3], "check", argv[3], NULL};
    execv(argv[3], next);
    return fail(31, "execv");
  }

  int r;
  // A relative spawn: the link holds the absolute path.
  char *relative[] = {"main.wasm", "check", "/home/main.wasm", NULL};
  if ((r = run("./main.wasm", relative)) != 0) return r;
  // Another program: the link is the child's own.
  char *other[] = {"other.wasm", "check", "/home/other.wasm", NULL};
  if ((r = run("/home/other.wasm", other)) != 0) return r;
  // exec, after a failed exec.
  char *exec[] = {"main.wasm", "exec", "/home/main.wasm", "/home/other.wasm", NULL};
  if ((r = run("./main.wasm", exec)) != 0) return r;

  printf("proc-self-exe ok\n");
  return 0;
}

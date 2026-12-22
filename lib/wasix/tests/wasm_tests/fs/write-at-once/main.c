//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#MappedDirectory: $temp:/host
//#ExpectedStdout: ok

// Programs that write to one file at the same moment. With one descriptor each write
// starts where the last one has stopped; with O_APPEND, also with a descriptor each,
// it starts at the end. Not a line may be lost: it could be the one that says FAIL.
// And a folder that several make is made by one, which locks are built on.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

enum { WRITERS = 4, LINES = 400, ROUNDS = 40 };

static int bad;

static void lines(int fd, int who) {
  for (int i = 0; i < LINES; i++) {
    char start[16];
    // Two pieces, as stdio of the C library has them.
    struct iovec line[2] = {{start, snprintf(start, sizeof start, "%d ", who)},
                            {"0123456789\n", 11}};
    if (writev(fd, line, 2) != (ssize_t)line[0].iov_len + 11) _exit(1);
  }
  _exit(0);
}

static void all_done(void) {
  int status;
  while (wait(&status) > 0) bad += status != 0;
}

static void judge(const char *what, const char *path) {
  int count[WRITERS] = {0}, who, wrong = 0;
  char text[64];
  FILE *file = fopen(path, "r");
  while (file && fgets(text, sizeof text, file)) {
    if (sscanf(text, "%d ", &who) == 1 && who >= 0 && who < WRITERS &&
        !strcmp(text + 2, "0123456789\n"))
      count[who]++;
    else
      wrong++;
  }
  if (file) fclose(file);
  for (int i = 0; i < WRITERS; i++)
    if (count[i] != LINES) bad++, printf("%s: writer %d has %d lines\n", what, i, count[i]);
  if (wrong) bad++, printf("%s: %d broken lines\n", what, wrong);
}

int main(void) {
  char name[32];
  if (chdir("/host")) return 1;

  int shared = open("shared", O_WRONLY | O_CREAT | O_TRUNC, 0644);
  for (int i = 0; i < WRITERS; i++)
    if (!fork()) lines(shared, i);
  all_done();
  close(shared);
  judge("one descriptor", "shared");

  close(open("own", O_WRONLY | O_CREAT, 0644));
  for (int i = 0; i < WRITERS; i++)
    if (!fork()) lines(open("own", O_WRONLY | O_APPEND), i);
  all_done();
  judge("O_APPEND", "own");

  for (int round = 0; round < ROUNDS; round++) {
    snprintf(name, sizeof name, "d%d", round);
    for (int i = 0; i < WRITERS; i++)
      if (!fork()) _exit(!mkdir(name, 0755) ? 3 : errno == EEXIST ? 4 : 5);
    int status, made = 0, there = 0;
    while (wait(&status) > 0) made += WEXITSTATUS(status) == 3, there += WEXITSTATUS(status) == 4;
    if (made != 1 || there != WRITERS - 1)
      bad++, printf("%s: %d made it, %d found it\n", name, made, there);
  }

  // pwrite leaves the cursor alone, and so does a seek that fails.
  int fd = open("seek", O_RDWR | O_CREAT | O_TRUNC, 0644);
  if (write(fd, "abcdef", 6) != 6 || pwrite(fd, "X", 1, 1) != 1) bad++;
  if (lseek(fd, -9, SEEK_CUR) != -1 || errno != EINVAL) bad++, printf("a seek to -3\n");
  if (lseek(fd, 0, SEEK_CUR) != 6) bad++, printf("the cursor has moved\n");
  close(fd);

  if (!bad) printf("ok\n");
  return bad != 0;
}

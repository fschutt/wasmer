//#ExpectedStdout: ok

// The files of /dev are devices: `set -C; echo a > /dev/null` of a shell asks for it, and
// /dev/full says that there is no room, which is how a program is tried on a full disk.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int bad;

int main(void) {
  const char *names[] = {"/dev/null", "/dev/zero", "/dev/full", "/dev/urandom"};
  for (int i = 0; i < 4; i++) {
    struct stat st;
    char buf[16];
    memset(buf, 1, sizeof buf);
    int fd = open(names[i], O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (stat(names[i], &st) || !S_ISCHR(st.st_mode)) bad++, printf("%s is no device\n", names[i]);
    if (fstat(fd, &st) || !S_ISCHR(st.st_mode)) bad++, printf("%s open is no device\n", names[i]);
    if (isatty(fd)) bad++, printf("%s is a terminal\n", names[i]);
    ssize_t got = read(fd, buf, sizeof buf);
    if (got != (i ? 16 : 0)) bad++, printf("%s: read %d\n", names[i], (int)got);
    if ((i == 1 || i == 2) && (buf[0] || buf[15])) bad++, printf("%s: no zeros\n", names[i]);
    errno = 0;
    ssize_t put = write(fd, "text", 4);
    if (i == 2 ? put != -1 || errno != ENOSPC : put != 4)
      bad++, printf("%s: wrote %d, %s\n", names[i], (int)put, strerror(errno));
    close(fd);
  }
  if (!bad) printf("ok\n");
  return bad != 0;
}

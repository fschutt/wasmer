//#MappedDirectory: $temp:/host
//#ExpectedStdout: ok

// Threads make the same file at the same moment. Without O_EXCL each of them
// opens it, whoever was first; with O_EXCL one does and the others get EEXIST.
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define THREADS 6
#define FILES 200

static const char *folder;
static int exclusive;
static pthread_barrier_t start;
static atomic_int made[FILES], bad;

static void *run(void *unused) {
  (void)unused;
  for (int i = 0; i < FILES; i++) {
    char path[64];
    snprintf(path, sizeof path, "%s/%s%d", folder, exclusive ? "x" : "f", i);
    pthread_barrier_wait(&start);
    int fd = open(path, O_RDWR | O_CREAT | (exclusive ? O_EXCL : 0), 0644);
    if (fd >= 0) {
      made[i]++;
      close(fd);
    } else if (!exclusive || errno != EEXIST) {
      printf("open %s: %s\n", path, strerror(errno));
      bad++;
    }
  }
  return NULL;
}

int main(void) {
  const char *folders[] = {"/tmp", "/host"};
  pthread_barrier_init(&start, NULL, THREADS);
  for (int f = 0; f < 2; f++) {
    folder = folders[f];
    mkdir(folder, 0755);
    for (exclusive = 0; exclusive < 2; exclusive++) {
      pthread_t threads[THREADS];
      memset(made, 0, sizeof made);
      for (int t = 0; t < THREADS; t++) pthread_create(&threads[t], NULL, run, NULL);
      for (int t = 0; t < THREADS; t++) pthread_join(threads[t], NULL);
      for (int i = 0; i < FILES; i++)
        if (made[i] != (exclusive ? 1 : THREADS)) {
          printf("%s: file %d was opened %d times\n", folder, i, made[i]);
          bad++;
        }
    }
  }
  if (bad) return 1;
  printf("ok");
  return 0;
}

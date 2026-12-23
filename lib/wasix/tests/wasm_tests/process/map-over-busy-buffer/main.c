//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#MappedDirectory:$temp:/host
//#ExpectedStdout: read: EFAULT
//#ExpectedStdout: the program goes on
//#SkipEngine:V8:memory objects need the sys backend
//#UnixOnly:true

// One thread waits in read() for the bytes of a pipe. The other maps an empty
// file over the buffer, whose pages all lie past the end of the file, and then
// sends them: the read fails, the program goes on. (wasix_32v1 is called
// directly, as in file-mappings.)

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define PAGE 65536u
#define PROT_RW 3u
#define M_SHARED 0x01u
#define M_PRIVATE 0x02u
#define M_FIXED 0x10u
#define M_ANON 0x20u

__attribute__((import_module("wasix_32v1"), import_name("mmap"))) int32_t
wx_mmap(void* addr, size_t len, uint32_t prot, uint32_t flags, uint32_t fd, uint64_t offset,
        void** ret);

static int ends[2];
static void* buffer;

static void* reader(void* arg) {
  (void)arg;
  errno = 0;
  ssize_t n = read(ends[0], buffer, PAGE);
  printf("read: %s\n", n < 0 && errno == EFAULT ? "EFAULT" : n < 0 ? strerror(errno) : "ok");
  return NULL;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  static char bytes[4096];
  int fd = open("/host/file", O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (fd < 0 || pipe(ends) != 0) return 2;
  if (wx_mmap(NULL, PAGE, PROT_RW, M_PRIVATE | M_ANON, (uint32_t)-1, 0, &buffer) != 0) return 2;

  pthread_t thread;
  if (pthread_create(&thread, NULL, reader, NULL) != 0) return 2;
  usleep(500000);
  void* over = NULL;
  if (wx_mmap(buffer, PAGE, PROT_RW, M_SHARED | M_FIXED, (uint32_t)fd, 0, &over) != 0) return 2;
  if (over != buffer) return 2;
  if (write(ends[1], bytes, sizeof bytes) != (ssize_t)sizeof bytes) return 2;
  pthread_join(thread, NULL);
  printf("the program goes on\n");
  return 0;
}

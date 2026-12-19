//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: rounds 64 sum 2080
// setjmp in an outer frame, then in each round: checkpoints in deeper calls
// that return, a checkpoint shallower than those, and a longjmp to the outer
// frame from a deeper call chain (the pattern of bash's reader loop and its
// function calls). Every round must land in main again.
#include <setjmp.h>
#include <stdio.h>
#include <string.h>

#define ROUNDS 64
#define NOINLINE __attribute__((noinline))

static sigjmp_buf top;

// A frame of `size` bytes filled with a pattern that checkpoints and returns
#define CHECKPOINT_FN(name, size)                                              \
  static NOINLINE int name(int round) {                                        \
    volatile unsigned char pad[size];                                          \
    jmp_buf here;                                                              \
    memset((void *)pad, (round & 1) ? 0xff : 0x00, sizeof pad);                \
    if (setjmp(here) != 0)                                                     \
      return -1;                                                               \
    return pad[size - 1] + pad[0];                                             \
  }

CHECKPOINT_FN(checkpoint16, 16)
CHECKPOINT_FN(checkpoint200, 200)
CHECKPOINT_FN(checkpoint1024, 1024)
CHECKPOINT_FN(checkpoint4000, 4000)

static NOINLINE int nest(int n, int round) {
  volatile unsigned char pad[96];
  memset((void *)pad, round * 7 + n, sizeof pad);
  int r = n == 0 ? checkpoint200(round) : nest(n - 1, round);
  return r + pad[n % 96];
}

static NOINLINE void jump_from(int n, int value) {
  volatile unsigned char pad[64];
  memset((void *)pad, n, sizeof pad);
  if (n == 0)
    siglongjmp(top, value);
  jump_from(n - 1, value);
  pad[0]++;
}

static NOINLINE void round_body(int round) {
  volatile int sink = 0;
  sink += nest(round % 9, round);
  switch (round % 4) {
  case 0:
    sink += checkpoint16(round);
    break;
  case 1:
    sink += checkpoint1024(round);
    break;
  case 2:
    sink += checkpoint4000(round);
    break;
  default: {
    jmp_buf here;
    if (setjmp(here) != 0)
      return;
  } break;
  }
  sink += nest(round % 3, round + 1);
  jump_from(5 + round % 7, round + 1);
}

int main(void) {
  volatile int round = 0;
  volatile int sum = 0;
  int value = sigsetjmp(top, 1);
  if (value != 0) {
    if (value != round + 1) {
      printf("wrong value %d in round %d\n", value, round);
      return 1;
    }
    sum += value;
    round++;
  }
  if (round < ROUNDS) {
    round_body(round);
    printf("round_body returned in round %d\n", round);
    return 2;
  }
  printf("rounds %d sum %d\n", round, sum);
  return 0;
}

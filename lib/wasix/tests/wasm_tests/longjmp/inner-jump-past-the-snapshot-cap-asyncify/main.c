//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: nested 3000 top-once 3000
// More checkpoints than a thread keeps snapshots for (1024), with jumps to a
// snapshot that is not the outermost one:
// 1. each round takes setjmp(top), then setjmp(outer) in mid and
//    setjmp(inner) in leaf, and jumps to outer;
// 2. setjmp(once) is taken once, then each round nests three live levels
//    (a, b, c) and jumps from the innermost to b; at the end a deep call
//    jumps to once.
// Each jump must land; a lost snapshot ends the program with exit 79.
#include <setjmp.h>
#include <stdio.h>

#define ROUNDS 3000
#define NOINLINE __attribute__((noinline))

static jmp_buf top, outer, inner, once, a, b;
static volatile int nested, top_once;

static NOINLINE void leaf(int i) {
  volatile char p[64];
  p[0] = (char)i;
  (void)setjmp(inner);
}

static NOINLINE void mid(int i) {
  volatile char p[64];
  p[0] = (char)i;
  if (setjmp(outer) == 0) {
    leaf(i);
    longjmp(outer, 1);
  }
  nested++;
}

static NOINLINE void l3(int i) {
  volatile char p[64];
  jmp_buf c;
  p[0] = (char)i;
  if (setjmp(c) == 0)
    longjmp(b, 1);
}

static NOINLINE void l2(int i) {
  volatile char p[64];
  p[0] = (char)i;
  if (setjmp(b) == 0)
    l3(i);
  else
    top_once++;
}

static NOINLINE void l1(int i) {
  volatile char p[64];
  p[0] = (char)i;
  if (setjmp(a) == 0) {
    l2(i);
    longjmp(a, 1);
  }
}

static NOINLINE void jump_once(int depth) {
  volatile char p[128];
  p[0] = (char)depth;
  if (depth > 0)
    jump_once(depth - 1);
  longjmp(once, 1);
}

int main(void) {
  for (volatile int i = 0; i < ROUNDS; i++) {
    if (setjmp(top) == 0)
      mid(i);
  }
  if (setjmp(once) == 0) {
    for (volatile int i = 0; i < ROUNDS; i++)
      l1(i);
    jump_once(8);
  }
  printf("nested %d top-once %d\n", nested, top_once);
  return 0;
}

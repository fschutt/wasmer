// A library that is loaded after the fork, once in each process.

static int ready;

__attribute__((constructor)) static void extra_init(void) {
  ready = 5;
}

// The product, when the constructor has run.
int extra_mul(int a, int b) {
  return ready == 5 ? a * b : -1;
}

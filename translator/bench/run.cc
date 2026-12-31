// Loads a build of Teto, runs an ARM library with it, and prints how long that takes.
//   run <libberberis_arm64.so> <libbench.so> <loops>
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

#include <initializer_list>

#include "nativebridge/native_bridge.h"

static double Now() {
  timespec t;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
  return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

int main(int argc, char** argv) {
  if (argc != 4) return 2;
  void* teto = dlopen(argv[1], RTLD_NOW | RTLD_GLOBAL);
  if (!teto) return puts(dlerror()), 1;
  auto* bridge = static_cast<android::NativeBridgeCallbacks*>(dlsym(teto, "NativeBridgeItf"));
  static android::NativeBridgeRuntimeCallbacks runtime{};
  if (!bridge || !bridge->initialize(&runtime, "/data/local/tmp", "arm64")) return 1;
  void* library = bridge->loadLibrary(argv[2], RTLD_NOW);
  if (!library) return puts(bridge->getError()), 1;
  auto bench = reinterpret_cast<uint64_t (*)(int, int)>(bridge->getTrampolineWithJNICallType(
      library, "bench", "JII", 3, android::kJNICallTypeCriticalNative));
  if (!bench) return 1;
  for (int groups : {1, 12, 93}) {
    int loops = atoi(argv[3]) / groups;
    bench(groups, loops * 3);  // Until all of it is optimized
    double best = 1e9;
    uint64_t result = 0;
    for (int i = 0; i < 7; i++) {
      double start = Now();
      result = bench(groups, loops);
      double time = Now() - start;
      if (time < best) best = time;
    }
    printf("%d %.2f %llx\n", groups * 64, best, static_cast<unsigned long long>(result));
  }
  fflush(stdout);
  _exit(0);  // Teto is not made to be shut down.
}

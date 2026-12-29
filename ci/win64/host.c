#include <windows.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include "trout_rt.h"
#include "frames.h"

_Static_assert(sizeof(long) == 4 && sizeof(int64_t) == 8, "LLP64 required");
struct pair { int64_t a; double b; };
extern void trout_pair(int64_t, double, struct pair *);
extern int64_t trout_leaf(int64_t), trout_call_home(int64_t), trout_guarded(int64_t);
extern int64_t trout_main(void), trout_assertion(int64_t);
extern double trout_roundtrip(int64_t, double, int64_t, double, int64_t, double);
extern int check_preserved(int64_t, double, int64_t, double, int64_t, double);
#define DECLARE(n) extern int64_t trout_touch_##n(int64_t);
EACH_FRAME(DECLARE)

#define WIDE INT64_C(4294967301)
#define ARGS 1, 2.5, 3, 4.5, WIDE, 6.5

double mix(int64_t a, double b, int64_t c, double d, int64_t e, double f) {
    assert(a == 1 && b == 2.5 && c == 3 && d == 4.5 && e == WIDE && f == 6.5);
    return 8.25;
}

int64_t check_guard(int64_t x) {
    assert(x >= 0);
    return x == 7 ? -1 : x;
}

static void check_abi(void) {
    struct { int64_t before; struct pair out; int64_t after; } buf = {3, {0, 0}, 4};
    trout_pair(WIDE, 3.25, &buf.out);
    assert(buf.before == 3 && buf.out.a == WIDE + 1 && buf.out.b == 6.5 && buf.after == 4);
    assert(trout_leaf(WIDE) == WIDE + 1 && trout_call_home(1) == 16);
    assert(trout_roundtrip(ARGS) == 21.75 && check_preserved(ARGS) == 65535);
    assert(trout_guarded(6) == 6 && trout_assertion(7) == 7);
    DWORD64 base;
    assert(RtlLookupFunctionEntry((DWORD64)trout_roundtrip, &base, NULL));
    void *owner = NULL;
    assert(trout_rt_vm_map(&owner, 4096));
    trout_rt_vm_drop(&owner);
    assert(!owner);
#define TOUCH(n) assert(trout_touch_##n(n - 64) == ((n - 65) & 255)); \
                 assert(trout_touch_##n(n + 1) == -1);
    EACH_FRAME(TOUCH)
}

static double measure(int64_t (*fn)(int64_t), int64_t arg, int count) {
    LARGE_INTEGER freq, start, stop;
    QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&start);
    for (int i = 0; i < count; i++) fn(arg);
    QueryPerformanceCounter(&stop);
    return (stop.QuadPart - start.QuadPart) * 1e9 / freq.QuadPart / count;
}

int main(int argc, char **argv) {
    assert(argc == 2);
    if (!strcmp(argv[1], "assert")) return (int)trout_assertion(0);
    if (!strcmp(argv[1], "req")) return (int)trout_guarded(-1);
    if (!strcmp(argv[1], "ens")) return (int)trout_guarded(7);
    check_abi();
    if (!strcmp(argv[1], "run")) return (int)trout_main();
    for (int i = 0; i < 32; i++) {
        printf("%.3f %.3f %.3f\n", measure(trout_call_home, 1, 100000),
               measure(trout_touch_512, 448, 2000), measure(trout_touch_65536, 65472, 20));
    }
    return 0;
}

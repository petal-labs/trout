#ifndef TROUT_RT_H
#define TROUT_RT_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
void trout_rt_print_i64(int64_t value);
void trout_rt_print_f64(double value);
void trout_rt_print_str(const char *terminated);
void trout_rt_print_bytes(const uint8_t *data, int64_t length);
double trout_rt_float(int64_t operation, double a, double b, double c);
/* Buffers and vectored payloads live for one synchronous call. Output ranges must be disjoint and writable. */
int64_t trout_rt_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
void trout_rt_release_files(const void *owner, int64_t extent);
typedef struct {
    int64_t passed, deterministic;
    uint64_t elapsed_ms;
} TroutReplayResult;
/* Workers get separate frame addresses, retained only until both workers finish. */
int64_t trout_rt_thread_pair(void (*a)(int64_t *), int64_t *x, void (*b)(int64_t *), int64_t *y);
void trout_rt_print_sim_trace(void);
TroutReplayResult trout_rt_sim_run(uint64_t seed, int64_t (*test)(void));
int64_t trout_rt_utf8(const uint8_t *data, int64_t length);
void *trout_rt_vm_map(void **owner, int64_t bytes);
void trout_rt_vm_drop(void **owner);
int64_t trout_rt_pool_op(int64_t *table, int64_t words, int64_t op, int64_t a, int64_t b);
void trout_rt_trap(int64_t code);
/* The caller supplies the initialized, aligned frame of this poll function.
 * The callback runs synchronously with exclusive access to the frame and five
 * output words. It must not retain these pointers or unwind across the ABI. */
typedef void (*trout_rt_poll)(int64_t *frame, int64_t event, int64_t child,
                              int64_t value, int64_t out[5]);
typedef struct { int64_t tag, value; } trout_rt_result; /* 0 = Ok, 1 = Err, 2 = invalid input */
typedef struct { uint32_t delay_ms; int64_t value; uint32_t is_error, cancel_ms; } trout_rt_child;
trout_rt_result trout_rt_drive_sim(trout_rt_poll poll, int64_t *frame, size_t pool_bytes,
                                   uint64_t seed, trout_rt_child first, trout_rt_child second);
/* ipv4 uses network numeric order, e.g. 0x7f000001 for 127.0.0.1. */
trout_rt_result trout_rt_drive_os(trout_rt_poll poll, int64_t *frame, size_t pool_bytes,
                                  uint32_t ipv4, uint16_t port, uint32_t deadline_ms);
#ifdef __cplusplus
}
#endif
#endif

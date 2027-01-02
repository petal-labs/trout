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
/* Buffers and vectored payloads live for one synchronous call. Output ranges must be disjoint and writable.
 * Host ops are split by subsystem. Each pair takes only its own subsystem's ops. In a release build of
 * the runtime, an op that belongs to another pair returns -1; a debug build of the runtime fails a
 * debug assertion instead. trout_rt_input/trout_rt_output carry the core ops (decimal text, stdio,
 * env, clock, random, signals, zeroize, the constant-time word compare ct_eq_word, scheduling and
 * channels). A program links only the subsystems whose pairs it calls, and each subsystem creates
 * its state on its first op. Pool release reaches every subsystem that has state, whichever pair
 * created it. */
int64_t trout_rt_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* Files, directories, locks, temp files, memory maps and vectored file I/O. */
int64_t trout_rt_fs_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_fs_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* TCP, UDP, Unix sockets, multicast, name resolution and vectored socket I/O. */
int64_t trout_rt_net_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_net_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* TLS clients, listeners and peer identity. Wasm and the simulator return -4 (unsupported). */
int64_t trout_rt_tls_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_tls_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* Zstd and Brotli streams. */
int64_t trout_rt_compress_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_compress_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* SHA-2 digests, HMAC, HKDF and secret byte handles. */
int64_t trout_rt_crypto_hash_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_crypto_hash_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* ChaCha20-Poly1305 and AES-GCM. */
int64_t trout_rt_crypto_aead_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_crypto_aead_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* Ed25519, ECDSA P-256/P-384, ML-DSA, X25519 and Argon2. */
int64_t trout_rt_crypto_sig_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_crypto_sig_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* Subprocesses and their pipes. */
int64_t trout_rt_process_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_process_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
/* Pool-owned atomics, locks, semaphores and barriers. */
int64_t trout_rt_thread_input(int64_t op, const uint8_t *bytes, int64_t len, int64_t arg, const void *owner);
int64_t trout_rt_thread_output(int64_t op, uint8_t *bytes, int64_t len, int64_t arg);
void trout_rt_release_files(const void *owner, int64_t extent);
typedef struct {
    int64_t passed, deterministic;
    uint64_t elapsed_ms;
} TroutReplayResult;
/* Workers get separate frame addresses, retained only until both workers finish. */
int64_t trout_rt_thread_pair(void (*a)(int64_t *), int64_t *x, void (*b)(int64_t *), int64_t *y);
/* Submits one TaskGroup frame to a persistent executor; frame remains valid until completion/cancel. */
int64_t trout_rt_executor_submit(int64_t exec_id, int64_t slot_id,
                                 int64_t (*func)(int64_t *, int64_t), int64_t *frame);
void trout_rt_print_sim_trace(void);
/* Registers a blocking C function for worker-pool offload under `id` (0..=255). Returns 0,
   or -1 for an invalid id. `core::blocking_run(1024 + id, arg, timeout_ms)` then runs `f(arg)`
   on a bounded blocking worker instead of the calling scheduler thread. */
int64_t trout_rt_blocking_register_ffi(int64_t id, int64_t (*f)(int64_t));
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

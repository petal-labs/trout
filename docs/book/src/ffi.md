# Calling C and Being Called from C

Trout talks to C through `trusted extern "C"` imports and exported `trout_*` symbols. Imports need a `[trust]` entry in the root `trout.toml`, and every caller must be `@unverified`.

## Generating a C header

```sh
trout build --manifest trout.toml --emit-header api.h -o app.o
```

The header is derived from the lowered program, so it is identical for Cranelift and LLVM `-O3` and is byte-for-byte deterministic. It contains:

- **Imports.** The exact C prototype of each `trusted extern` function (`int32_t shim_add(int32_t, uint8_t);`). A C shim that includes the header fails to compile if its definition drifts from the `.tr` declaration.
- **Exports.** A prototype for each exported function whose parameters and result are scalars (`int64_t trout_call_add(int64_t a, int64_t b);`).
- **Omissions.** Exports that use a pointer or aggregate convention are listed as `omitted (internal calling convention)`; they are not part of the C-callable surface.

```c
#include <stdio.h>
#include "api.h"

int32_t shim_add(int32_t a, uint8_t b) { return a + (int32_t)b; }

int main(void) {
    printf("%lld\n", (long long)trout_call_add(40, 255));
    return 0;
}
```

Compile the shim with `-Wall -Wextra -Werror` and link it with the object and the Trout runtime archive.

## Symbol conventions

- `pub fn name` in the root file is exported as `trout_name`. Everything else has internal linkage.
- Exported integers travel in 64-bit slots (`int64_t`), `f64` as `double` and `f32` as `float`. Narrower widths exist only at a `trusted extern` boundary, where Trout applies the exact C width and extension rules.
- Aggregate results use an internal out-pointer convention. Do not call those symbols from C.
- The host supplies `trout_rt_trap(int64_t code)` semantics through the runtime: `101` is a failed `req`, `102` a failed `ens`.

## Blocking calls

Mark a C function that may block with `@blocking`. The compiler exports `trout_ffi_blocking_<name>`, which keeps the `req`/`ens` guards, and the header gives it an id:

```text
trusted extern "C" {
    @blocking
    fn slow_query(id: i32) -> i32 ! FFI
      req id >= 0
}
```

Register the export with `trout_rt_blocking_register_ffi(TROUT_BLOCKING_SLOW_QUERY, trout_ffi_blocking_slow_query)`. In an async function, `let r = slow_query(id)` then suspends instead of blocking the executor. Limits: one integer argument and an integer result; a guard trap on a worker must abort in your `trout_rt_trap`; `@sim_test` cannot run it. Floats and aggregates cannot be used in async frames: pass scalars or pointers instead.

## Opaque handles

Mark a struct `@linear` to make it a one-owner foreign handle. The checker enforces the release discipline:

```text
trusted extern "C" {
    fn db_open(id: i64) -> i64 ! FFI
    fn db_close(h: i64) ! FFI
}

@linear
pub struct Db { raw: i64 }

@unverified pub fn open(id: i64) -> Db ! FFI { Db { raw: db_open(id) } }
@unverified pub fn close(move db: Db) ! FFI { db_close(db.raw) }
```

A function that calls `close(move db)` twice, uses `db` afterwards, or lets a `let`-bound `Db` go out of scope without moving it is rejected with `E0320`. A `@linear` type must be declared in the file that uses it, and its fields are readable only there.

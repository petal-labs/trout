# tree-sitter-trout

Official Tree-sitter grammar and editor queries (`highlights.scm`, `indents.scm`, `locals.scm`) for the **Trout** systems language (Spec v0.1 / v0.2).

## Coverage

- All 40 reserved keywords (`spec`, `impl`, `fn`, `ghost`, `struct`, `enum`, `type`, `const`, `pub`, `use`, `let`, `mut`, `move`, `pool`, `self`, `if`, `else`, `match`, `for`, `while`, `in`, `return`, `break`, `continue`, `async`, `await`, `scope`, `req`, `ens`, `inv`, `dec`, `old`, `forall`, `exists`, `trusted`, `extern`, `dyn`, `as`, `true`, `false`)
- Formal verification contracts (`req`, `ens`, `inv`, `dec`, `old(...)`, `forall ... => ...`, `exists ... => ...`) and `ghost fn`
- Stack pool parameters (`mut p: @stack`), `@p` region qualifiers, `pool p = ...` declarations
- Explicit effect clauses (`! Alloc(p), Async, Net, ...`) and sync-only effect polymorphism (`[!E]`)
- Structured concurrency (`async scope(mut tasks) |s| { ... }`, `.await`)
- Explicit overflow arithmetic (`+%`, `-%`, `*%`, `+|`, `-|`, `*|`, `+?`, `-?`, `*?`)
- `trusted extern "C"` FFI blocks and attributes (`@test`, `@sim_test`, `@unverified`, `@rlimit(...)`)

## Development & Verification

```bash
npm install
npx tree-sitter generate
npx tree-sitter test
```

Parse every `.tr` file in the Trout repository:

```bash
find ../../examples ../../std -name '*.tr' -print0 | xargs -0 npx tree-sitter parse --quiet
```

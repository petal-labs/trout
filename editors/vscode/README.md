# Trout for VS Code & Cursor

Official VS Code and Cursor extension for the **Trout** agentic-first systems language, powered by `trout lsp`.

## Features

- **Syntax Highlighting**: Full TextMate grammar (`source.trout`) covering all 40 Trout keywords, verification contract directives (`req`, `ens`, `inv`, `dec`, `old`, `forall`, `exists`, `ghost`), `@stack` / `@p` region annotations, explicit effect clauses (`! Alloc(p)`, `! Async`, `! Net`), and overflow arithmetic operators (`+%`, `+|`, `+?`).
- **Semantic Tokens**: Rich AST-aware semantic highlighting served by `trout lsp`.
- **Inlay Hints**: Inline inferred types, `@p` pool regions, `! Async` `FutureFrame` byte sizes, and `proven` / `refuted` / `unknown` proof badges.
- **Proof Status Decorations & Status Bar**: Live per-function verification status indicators powered by `trout/proofStatus`.
- **Multi-file `trout.toml` Workspaces**: Cross-file go-to-definition, find references, workspace rename (with keyword validation), document/workspace symbols, completions, and `trout fmt` formatting.
- **Quick-Fix Code Actions**: One-click fixes for missing `! Alloc(p)` / `! Mem` / `! Async` / `! FFI` / `! Net` / `! IO` effect clauses, immutable `@stack` pool parameters (`E0310`), and document formatting.

## Requirements

Install the `trout` toolchain binary on your `PATH`, or configure `trout.server.path` in VS Code User Settings. Workspace settings cannot select an executable. Non-default executables require confirmation, and process-backed features remain disabled until the workspace is trusted.

## Building & Packaging

```bash
npm install
npm run compile
npx @vscode/vsce package
```

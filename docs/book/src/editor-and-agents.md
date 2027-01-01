# Editors, LSP, MCP & Coding Agents

Trout treats both human editors and AI coding agents as first-class clients of the compiler database (`trout-db`).

## Editor Support

- **Tree-sitter Grammar (`editors/tree-sitter-trout/`):** Full Spec v0.2 grammar with `highlights.scm`, `indents.scm`, and `locals.scm` queries for Neovim, Helix, Zed, and Emacs.
- **VS Code & Cursor Extension (`editors/vscode/`):** Launches `trout lsp` with multi-file `trout.toml` workspace sync, semantic tokens, inlay hints (inferred types, `@p` regions, `FutureFrame` sizes, inline `proven`/`refuted`/`unknown` badges), go-to-definition, find references, workspace rename, quick-fix code actions, and live proof status decorations.

## MCP Server (`trout mcp`) & Official Agent Skill

Configure your agent to launch `trout mcp` over standard input and output. For clients that use `mcpServers`, add this entry to the client configuration.

```json
{
  "mcpServers": {
    "trout": {
      "command": "trout",
      "args": ["mcp"]
    }
  }
}
```

Load `skills/trout/SKILL.md` from the repository or run `trout guide agents` for the offline guide.

| Category | MCP Tools |
| :--- | :--- |
| **Semantic Introspection (7)** | `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`, `trout_definition`, `trout_namespace` |
| **Edit-Verify-Test Loop (6)** | `trout_check`, `trout_test`, `trout_run`, `trout_sim`, `trout_fmt`, `trout_spec_lock` |

## Offline Compiler Self-Description (`trout describe`)

Before reading or editing a Trout codebase, coding agents and users can query the compiler binary directly with `trout describe` — no `trout.toml`, `std/`, network access, or external host tools are required:

```bash
# List available topics and audited compiler/target capabilities
trout describe --json
trout describe features --json

# Inspect exact syntax, operator precedence, built-in type layouts, builtins, or diagnostic codes
trout describe syntax match --json
trout describe types i64 --json
trout describe builtins rotate_left --json
trout describe diagnostics V0104 --json
```

Every `--json` command writes a single `schema_version: 1` object to stdout and nothing to stderr (`0` on success, `1` on unknown topic/item/flag or ambiguous alias). Use `trout doctor --json` when you need to inspect local host tool installations (`clang`, `lld`, sysroots, Wasm runners) instead of compiled-in compiler support.

## Generating API Documentation (`trout doc`)

Generate self-contained Markdown or HTML API docs including doc comments, contracts, `@stack` pools, explicit effects, and verified proof badges:

```bash
# Generate Markdown API reference for the entire standard library
trout doc --format markdown -o docs/api-std std/*.tr

# Generate HTML API documentation for a project
trout doc --format html -o target/doc --manifest trout.toml
```

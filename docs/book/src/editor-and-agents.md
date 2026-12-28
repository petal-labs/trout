# Editors, LSP, MCP & Coding Agents

Trout treats both human editors and AI coding agents as first-class clients of the compiler database (`trout-db`).

## Editor Support

- **Tree-sitter Grammar (`editors/tree-sitter-trout/`):** Full Spec v0.2 grammar with `highlights.scm`, `indents.scm`, and `locals.scm` queries for Neovim, Helix, Zed, and Emacs.
- **VS Code & Cursor Extension (`editors/vscode/`):** Launches `trout lsp` with multi-file `trout.toml` workspace sync, semantic tokens, inlay hints (inferred types, `@p` regions, `FutureFrame` sizes, inline `proven`/`refuted`/`unknown` badges), go-to-definition, find references, workspace rename, quick-fix code actions, and live proof status decorations.

## 12-Tool MCP Server (`trout mcp`) & Official Agent Skill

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
| **Semantic Introspection (6)** | `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`, `trout_definition` |
| **Edit-Verify-Test Loop (6)** | `trout_check`, `trout_test`, `trout_run`, `trout_sim`, `trout_fmt`, `trout_spec_lock` |

Installed external `trout-<subcmd>` plugins (such as `trout-ui`) that implement `--trout-mcp-manifest` (`trout-mcp-plugin/v1`) and `mcp` over stdio JSON-RPC 2.0 are automatically federated into `trout mcp` alongside the 12 built-in tools without shadowing built-in tool names. See [External subcommands and MCP plugins](../../cli.md#external-subcommands-and-mcp-plugins).

## Generating API Documentation (`trout doc`)

Generate self-contained Markdown or HTML API docs including doc comments, contracts, `@stack` pools, explicit effects, and verified proof badges:

```bash
# Generate Markdown API reference for the entire standard library
trout doc --format markdown -o docs/api-std std/*.tr

# Generate HTML API documentation for a project
trout doc --format html -o target/doc --manifest trout.toml
```

You have shared Project memory via the `folio` MCP server under project slug `trout`.
- At the start of work on this project, call `project_brief("trout")`.
- Before assuming prior context or decisions, call `project_recall("trout", query)`.
- Whenever a decision is made or changed, a task changes status, or you finish a session, call `project_update("trout", kind, ...)`.
- Reuse existing canonical keys when updating decisions, tasks, or facts; use `kind="note"` for long writeups and `kind="handoff"` when wrapping up.
- Follow the frozen language specification in `docs/spec-v0.1.md`.
- Keep `crates/trout-kernel` strictly zero-dependency and `unsafe`-free.

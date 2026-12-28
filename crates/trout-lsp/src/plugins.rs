//! External `trout-<subcmd>` discovery and MCP tool federation (`trout-mcp-plugin/v1`).
//!
//! Enables out-of-tree tools (such as `trout-ui`) to integrate with both:
//! - `trout <subcmd> [args...]` via `cargo-*`-style executable discovery across
//!   `TROUT_PLUGIN_PATH`, project `.trout/bin`, the `trout` binary directory, and `PATH`.
//! - `trout mcp` via safe, bounded manifest probing (`trout-<subcmd> --trout-mcp-manifest`)
//!   and stdio JSON-RPC 2.0 tool proxying (`trout-<subcmd> mcp`).

use crate::json_rpc::{json_int, json_obj_get, json_str, parse_json, to_compact_json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use trout_core::JsonVal;

/// Protocol identifier required in a plugin's `--trout-mcp-manifest` JSON response.
pub const MCP_PLUGIN_PROTOCOL: &str = "trout-mcp-plugin/v1";

/// Built-in top-level `trout` CLI subcommands that cannot be shadowed by external plugins.
pub const BUILTIN_SUBCOMMANDS: &[&str] = &[
    "new", "init", "add", "remove", "update", "fetch", "vendor", "publish", "registry", "fmt",
    "check", "verify", "build", "run", "test", "sim", "bench", "doc", "doctor", "setup", "guide",
    "spec", "query", "lsp", "mcp",
];

/// Built-in `trout mcp` tool names that cannot be shadowed by external MCP plugins.
pub const BUILTIN_MCP_TOOLS: &[&str] = &[
    "trout_surface",
    "trout_verify",
    "trout_effects",
    "trout_layout",
    "trout_trust_audit",
    "trout_definition",
    "trout_check",
    "trout_test",
    "trout_run",
    "trout_sim",
    "trout_fmt",
    "trout_spec_lock",
];

const DEFAULT_MANIFEST_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_CALL_TIMEOUT_MS: u64 = 60_000;
const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_CALL_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Discovered external `trout-<subcmd>` executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubcommand {
    pub name: String,
    pub path: PathBuf,
}

/// Returns `true` if `name` is one of the built-in `trout` CLI subcommands.
pub fn is_builtin_subcommand(name: &str) -> bool {
    BUILTIN_SUBCOMMANDS.contains(&name)
}

/// Returns `true` if `name` is one of the 12 built-in `trout mcp` tools.
pub fn is_builtin_mcp_tool(name: &str) -> bool {
    BUILTIN_MCP_TOOLS.contains(&name)
}

/// Validates an external subcommand name.
///
/// Names must be 1..=64 ASCII characters, start with a lowercase letter or digit,
/// and contain only lowercase letters, digits, `-`, or `_`. This prevents path
/// traversal (`../`), flags (`--foo`), or platform separators from being treated
/// as external subcommand names.
pub fn is_valid_subcommand_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Resolves the `trout` CLI executable path if available (`TROUT_BIN` or `current_exe()`).
pub fn resolve_trout_bin_path() -> Option<PathBuf> {
    if let Some(env_bin) = env::var_os("TROUT_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(cur) = env::current_exe()
        && cur.file_stem().and_then(|s| s.to_str()) == Some("trout")
        && cur.is_file()
    {
        return Some(cur);
    }
    None
}

/// Returns the ordered, deduplicated list of directories searched for `trout-<subcmd>` plugins.
///
/// Priority order (first match wins):
/// 1. `TROUT_PLUGIN_PATH` (OS path-list separated directories)
/// 2. `<project_root>/.trout/bin` (nearest ancestor containing `trout.toml`)
/// 3. `<cwd>/.trout/bin`
/// 4. Sibling directory of `TROUT_BIN` or the running `trout` binary
/// 5. `PATH`
pub fn plugin_search_dirs() -> Vec<PathBuf> {
    let cwd = env::current_dir().ok();
    let plugin_path = env::var_os("TROUT_PLUGIN_PATH");
    let trout_bin = resolve_trout_bin_path();
    let path_env = env::var_os("PATH");
    plugin_search_dirs_with(
        cwd.as_deref(),
        plugin_path.as_deref(),
        trout_bin.as_deref(),
        path_env.as_deref(),
    )
}

pub fn plugin_search_dirs_with(
    cwd: Option<&Path>,
    plugin_path_env: Option<&OsStr>,
    trout_bin: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    let mut push_dir = |dir: PathBuf| {
        if dir.as_os_str().is_empty() {
            return;
        }
        let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if seen.insert(key) {
            dirs.push(dir);
        }
    };

    if let Some(raw) = plugin_path_env {
        for dir in env::split_paths(raw) {
            push_dir(dir);
        }
    }

    if let Some(cwd_path) = cwd {
        if let Some(root) = discover_manifest_dir(cwd_path) {
            push_dir(root.join(".trout").join("bin"));
        }
        push_dir(cwd_path.join(".trout").join("bin"));
    }

    if let Some(bin_path) = trout_bin
        && let Some(parent) = bin_path.parent()
    {
        push_dir(parent.to_path_buf());
    }

    if let Some(raw) = path_env {
        for dir in env::split_paths(raw) {
            push_dir(dir);
        }
    }

    dirs
}

fn discover_manifest_dir(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join("trout.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn candidate_filenames(subcmd: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![
            format!("trout-{subcmd}.exe"),
            format!("trout-{subcmd}.cmd"),
            format!("trout-{subcmd}.bat"),
            format!("trout-{subcmd}"),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![format!("trout-{subcmd}")]
    }
}

fn extract_subcommand_from_filename(file_name: &str) -> Option<(String, u8)> {
    #[cfg(windows)]
    let (stem, rank) = {
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".exe") {
            (&file_name[..file_name.len() - 4], 0u8)
        } else if lower.ends_with(".cmd") {
            (&file_name[..file_name.len() - 4], 1u8)
        } else if lower.ends_with(".bat") {
            (&file_name[..file_name.len() - 4], 2u8)
        } else {
            (file_name, 3u8)
        }
    };
    #[cfg(not(windows))]
    let (stem, rank) = (file_name, 0u8);

    let subcmd = stem.strip_prefix("trout-")?;
    if !is_valid_subcommand_name(subcmd) || is_builtin_subcommand(subcmd) {
        return None;
    }
    Some((subcmd.to_string(), rank))
}

/// Finds the highest-priority executable for `trout-<subcmd>` in the default search directories.
pub fn find_external_subcommand(subcmd: &str) -> Option<PathBuf> {
    let dirs = plugin_search_dirs();
    find_external_subcommand_in(subcmd, &dirs)
}

/// Finds the highest-priority executable for `trout-<subcmd>` in `dirs`.
pub fn find_external_subcommand_in(subcmd: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if !is_valid_subcommand_name(subcmd) || is_builtin_subcommand(subcmd) {
        return None;
    }
    let names = candidate_filenames(subcmd);
    for dir in dirs {
        for fname in &names {
            let candidate = dir.join(fname);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Discovers all unique external `trout-<subcmd>` executables across the default search dirs.
pub fn discover_external_subcommands() -> Vec<ExternalSubcommand> {
    let dirs = plugin_search_dirs();
    discover_external_subcommands_in(&dirs)
}

/// Discovers all unique external `trout-<subcmd>` executables across `dirs` in priority order.
pub fn discover_external_subcommands_in(dirs: &[PathBuf]) -> Vec<ExternalSubcommand> {
    let mut found: Vec<ExternalSubcommand> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut dir_candidates: Vec<(String, u8, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((subcmd, rank)) = extract_subcommand_from_filename(file_name) else {
                continue;
            };
            if is_executable_file(&path) {
                dir_candidates.push((subcmd, rank, path));
            }
        }
        dir_candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        for (name, _, path) in dir_candidates {
            if seen_names.insert(name.clone()) {
                found.push(ExternalSubcommand { name, path });
            }
        }
    }

    found
}

/// A single MCP tool exported by an external `trout-<subcmd>` plugin.
#[derive(Debug, Clone)]
pub struct ExternalMcpTool {
    pub name: String,
    pub plugin_subcmd: String,
    pub plugin_path: PathBuf,
    pub schema: JsonVal,
}

/// Registry of discovered external MCP tools and their owning `trout-<subcmd>` executables.
#[derive(Debug, Default, Clone)]
pub struct McpPluginRegistry {
    tools: Vec<ExternalMcpTool>,
    by_name: BTreeMap<String, usize>,
}

impl McpPluginRegistry {
    /// Discovers external MCP plugins in the default search directories.
    pub fn discover() -> Self {
        if plugins_disabled_by_env() {
            return Self::default();
        }
        let subcommands = discover_external_subcommands();
        Self::discover_from_subcommands(&subcommands, manifest_timeout())
    }

    /// Discovers external MCP plugins from an explicit list of directories.
    pub fn discover_in(dirs: &[PathBuf]) -> Self {
        let subcommands = discover_external_subcommands_in(dirs);
        Self::discover_from_subcommands(&subcommands, manifest_timeout())
    }

    /// Probes a pre-discovered list of external subcommands with a bounded timeout.
    pub fn discover_from_subcommands(
        subcommands: &[ExternalSubcommand],
        timeout: Duration,
    ) -> Self {
        let mut reg = Self::default();
        let trout_bin = resolve_trout_bin_path();
        for sub in subcommands {
            if let Some(schemas) = probe_plugin_manifest(sub, trout_bin.as_deref(), timeout) {
                for (name, schema) in schemas {
                    if is_builtin_mcp_tool(&name) || reg.by_name.contains_key(&name) {
                        continue;
                    }
                    let idx = reg.tools.len();
                    reg.by_name.insert(name.clone(), idx);
                    reg.tools.push(ExternalMcpTool {
                        name,
                        plugin_subcmd: sub.name.clone(),
                        plugin_path: sub.path.clone(),
                        schema,
                    });
                }
            }
        }
        reg
    }

    /// Returns the MCP `Tool` JSON schemas for all discovered external tools.
    pub fn tool_schemas(&self) -> Vec<JsonVal> {
        self.tools.iter().map(|t| t.schema.clone()).collect()
    }

    /// Returns the owning plugin for `tool_name`, if registered.
    pub fn get(&self, tool_name: &str) -> Option<&ExternalMcpTool> {
        self.by_name.get(tool_name).map(|&idx| &self.tools[idx])
    }

    /// Returns the number of registered external MCP tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Returns `true` if no external MCP tools are registered.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Proxies a `tools/call` invocation to the owning external plugin via `<bin> mcp`.
    ///
    /// Returns `None` if `tool_name` is not registered in this registry.
    /// Returns `Some(Ok(mcp_result))` with the MCP `tools/call` result object
    /// (preserving `content` blocks such as text/image and `isError`), or
    /// `Some(Err((rpc_code, message)))` on JSON-RPC or plugin execution failure.
    pub fn call_tool(
        &self,
        tool_name: &str,
        args: Option<&JsonVal>,
    ) -> Option<Result<JsonVal, (i128, String)>> {
        let entry = self.get(tool_name)?;
        Some(invoke_plugin_mcp_tool(
            entry,
            args,
            resolve_trout_bin_path().as_deref(),
            call_timeout(),
        ))
    }
}

fn plugins_disabled_by_env() -> bool {
    match env::var("TROUT_MCP_DISABLE_PLUGINS") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

fn timeout_from_env(var: &str, default_ms: u64) -> Duration {
    env::var(var)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_millis(default_ms))
}

fn manifest_timeout() -> Duration {
    timeout_from_env("TROUT_MCP_PLUGIN_TIMEOUT_MS", DEFAULT_MANIFEST_TIMEOUT_MS)
}

fn call_timeout() -> Duration {
    timeout_from_env("TROUT_MCP_CALL_TIMEOUT_MS", DEFAULT_CALL_TIMEOUT_MS)
}

fn read_bounded(mut reader: impl Read, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut limited = reader.by_ref().take((max_bytes as u64).saturating_add(1));
    let _ = limited.read_to_end(&mut out);
    if out.len() > max_bytes {
        out.truncate(max_bytes);
    }
    out
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus, ()> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err(()),
        }
    }
}

fn probe_plugin_manifest(
    sub: &ExternalSubcommand,
    trout_bin: Option<&Path>,
    timeout: Duration,
) -> Option<Vec<(String, JsonVal)>> {
    let mut cmd = Command::new(&sub.path);
    cmd.arg("--trout-mcp-manifest")
        .env("TROUT_SUBCOMMAND", &sub.name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(bin) = trout_bin {
        cmd.env("TROUT_BIN", bin);
    }

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader_handle = thread::spawn(move || read_bounded(stdout, MAX_MANIFEST_BYTES));

    let status = match wait_with_timeout(&mut child, timeout) {
        Ok(s) => s,
        Err(()) => {
            // Do not join `reader_handle`: a timed-out script may leave a grandchild holding stdout.
            drop(reader_handle);
            return None;
        }
    };

    let bytes = reader_handle.join().ok()?;
    if !status.success() {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    parse_plugin_manifest(text.trim())
}

/// Parses and validates a `trout-mcp-plugin/v1` manifest JSON payload.
pub fn parse_plugin_manifest(json_text: &str) -> Option<Vec<(String, JsonVal)>> {
    let root = parse_json(json_text).ok()?;
    if json_obj_get(&root, "protocol").and_then(json_str) != Some(MCP_PLUGIN_PROTOCOL) {
        return None;
    }
    if let Some(transport) = json_obj_get(&root, "transport").and_then(json_str)
        && transport != "mcp-stdio"
    {
        return None;
    }
    let tools = match json_obj_get(&root, "tools") {
        Some(JsonVal::Array(arr)) => arr,
        _ => return None,
    };

    let mut out = Vec::new();
    for item in tools {
        let JsonVal::Object(obj) = item else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(json_str) else {
            continue;
        };
        if name.is_empty() || is_builtin_mcp_tool(name) {
            continue;
        }

        let mut normalized = obj.clone();
        if !matches!(normalized.get("description"), Some(JsonVal::Str(_))) {
            normalized.insert("description".into(), JsonVal::Str(String::new()));
        }
        match normalized.get("inputSchema") {
            Some(JsonVal::Object(_)) => {}
            None => {
                let mut schema = BTreeMap::new();
                schema.insert("type".into(), JsonVal::Str("object".into()));
                schema.insert("properties".into(), JsonVal::Object(BTreeMap::new()));
                normalized.insert("inputSchema".into(), JsonVal::Object(schema));
            }
            _ => continue,
        }

        out.push((name.to_string(), JsonVal::Object(normalized)));
    }
    Some(out)
}

fn invoke_plugin_mcp_tool(
    entry: &ExternalMcpTool,
    args: Option<&JsonVal>,
    trout_bin: Option<&Path>,
    timeout: Duration,
) -> Result<JsonVal, (i128, String)> {
    let mut cmd = Command::new(&entry.plugin_path);
    cmd.arg("mcp")
        .env("TROUT_SUBCOMMAND", &entry.plugin_subcmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(bin) = trout_bin {
        cmd.env("TROUT_BIN", bin);
    }

    let mut child = cmd.spawn().map_err(|e| {
        (
            -32603,
            format!(
                "failed spawning MCP plugin `trout-{}` ({}): {e}",
                entry.plugin_subcmd,
                entry.plugin_path.display()
            ),
        )
    })?;

    let mut stdin = child.stdin.take().ok_or_else(|| {
        (
            -32603,
            format!(
                "failed opening stdin for MCP plugin `trout-{}`",
                entry.plugin_subcmd
            ),
        )
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        (
            -32603,
            format!(
                "failed opening stdout for MCP plugin `trout-{}`",
                entry.plugin_subcmd
            ),
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        (
            -32603,
            format!(
                "failed opening stderr for MCP plugin `trout-{}`",
                entry.plugin_subcmd
            ),
        )
    })?;

    let (tx, rx) = mpsc::channel::<Result<JsonVal, String>>();
    let stdout_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match read_line_bounded(&mut reader, &mut buf, MAX_CALL_LINE_BYTES) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match parse_json(trimmed) {
                        Ok(val) => {
                            if json_obj_get(&val, "id").and_then(json_int) == Some(2) {
                                let _ = tx.send(Ok(val));
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(format!("invalid JSON from plugin: {e}")));
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("error reading plugin stdout: {e}")));
                    break;
                }
            }
        }
    });

    let stderr_handle = thread::spawn(move || read_bounded(stderr, MAX_STDERR_BYTES));

    let init_req = build_initialize_request();
    let initialized_notif = build_initialized_notification();
    let call_req = build_tools_call_request(&entry.name, args);

    let write_res = (|| -> std::io::Result<()> {
        writeln!(stdin, "{}", to_compact_json(&init_req))?;
        writeln!(stdin, "{}", to_compact_json(&initialized_notif))?;
        writeln!(stdin, "{}", to_compact_json(&call_req))?;
        stdin.flush()
    })();
    drop(stdin);

    if let Err(e) = write_res {
        let _ = child.kill();
        let _ = child.wait();
        drop(stdout_handle);
        drop(stderr_handle);
        return Err((
            -32603,
            format!(
                "failed sending MCP request to plugin `trout-{}`: {e}",
                entry.plugin_subcmd
            ),
        ));
    }

    let recv_res = rx.recv_timeout(timeout);
    match recv_res {
        Ok(Ok(response)) => {
            // Give the plugin a short grace period to exit cleanly after EOF, then terminate if needed.
            let _ = wait_with_timeout(&mut child, Duration::from_millis(200));
            drop(stdout_handle);
            drop(stderr_handle);
            extract_tool_call_response(&entry.plugin_subcmd, response)
        }
        Ok(Err(parse_err)) => {
            let _ = wait_with_timeout(&mut child, Duration::from_millis(200));
            drop(stdout_handle);
            let stderr_bytes = stderr_handle.join().unwrap_or_default();
            let stderr_s = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
            let detail = if stderr_s.is_empty() {
                parse_err
            } else {
                format!("{parse_err}; stderr: {stderr_s}")
            };
            Err((
                -32603,
                format!(
                    "MCP plugin `trout-{}` protocol error: {detail}",
                    entry.plugin_subcmd
                ),
            ))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            drop(stdout_handle);
            drop(stderr_handle);
            Err((
                -32603,
                format!(
                    "MCP plugin `trout-{}` timed out after {}ms calling `{}`",
                    entry.plugin_subcmd,
                    timeout.as_millis(),
                    entry.name
                ),
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let status = wait_with_timeout(&mut child, Duration::from_millis(200));
            let _ = stdout_handle.join();
            let stderr_bytes = stderr_handle.join().unwrap_or_default();
            let stderr_s = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
            let exit_desc = match status {
                Ok(s) => format!("exited with {s}"),
                Err(()) => "terminated unexpectedly".to_string(),
            };
            let detail = if stderr_s.is_empty() {
                exit_desc
            } else {
                format!("{exit_desc}; stderr: {stderr_s}")
            };
            Err((
                -32603,
                format!(
                    "MCP plugin `trout-{}` closed without replying to `{}` ({detail})",
                    entry.plugin_subcmd, entry.name
                ),
            ))
        }
    }
}

fn read_line_bounded(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "plugin response line exceeded maximum size",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let take = available.len();
        if total + take > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "plugin response line exceeded maximum size",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(take);
        total += take;
    }
}

fn build_initialize_request() -> JsonVal {
    let mut client_info = BTreeMap::new();
    client_info.insert("name".into(), JsonVal::Str("trout-mcp-proxy".into()));
    client_info.insert(
        "version".into(),
        JsonVal::Str(env!("CARGO_PKG_VERSION").into()),
    );

    let mut params = BTreeMap::new();
    params.insert("protocolVersion".into(), JsonVal::Str("2025-03-26".into()));
    params.insert("capabilities".into(), JsonVal::Object(BTreeMap::new()));
    params.insert("clientInfo".into(), JsonVal::Object(client_info));

    let mut req = BTreeMap::new();
    req.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    req.insert("id".into(), JsonVal::Int(1));
    req.insert("method".into(), JsonVal::Str("initialize".into()));
    req.insert("params".into(), JsonVal::Object(params));
    JsonVal::Object(req)
}

fn build_initialized_notification() -> JsonVal {
    let mut notif = BTreeMap::new();
    notif.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    notif.insert(
        "method".into(),
        JsonVal::Str("notifications/initialized".into()),
    );
    notif.insert("params".into(), JsonVal::Object(BTreeMap::new()));
    JsonVal::Object(notif)
}

fn build_tools_call_request(name: &str, args: Option<&JsonVal>) -> JsonVal {
    let mut params = BTreeMap::new();
    params.insert("name".into(), JsonVal::Str(name.into()));
    params.insert(
        "arguments".into(),
        args.cloned()
            .unwrap_or_else(|| JsonVal::Object(BTreeMap::new())),
    );

    let mut req = BTreeMap::new();
    req.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    req.insert("id".into(), JsonVal::Int(2));
    req.insert("method".into(), JsonVal::Str("tools/call".into()));
    req.insert("params".into(), JsonVal::Object(params));
    JsonVal::Object(req)
}

fn extract_tool_call_response(
    plugin_subcmd: &str,
    response: JsonVal,
) -> Result<JsonVal, (i128, String)> {
    if let Some(err_obj) = json_obj_get(&response, "error") {
        let code = json_obj_get(err_obj, "code")
            .and_then(json_int)
            .unwrap_or(-32603);
        let msg = json_obj_get(err_obj, "message")
            .and_then(json_str)
            .unwrap_or("external MCP tool returned an error")
            .to_string();
        return Err((code, msg));
    }
    let Some(result) = json_obj_get(&response, "result").cloned() else {
        return Err((
            -32603,
            format!("MCP plugin `trout-{plugin_subcmd}` response missing `result` and `error`"),
        ));
    };

    // Standard MCP tools/call result already carries a `content` array (text, image, resource, etc.).
    if matches!(json_obj_get(&result, "content"), Some(JsonVal::Array(_))) {
        return Ok(result);
    }

    // Wrap non-standard JSON results cleanly into a text content block.
    let mut text_block = BTreeMap::new();
    text_block.insert("type".into(), JsonVal::Str("text".into()));
    text_block.insert("text".into(), JsonVal::Str(result.to_pretty_string()));
    let mut wrapped = BTreeMap::new();
    wrapped.insert(
        "content".into(),
        JsonVal::Array(vec![JsonVal::Object(text_block)]),
    );
    wrapped.insert("isError".into(), JsonVal::Bool(false));
    Ok(JsonVal::Object(wrapped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(tag: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "trout_plugins_test_{}_{}_{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_exec(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn subcommand_name_validation_rejects_unsafe_and_flags() {
        assert!(is_valid_subcommand_name("ui"));
        assert!(is_valid_subcommand_name("ui-preview"));
        assert!(is_valid_subcommand_name("my_tool2"));
        assert!(is_valid_subcommand_name("0tool"));

        assert!(!is_valid_subcommand_name(""));
        assert!(!is_valid_subcommand_name("-ui"));
        assert!(!is_valid_subcommand_name("--help"));
        assert!(!is_valid_subcommand_name("_hidden"));
        assert!(!is_valid_subcommand_name("UI"));
        assert!(!is_valid_subcommand_name("../evil"));
        assert!(!is_valid_subcommand_name("a/b"));
        assert!(!is_valid_subcommand_name("a\\b"));
        assert!(!is_valid_subcommand_name("ui.exe"));
        assert!(!is_valid_subcommand_name("ui tool"));
        assert!(!is_valid_subcommand_name(&"a".repeat(65)));
    }

    #[test]
    fn builtin_guards_protect_core_commands_and_mcp_tools() {
        for sub in ["verify", "check", "build", "run", "test", "lsp", "mcp"] {
            assert!(is_builtin_subcommand(sub));
        }
        assert!(!is_builtin_subcommand("ui"));

        assert_eq!(BUILTIN_MCP_TOOLS.len(), 12);
        assert!(is_builtin_mcp_tool("trout_verify"));
        assert!(is_builtin_mcp_tool("trout_spec_lock"));
        assert!(!is_builtin_mcp_tool("trout_ui_snapshot"));
    }

    #[test]
    fn search_dir_priority_orders_override_project_bin_toolchain_and_path() {
        let root = make_temp_dir("priority");
        let override_dir = root.join("override");
        let project_dir = root.join("proj");
        let nested_cwd = project_dir.join("src").join("sub");
        let toolchain_dir = root.join("toolchain");
        let path_dir = root.join("sysbin");

        fs::create_dir_all(&override_dir).unwrap();
        fs::create_dir_all(&nested_cwd).unwrap();
        fs::create_dir_all(&toolchain_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        fs::write(
            project_dir.join("trout.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let fake_trout = toolchain_dir.join("trout");
        fs::write(&fake_trout, "").unwrap();

        let dirs = plugin_search_dirs_with(
            Some(&nested_cwd),
            Some(override_dir.as_os_str()),
            Some(&fake_trout),
            Some(path_dir.as_os_str()),
        );

        assert_eq!(
            dirs,
            vec![
                override_dir,
                project_dir.join(".trout").join("bin"),
                nested_cwd.join(".trout").join("bin"),
                toolchain_dir,
                path_dir,
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_parser_filters_builtin_collisions_and_normalizes_schema() {
        let raw = r#"{
            "protocol": "trout-mcp-plugin/v1",
            "tools": [
                {
                    "name": "trout_verify",
                    "description": "attempted shadow",
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "trout_ui_snapshot",
                    "description": "Capture UI snapshot"
                }
            ]
        }"#;
        let parsed = parse_plugin_manifest(raw).expect("valid manifest");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "trout_ui_snapshot");
        assert!(matches!(
            json_obj_get(&parsed[0].1, "inputSchema"),
            Some(JsonVal::Object(_))
        ));

        assert!(parse_plugin_manifest(r#"{"protocol":"other/v0","tools":[]}"#).is_none());
        assert!(
            parse_plugin_manifest(
                r#"{"protocol":"trout-mcp-plugin/v1","transport":"http","tools":[]}"#
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_respects_priority_and_executable_bit() {
        let root = make_temp_dir("exec");
        let dir_hi = root.join("hi");
        let dir_lo = root.join("lo");
        fs::create_dir_all(&dir_hi).unwrap();
        fs::create_dir_all(&dir_lo).unwrap();

        let hi_ui = dir_hi.join("trout-ui");
        let lo_ui = dir_lo.join("trout-ui");
        let non_exec = dir_hi.join("trout-nonexec");
        let builtin_shadow = dir_hi.join("trout-verify");

        write_exec(&hi_ui, "#!/bin/sh\nexit 0\n");
        write_exec(&lo_ui, "#!/bin/sh\nexit 0\n");
        write_exec(&builtin_shadow, "#!/bin/sh\nexit 0\n");
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();

        let dirs = vec![dir_hi.clone(), dir_lo.clone()];
        assert_eq!(
            find_external_subcommand_in("ui", &dirs),
            Some(hi_ui.clone())
        );
        assert_eq!(find_external_subcommand_in("nonexec", &dirs), None);
        assert_eq!(find_external_subcommand_in("verify", &dirs), None);
        assert_eq!(find_external_subcommand_in("../evil", &dirs), None);

        let all = discover_external_subcommands_in(&dirs);
        assert_eq!(
            all,
            vec![ExternalSubcommand {
                name: "ui".to_string(),
                path: hi_ui,
            }]
        );
        let _ = fs::remove_dir_all(&root);
    }
}

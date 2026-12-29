//! End-to-end Phase 2 CLI integration tests: Cranelift & LLVM O3 builds, stdio LSP & MCP servers.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn trout_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_trout"))
}

#[test]
fn cli_build_emits_cranelift_and_llvm_o3_ir_and_native_objects() {
    let root = repo_root();
    let spec = root.join("examples/prefix_sums/prefix.spec.tr");
    let imp = root.join("examples/prefix_sums/prefix.tr");
    let tmp = std::env::temp_dir().join(format!("trout_cli_p2_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let cl_o = tmp
        .join("prefix_cl")
        .with_extension(env!("TROUT_ENTRY_EXT"));
    let ll_o = tmp
        .join("prefix_ll")
        .with_extension(env!("TROUT_ENTRY_EXT"));

    let cl = Command::new(trout_bin())
        .args([
            "build",
            "--backend",
            "cranelift",
            "--emit-ir",
            "-o",
            cl_o.to_str().unwrap(),
            spec.to_str().unwrap(),
            imp.to_str().unwrap(),
        ])
        .output()
        .expect("failed running trout build cranelift");
    assert!(
        cl.status.success(),
        "cranelift build failed: {}",
        String::from_utf8_lossy(&cl.stderr)
    );
    assert!(String::from_utf8_lossy(&cl.stdout).contains("trout_prefix_sums"));
    assert!(std::fs::metadata(&cl_o).unwrap().len() > 0);

    let ll = Command::new(trout_bin())
        .args([
            "build",
            "--backend",
            "llvm",
            "--emit-ir",
            "-o",
            ll_o.to_str().unwrap(),
            spec.to_str().unwrap(),
            imp.to_str().unwrap(),
        ])
        .output()
        .expect("failed running trout build llvm");
    assert!(
        ll.status.success(),
        "llvm build failed: {}",
        String::from_utf8_lossy(&ll.stderr)
    );
    let ll_ir = String::from_utf8_lossy(&ll.stdout);
    assert!(ll_ir.contains("call void @llvm.assume"));
    assert!(ll_ir.contains("ptr noalias %pool"));
    assert!(ll_ir.contains("add nsw i64"));
    assert!(std::fs::metadata(&ll_o).unwrap().len() > 0);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn cli_lsp_stdio_roundtrip() {
    let mut child = Command::new(trout_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed spawning trout lsp");

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
    let shut = r#"{"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}"#;
    let exit = r#"{"jsonrpc":"2.0","method":"exit","params":null}"#;
    let payload = format!(
        "Content-Length: {}\r\n\r\n{}Content-Length: {}\r\n\r\n{}Content-Length: {}\r\n\r\n{}",
        init.len(),
        init,
        shut.len(),
        shut,
        exit.len(),
        exit
    );
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"trout-lsp\""));
    assert!(stdout.contains("\"hoverProvider\":true"));
}

#[test]
fn cli_mcp_stdio_roundtrip() {
    let root = repo_root();
    let spec = root.join("examples/prefix_sums/prefix.spec.tr");
    let imp = root.join("examples/prefix_sums/prefix.tr");

    let mut child = Command::new(trout_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed spawning trout mcp");

    let payload = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"trout_surface\",\"arguments\":{{\"files\":[\"{}\",\"{}\"]}}}}}}\n",
        trout_check::paths::file_uri(&spec),
        trout_check::paths::file_uri(&imp)
    );
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("trout-mcp"));
    assert!(stdout.contains("math.prefix::prefix_sums"));
}

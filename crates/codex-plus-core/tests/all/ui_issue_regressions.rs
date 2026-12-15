//! 只执行没有被管理器 npm test 收录的独立渲染器夹具。
//! 管理器单测和类型检查分别由 npm test、npm run check 负责，不在 Cargo 里重复启动。

use std::path::Path;
use std::process::Command;

#[track_caller]
pub(super) fn run_inject_tests(files: &[&str]) {
    assert!(!files.is_empty());
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/inject");
    let mut node = Command::new("node");
    // 单文件直接执行，避免 node --test 再起一个子进程。多文件由 Node 做进程隔离。
    if files.len() > 1 {
        node.arg("--test");
    }
    let output = node
        .args(files.iter().map(|name| dir.join(name)))
        .output()
        .expect("node is required for renderer tests");
    assert!(
        output.status.success(),
        "{files:?} exited with {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

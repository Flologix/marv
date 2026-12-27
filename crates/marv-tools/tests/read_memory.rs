//! What a read of a large file takes: alone in its process, since it looks at the process's peak memory.
#![cfg(target_os = "linux")]

use marv_tools::{ToolContext, builtin_tools, run_tool};

/// `read_file` made a slice for every line of the file to show 400 of them: 16 bytes for each line break, so 1.7 GB for
/// a 100 MB file of them, and four reads run side by side.
#[tokio::test]
async fn a_file_of_short_lines_takes_about_its_size() {
    let root = std::env::temp_dir().join(format!("marv-read-memory-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("big.txt"), "\n".repeat(20 << 20)).unwrap();
    let call = marv_core::ToolCall { id: "1".into(), name: "read_file".into(), arguments: r#"{"path": "big.txt"}"#.into() };
    let out = run_tool(&call, &ToolContext::new(&root), builtin_tools()).await.result;
    std::fs::remove_dir_all(&root).unwrap();
    assert!(out.output.ends_with("(Showing lines 1-400 of 20971520. Use offset=401 to read more.)"), "{}", out.output);
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).unwrap().trim().trim_end_matches(" kB");
    let peak = peak.parse::<u64>().unwrap() >> 10;
    assert!(peak < 200, "{peak} MB for a 20 MB file");
}

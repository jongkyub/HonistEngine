//! The page scripts' own tests (`checkout-page/test/*.test.mjs`), run with Node's test runner, so
//! a wrong version of a script that only those tests see fails this binary too.

use std::process::Command;

pub const PAGE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../checkout-page");

/// The folder of the page scripts' tests in `PAGE_DIR`, and the ending of each test file's name.
/// Node's test runner takes the files by name: Node 25 refuses a folder.
const TEST_DIR: &str = "test";
const TEST_FILE_SUFFIX: &str = ".test.mjs";

#[test]
fn the_page_scripts_pass_their_node_tests() {
    let mut files: Vec<String> = std::fs::read_dir(format!("{PAGE_DIR}/{TEST_DIR}"))
        .expect("read the page scripts' test folder")
        .map(|entry| entry.expect("a test folder entry").file_name())
        .filter_map(|name| name.into_string().ok())
        .filter(|name| name.ends_with(TEST_FILE_SUFFIX))
        .map(|name| format!("{TEST_DIR}/{name}"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no test file in {PAGE_DIR}/{TEST_DIR}");
    let output = Command::new("node")
        .current_dir(PAGE_DIR)
        .arg("--test")
        .args(&files)
        .output()
        .expect("run node (Node 20 on PATH)");
    assert!(
        output.status.success(),
        "the page scripts' tests failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

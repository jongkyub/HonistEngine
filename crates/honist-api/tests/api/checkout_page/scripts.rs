//! The page scripts' own tests (`checkout-page/test`), run with Node's test runner, so a wrong
//! version of a script that only those tests see fails this binary too.

use std::process::Command;

pub const PAGE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../checkout-page");

#[test]
fn the_page_scripts_pass_their_node_tests() {
    let output = Command::new("node")
        .current_dir(PAGE_DIR)
        .args(["--test", "test/"])
        .output()
        .expect("run node (Node 20 on PATH)");
    assert!(
        output.status.success(),
        "the page scripts' tests failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

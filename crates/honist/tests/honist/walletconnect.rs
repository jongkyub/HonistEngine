//! WalletConnect's two settings at the start of `honist run`: both or neither, a project ID of 32
//! hex digits, and a file the engine can read whose SHA-256 is the one of
//! `dist/index.umd.js` of `@walletconnect/universal-provider` 2.26.1. The test with the real file
//! runs only when `HONIST_TEST_WALLETCONNECT_FILE` names it (`just walletconnect`), since the
//! repository holds no byte of it.

use std::path::{Path, PathBuf};

use crate::support::Deployment;
use crate::support::engine::field;

const FILE: &str = "WALLETCONNECT_FILE";
const PROJECT_ID: &str = "WALLETCONNECT_PROJECT_ID";
/// The variable that names the real file for the test that needs it.
const REAL_FILE_VAR: &str = "HONIST_TEST_WALLETCONNECT_FILE";
const A_PROJECT_ID: &str = "0123456789abcdef0123456789abcdef";
/// Where the engine serves the file on the checkout page and on the link page.
const SERVED: [&str; 2] = [
    "/checkout/files/vendor/walletconnect.js",
    "/v1/link-page/files/vendor/walletconnect.js",
];

/// A folder of the test's own, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "honist-walletconnect-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&folder).expect("folder");
        Self(folder)
    }

    /// Writes `bytes` as the file `name` and returns its path.
    fn file(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).expect("write the file");
        path.to_str().expect("path").to_owned()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn ready() -> Deployment {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    deployment
}

/// Either setting alone refuses the start, and the refusal names both.
#[tokio::test]
async fn one_walletconnect_setting_alone_refuses_the_start() {
    let folder = Folder::new();
    let path = folder.file("walletconnect.js", b"x");
    for (set, value) in [(FILE, path.as_str()), (PROJECT_ID, A_PROJECT_ID)] {
        eprintln!("{set} alone");
        let mut deployment = ready().await;
        deployment.set(set, value);
        let engine = deployment.refused("settings").await;
        let last = engine.events().pop().expect("event");
        assert_eq!(
            field(&last, "reason"),
            format!("set both {FILE} and {PROJECT_ID}, or neither"),
            "{last}"
        );
    }
}

/// A project ID that is not 32 hex digits refuses the start; the refusal names the setting and
/// not the value.
#[tokio::test]
async fn a_project_id_that_is_not_32_hex_digits_refuses_the_start() {
    let folder = Folder::new();
    let path = folder.file("walletconnect.js", b"x");
    let mut deployment = ready().await;
    deployment.set(FILE, &path);
    let marker = deployment.markers.new_marker();
    for value in [
        marker.clone(),
        format!("{}{marker}", &A_PROJECT_ID[..A_PROJECT_ID.len() - 1]),
        A_PROJECT_ID[1..].to_owned(),
        format!("{A_PROJECT_ID}0"),
        format!("{}g", &A_PROJECT_ID[1..]),
        format!(" {}", &A_PROJECT_ID[1..]),
    ] {
        eprintln!("{PROJECT_ID} of {} characters", value.len());
        deployment.markers.add(&value);
        deployment.set(PROJECT_ID, &value);
        let engine = deployment.refused("settings").await;
        let last = engine.events().pop().expect("event");
        assert!(field(&last, "reason").contains(PROJECT_ID), "{last}");
    }
}

/// A file the engine cannot read, and a file whose SHA-256 is not the pinned one, refuse the
/// start with the WalletConnect check.
#[tokio::test]
async fn a_walletconnect_file_that_is_missing_or_not_the_pinned_one_refuses_the_start() {
    let folder = Folder::new();
    let missing = folder
        .0
        .join("missing.js")
        .to_str()
        .expect("path")
        .to_owned();
    let other = folder.file("other.js", b"globalThis.other = 1;\n");
    for (path, reason) in [
        (missing.as_str(), "cannot be read"),
        (
            other.as_str(),
            "is not dist/index.umd.js of @walletconnect/universal-provider 2.26.1",
        ),
    ] {
        eprintln!("{reason}");
        let mut deployment = ready().await;
        deployment.set(FILE, path);
        deployment.set(PROJECT_ID, A_PROJECT_ID);
        let engine = deployment.refused("walletconnect").await;
        let last = engine.events().pop().expect("event");
        assert!(field(&last, "reason").contains(reason), "{last}");
    }
}

/// With the real file, the engine starts and serves the bytes it read at start on both pages,
/// also after the file is gone.
#[tokio::test]
#[ignore = "needs the real file: HONIST_TEST_WALLETCONNECT_FILE (run `just walletconnect`)"]
async fn the_real_walletconnect_file_starts_the_engine_and_is_served_as_read() {
    let real = std::env::var(REAL_FILE_VAR).expect("HONIST_TEST_WALLETCONNECT_FILE names the file");
    let bytes = std::fs::read(&real).expect("read the real file");
    let folder = Folder::new();
    let path = folder.file("index.umd.js", &bytes);
    let mut deployment = ready().await;
    deployment.set(FILE, &path);
    deployment.set(PROJECT_ID, A_PROJECT_ID);
    let (engine, address) = deployment.start().await;
    std::fs::remove_file(&path).expect("remove the copy");
    for served in SERVED {
        let response = reqwest::get(format!("http://{address}{served}"))
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 200, "{served}");
        assert_eq!(
            response.bytes().await.expect("body").as_ref(),
            bytes.as_slice(),
            "{served}"
        );
    }
    drop(engine);
}

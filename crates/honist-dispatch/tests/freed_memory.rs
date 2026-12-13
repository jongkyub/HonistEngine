//! The `WebhookSecretKey` and an opened webhook secret leave no copy of their bytes in memory the
//! program has freed. This test binary's global allocator looks through each block the program
//! frees while a test has armed it, for the 32 bytes that test names.

// The global allocator below wraps the system's, which only unsafe code can do. The crate's
// library forbids unsafe code on its own.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use honist_db::AppId;
use honist_dispatch::{KEY_LEN, WebhookSecretKey, new_webhook_secret, open_webhook_secret};
use uuid::Uuid;

/// What Standard Webhooks puts in front of a secret's base64.
const SECRET_PREFIX: &str = "whsec_";
/// The length of the key and of a webhook secret, and so of what the allocator looks for.
const NEEDLE_LEN: usize = 32;

/// Looks through each freed block for `NEEDLE` while `ARMED` is set, and counts the blocks that
/// hold it in `FOUND`. It allocates nothing of its own.
struct Scanning;

#[global_allocator]
static ALLOCATOR: Scanning = Scanning;

static ARMED: AtomicBool = AtomicBool::new(false);
static NEEDLE: [AtomicU8; NEEDLE_LEN] = [const { AtomicU8::new(0) }; NEEDLE_LEN];
static FOUND: AtomicUsize = AtomicUsize::new(0);
/// The tests run on threads of one process, and only one of them arms the allocator at a time.
/// A test that failed leaves it poisoned, and the next test takes it all the same.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

// SAFETY: every call goes to `System` with the caller's pointer and layout unchanged.
unsafe impl GlobalAlloc for Scanning {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires of it.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ARMED.load(Ordering::SeqCst) {
            // SAFETY: `ptr` points to a live block of `layout.size()` bytes until the call below
            // frees it.
            let block = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
            if holds_needle(block) {
                FOUND.fetch_add(1, Ordering::SeqCst);
            }
        }
        // SAFETY: the caller's block, which `alloc` took from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn holds_needle(block: &[u8]) -> bool {
    block.windows(NEEDLE_LEN).any(|window| {
        window
            .iter()
            .zip(&NEEDLE)
            .all(|(byte, needle)| *byte == needle.load(Ordering::SeqCst))
    })
}

/// From here on, the allocator counts each freed block that holds `needle`.
fn arm(needle: &[u8; NEEDLE_LEN]) {
    for (slot, byte) in NEEDLE.iter().zip(needle) {
        slot.store(*byte, Ordering::SeqCst);
    }
    FOUND.store(0, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
}

/// Stops the count and returns how many freed blocks held the needle.
fn disarm() -> usize {
    ARMED.store(false, Ordering::SeqCst);
    FOUND.load(Ordering::SeqCst)
}

fn random_bytes() -> [u8; NEEDLE_LEN] {
    let mut bytes = [0; NEEDLE_LEN];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes
}

#[test]
fn a_dropped_key_leaves_its_bytes_in_no_freed_block() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let bytes: [u8; KEY_LEN] = random_bytes();
    let app = AppId::from_uuid(Uuid::new_v4());

    arm(&bytes);
    let key = Box::new(WebhookSecretKey::from_bytes(bytes));
    let _made = new_webhook_secret(black_box(&key), app).expect("a secret under the key");
    drop(key);
    let found = disarm();

    assert_eq!(found, 0, "a freed block held the key's bytes");
}

#[test]
fn an_opened_secret_leaves_its_bytes_in_no_freed_block() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let key = WebhookSecretKey::from_bytes(random_bytes());
    let app = AppId::from_uuid(Uuid::new_v4());
    let (secret, sealed) = new_webhook_secret(&key, app).expect("a secret");
    let mut needle = [0; NEEDLE_LEN];
    needle.copy_from_slice(
        &STANDARD
            .decode(
                secret
                    .reveal()
                    .strip_prefix(SECRET_PREFIX)
                    .expect("the whsec_ prefix"),
            )
            .expect("base64"),
    );
    drop(secret);

    arm(&needle);
    let opened = open_webhook_secret(&key, app, &sealed).expect("the secret opens");
    drop(black_box(opened));
    let found = disarm();

    assert_eq!(found, 0, "a freed block held the opened secret's bytes");
}

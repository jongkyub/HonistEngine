// `sqlx::migrate!` reads migrations/ at compile time, but the compiler reruns it only when a Rust
// source file changes. This tells Cargo to rebuild when a file in migrations/ is added or changed
// (the build script that sqlx's `migrate!` documentation gives).
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}

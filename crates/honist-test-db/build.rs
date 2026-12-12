// `sqlx::migrate!` reads honist-db's migrations/ at compile time, but the compiler reruns it only
// when a Rust source file of this crate changes. This tells Cargo to rebuild when a file in that
// folder is added or changed, as honist-db's own build script does.
fn main() {
    println!("cargo:rerun-if-changed=../honist-db/migrations");
}

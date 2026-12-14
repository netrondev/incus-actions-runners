//! Rebuilds the binary when the built front end changes.
fn main() {
    println!("cargo:rerun-if-changed=web/dist");
}

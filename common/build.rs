//! Makes the fingerprint of the helper's code.
use std::{
    fs,
    path::{Path, PathBuf},
};

fn files(path: &Path, all: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).expect("a folder").flatten() {
            files(&entry.path(), all);
        }
    } else {
        all.push(path.to_owned());
    }
}

fn main() {
    let mut all = Vec::new();
    for part in [
        "src",
        "../helper/src",
        "../helper/host",
        "../helper/Cargo.toml",
        "../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={part}");
        files(Path::new(part), &mut all);
    }
    all.sort();
    // FNV-1a: to tell builds apart, not to keep anyone out.
    let mut sum = 0xcbf2_9ce4_8422_2325_u64;
    for file in all {
        let name = file.display().to_string().into_bytes();
        for byte in name.into_iter().chain(fs::read(&file).expect("a file")) {
            sum = (sum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    println!("cargo:rustc-env=CODE={:08x}", sum >> 32);
}

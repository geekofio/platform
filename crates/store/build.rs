fn main() {
    // `migrate!` embeds the files, and a new one does not rebuild the crate by itself.
    println!("cargo:rerun-if-changed=migrations");
}

fn main() {
    // `sqlx::migrate!` embeds the directory; without this a new file alone does not trigger a rebuild.
    println!("cargo:rerun-if-changed=migrations");
}

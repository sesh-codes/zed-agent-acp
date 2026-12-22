/// Zed's own version, for its settings migrations and `agentInfo`.
fn main() {
    let manifest = std::fs::read_to_string("../zed/Cargo.toml").expect("crates/zed/Cargo.toml");
    let version = manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .expect("a version in crates/zed/Cargo.toml")
        .trim()
        .trim_matches('"');
    println!("cargo:rerun-if-changed=../zed/Cargo.toml");
    println!("cargo:rustc-env=ZED_PKG_VERSION={version}");
}

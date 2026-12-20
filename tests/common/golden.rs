//! Golden compare and bless for lib and integration tests

use std::path::{Path, PathBuf};

/// Compare with golden file, bless env var writes it
pub fn golden(path: &str, actual: &str) {
    let file = golden_path(path);
    if std::env::var_os("OPI_BLESS").is_some() {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, actual).unwrap();
        return;
    }
    let expected = golden_text(path).replace("\r\n", "\n");
    assert_eq!(
        expected,
        actual,
        "{} is stale: run with OPI_BLESS=1",
        file.display()
    );
}

/// Golden file text as read, panics naming the file
pub fn golden_text(path: &str) -> String {
    let file = golden_path(path);
    std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

/// The opi-cli crate folder
pub fn crate_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn golden_path(path: &str) -> PathBuf {
    crate_root().join(path)
}

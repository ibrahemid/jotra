//! The two copies of the Mermaid runtime, and the check that they are one
//! file.
//!
//! One is vendored in the source tree, one is in the frontend build, where
//! Inline draws with it. The preview serves one or the other, by the kind of
//! build ([`super::mermaid_runtime`]). `build.rs` compiles this file too, so
//! it uses nothing but `std`.

use std::fmt;
use std::path::{Path, PathBuf};

/// The vendored runtime, from the crate's folder.
pub const VENDORED: &str = "assets/mermaid/mermaid.min.js";

/// The frontend build a release build embeds, from the crate's folder
/// (`build.frontendDist` in `tauri.conf.json`).
pub const FRONTEND: &str = "../dist";

/// The runtime in that build, as the app's assets name it. `vite.config.ts`
/// gives the file this name.
pub const BUNDLED: &str = "/assets/mermaid.min.js";

/// Why one copy cannot stand in for the other.
#[derive(Debug)]
pub enum MermaidCopyError {
    /// A copy is missing or cannot be read.
    Unreadable {
        /// Where the copy should be.
        path: PathBuf,
        /// What reading it answered.
        error: std::io::Error,
    },
    /// The copies hold different bytes.
    Differ {
        /// The vendored copy.
        vendored: PathBuf,
        /// The frontend's copy.
        bundled: PathBuf,
    },
}

impl fmt::Display for MermaidCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, error } => {
                write!(f, "no Mermaid runtime at {}: {error}", path.display())
            }
            Self::Differ { vendored, bundled } => write!(
                f,
                "the Mermaid runtime at {} is not the one at {}",
                bundled.display(),
                vendored.display()
            ),
        }
    }
}

impl std::error::Error for MermaidCopyError {}

/// Checks that `bundled` holds the bytes `vendored` holds.
pub fn check(vendored: &Path, bundled: &Path) -> Result<(), MermaidCopyError> {
    let read = |path: &Path| {
        std::fs::read(path).map_err(|error| MermaidCopyError::Unreadable {
            path: path.to_path_buf(),
            error,
        })
    };
    if read(vendored)? == read(bundled)? {
        return Ok(());
    }
    Err(MermaidCopyError::Differ {
        vendored: vendored.to_path_buf(),
        bundled: bundled.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_RS: &str = include_str!("../../build.rs");
    const TAURI_CONF: &str = include_str!("../../tauri.conf.json");
    const VITE_CONFIG: &str = include_str!("../../../vite.config.ts");

    /// A folder with a vendored runtime, and the place the frontend's goes.
    fn vendored() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let vendored = dir.path().join("vendored.js");
        std::fs::write(&vendored, "window.mermaid = {};").unwrap();
        let bundled = dir.path().join("mermaid.min.js");
        (dir, vendored, bundled)
    }

    #[test]
    fn a_frontend_holding_the_vendored_runtime_passes() {
        let (_dir, vendored, bundled) = vendored();
        std::fs::copy(&vendored, &bundled).unwrap();
        check(&vendored, &bundled).expect("the same file twice");
    }

    #[test]
    fn a_frontend_without_the_runtime_fails_naming_the_missing_file() {
        let (_dir, vendored, bundled) = vendored();
        let error = check(&vendored, &bundled).expect_err("no copy");
        assert!(
            matches!(&error, MermaidCopyError::Unreadable { path, .. } if *path == bundled),
            "{error:?}"
        );
        assert!(
            error.to_string().contains(&bundled.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn a_frontend_holding_another_runtime_fails() {
        let (_dir, vendored, bundled) = vendored();
        std::fs::write(&bundled, "window.mermaid = { older: true };").unwrap();
        let error = check(&vendored, &bundled).expect_err("two different files");
        assert!(
            matches!(error, MermaidCopyError::Differ { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn the_runtime_is_looked_for_where_the_frontend_build_leaves_it() {
        let named = format!("\"{}\"", BUNDLED.trim_start_matches('/'));
        assert!(
            VITE_CONFIG.contains(&named),
            "vite.config.ts does not name {named}"
        );
        let conf: serde_json::Value = serde_json::from_str(TAURI_CONF).unwrap();
        assert_eq!(conf["build"]["frontendDist"], FRONTEND);
    }

    #[test]
    fn a_release_build_runs_the_check() {
        let source: String = BUILD_RS.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(source.contains("fnmain(){check_sidecar_version();check_mermaid_copies();"));
        assert!(source.contains("iftauri_build::is_dev(){return;}"));
        assert!(source.contains("mermaid_copies::check(&vendored,&bundled)"));
    }
}

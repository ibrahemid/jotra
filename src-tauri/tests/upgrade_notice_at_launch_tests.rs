//! The upgrade notice at a launch that cannot use the folder its files are in.

use std::path::Path;

use jotra_storage::database::connection::open_database;
use jotra_storage::notes_migration::MigrationReport;
use jotra_storage::schema_meta::{self, KEY_NOTES_MIGRATION_REPORT};
use jotra_tauri_lib::commands::notes::{migrated_files_to_show, use_notes_folder_at};
use jotra_tauri_lib::security::canonicalize_root;
use jotra_tauri_lib::state::AppState;
use tempfile::TempDir;

/// Every launch in this process is this test's: `AppState::initialize` reads
/// the folders from the environment.
fn launch(data: &Path) -> AppState {
    std::env::remove_var("JOTRA_NOTES_DIR");
    std::env::set_var("JOTRA_DATA_DIR", data);
    AppState::initialize().expect("app state")
}

#[test]
fn a_launch_that_falls_back_names_the_folder_that_is_away() {
    let dir = TempDir::new().expect("temp dir");
    let base = canonicalize_root(dir.path()).expect("canonical");
    let (data, disk) = (base.join("data"), base.join("disk"));
    let vault = disk.join("Vault");
    std::fs::create_dir_all(&data).expect("data folder");
    std::fs::create_dir_all(&vault).expect("mount");
    std::fs::write(
        data.join("config.toml"),
        format!("[notes]\nroot = '{}'\n", vault.display()),
    )
    .expect("settings");
    drop(launch(&data));
    let report = MigrationReport {
        migrated: 1,
        ..MigrationReport::default()
    };
    schema_meta::set(
        &open_database(&data.join("jotra.db")).expect("open db"),
        KEY_NOTES_MIGRATION_REPORT,
        &serde_json::to_string(&report).expect("serialize"),
    )
    .expect("store the report");

    // A file where the disk is mounted: the folder on it cannot be made.
    std::fs::remove_dir_all(&disk).expect("unmount");
    std::fs::write(&disk, "not mounted").expect("seed");
    let state = launch(&data);
    assert!(state.notes_root_fallback().is_some());
    assert_eq!(migrated_files_to_show(&state, false), Ok(vault.clone()));

    std::fs::remove_file(&disk).expect("mount");
    std::fs::create_dir_all(&vault).expect("the folder is back");
    use_notes_folder_at(&state, &vault).expect("use");
    assert_eq!(migrated_files_to_show(&state, false), Ok(vault));
}

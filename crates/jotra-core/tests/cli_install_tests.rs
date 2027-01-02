use std::path::{Path, PathBuf};

use jotra_core::bundle_rename::BUNDLE_IDENTIFIER;
use jotra_core::cli_install::{
    app_bundle_of_command, carries_cli_signature, client_command, install_target,
    is_in_appimage_mount, is_jotra_command_target, is_translocated, legacy_command_path,
    may_replace, ClientCommandFacts, InstallFacts, InstallTarget, InstalledEntry, CLI_SIGNATURE,
    PACKAGE_COMMAND, SYSTEM_LINK,
};

fn facts(windows: bool, in_appimage: bool, home: Option<&Path>) -> InstallFacts<'_> {
    InstallFacts {
        windows,
        in_appimage,
        linux_package: false,
        home,
    }
}

#[test]
fn macos_and_linux_outside_a_package_link_into_usr_local_bin() {
    assert_eq!(
        install_target(facts(false, false, Some(Path::new("/home/a")))),
        Some(InstallTarget::Link(PathBuf::from(SYSTEM_LINK)))
    );
}

#[test]
fn an_appimage_copies_into_the_users_own_bin_folder() {
    assert_eq!(
        install_target(facts(false, true, Some(Path::new("/home/a")))),
        Some(InstallTarget::Copy(PathBuf::from(
            "/home/a/.local/bin/jotra"
        )))
    );
    assert_eq!(install_target(facts(false, true, None)), None);
}

#[test]
fn a_linux_package_leaves_the_command_where_the_package_put_it() {
    for in_appimage in [false, true] {
        let packaged = InstallFacts {
            linux_package: true,
            ..facts(false, in_appimage, Some(Path::new("/home/a")))
        };
        let target = install_target(packaged).expect("a target");
        assert_eq!(
            target,
            InstallTarget::Package(PathBuf::from("/usr/bin/jotra"))
        );
        assert_eq!(legacy_command_path(&target), None);
    }
}

#[test]
fn windows_leaves_the_path_to_the_installer() {
    assert_eq!(
        install_target(facts(true, false, Some(Path::new("C:/Users/a")))),
        Some(InstallTarget::ByInstaller)
    );
}

#[test]
fn a_translocated_app_is_recognised_by_its_folder() {
    assert!(is_translocated(Path::new(
        "/private/var/folders/x/T/AppTranslocation/1A2B/d/Jotra.app/Contents/MacOS/jotra-tauri"
    )));
    assert!(!is_translocated(Path::new(
        "/Applications/Jotra.app/Contents/MacOS/jotra-tauri"
    )));
    assert!(!is_translocated(Path::new(
        "/Users/a/AppTranslocationNotes/jotra"
    )));
}

#[test]
fn an_appimage_mount_is_recognised_by_its_folder() {
    assert!(is_in_appimage_mount(Path::new(
        "/tmp/.mount_JotraAbC123/usr/bin/jotra"
    )));
    assert!(!is_in_appimage_mount(Path::new("/usr/bin/jotra")));
}

#[test]
fn a_link_into_an_app_bundle_is_writs_own() {
    assert!(is_jotra_command_target(
        Path::new("/Applications/Jotra.app/Contents/MacOS/jotra"),
        false
    ));
    // A bundle that was deleted or renamed since still names the command.
    assert!(is_jotra_command_target(
        Path::new("/Users/a/Downloads/Jotra 2.app/Contents/MacOS/jotra"),
        false
    ));
    assert!(is_jotra_command_target(
        Path::new("/tmp/.mount_JotraAbC/usr/bin/jotra"),
        false
    ));
    assert!(is_jotra_command_target(Path::new("/usr/bin/jotra"), true));
}

#[test]
fn a_link_anywhere_else_belongs_to_something_else() {
    assert!(!is_jotra_command_target(
        Path::new("/opt/homebrew/bin/jotra"),
        false
    ));
    assert!(!is_jotra_command_target(
        Path::new("/Applications/Other.app/Contents/MacOS/other"),
        false
    ));
    assert!(!is_jotra_command_target(
        Path::new("/Applications/Jotra.app/Contents/Resources/jotra"),
        false
    ));
    assert!(!is_jotra_command_target(Path::new("/usr/bin/writer"), true));
}

#[test]
fn only_writs_own_entry_or_nothing_may_be_replaced() {
    assert!(may_replace(&InstalledEntry::Absent));
    assert!(may_replace(&InstalledEntry::Link {
        target: PathBuf::from("/Applications/Jotra.app/Contents/MacOS/jotra"),
        beside_app: false,
        bundle_identifier: None,
    }));
    assert!(!may_replace(&InstalledEntry::Link {
        target: PathBuf::from("/opt/tools/jotra"),
        beside_app: false,
        bundle_identifier: None,
    }));
    assert!(may_replace(&InstalledEntry::File {
        is_jotra_command: true
    }));
    assert!(!may_replace(&InstalledEntry::File {
        is_jotra_command: false
    }));
    assert!(!may_replace(&InstalledEntry::Other));
}

#[test]
fn a_link_into_another_apps_bundle_is_left_alone() {
    let link = |bundle_identifier: Option<&str>| InstalledEntry::Link {
        target: PathBuf::from("/Applications/Other.app/Contents/MacOS/jotra"),
        beside_app: false,
        bundle_identifier: bundle_identifier.map(str::to_owned),
    };
    assert!(!may_replace(&link(Some("com.example.other"))));
    assert!(may_replace(&link(Some(BUNDLE_IDENTIFIER))));
    assert!(
        may_replace(&link(None)),
        "a link into a bundle since deleted is still Jotra's"
    );
    assert_eq!(
        app_bundle_of_command(Path::new("/Applications/Other.app/Contents/MacOS/jotra")),
        Some(Path::new("/Applications/Other.app"))
    );
    assert_eq!(app_bundle_of_command(Path::new("/usr/bin/jotra")), None);
}

#[test]
fn the_signature_is_found_anywhere_in_a_binary() {
    let mut bytes = vec![0x7f, b'E', b'L', b'F', 0, 0];
    bytes.extend_from_slice(CLI_SIGNATURE);
    bytes.extend_from_slice(&[0; 16]);
    assert!(carries_cli_signature(&bytes));
    assert!(!carries_cli_signature(
        b"#!/bin/sh\nexec other-jotra \"$@\"\n"
    ));
    assert!(!carries_cli_signature(b""));
}

#[test]
fn an_appimage_hands_clients_the_copy_it_installs() {
    let target = InstallTarget::Copy(PathBuf::from("/home/a/.local/bin/jotra"));
    let bundled = Path::new("/tmp/.mount_JotraX/usr/bin/jotra");
    let before = client_command(ClientCommandFacts {
        exe: Some(Path::new("/tmp/.mount_JotraX/usr/bin/jotra-tauri")),
        bundled: Some(bundled),
        target: Some(&target),
        installed: false,
    });
    assert_eq!(before.path, PathBuf::from("/home/a/.local/bin/jotra"));
    assert!(before.needs_install);
    assert!(!before.needs_move);

    let after = client_command(ClientCommandFacts {
        exe: None,
        bundled: Some(bundled),
        target: Some(&target),
        installed: true,
    });
    assert!(!after.needs_install);
}

#[test]
fn an_installed_app_hands_clients_its_bundled_command() {
    let target = InstallTarget::Link(PathBuf::from(SYSTEM_LINK));
    let command = client_command(ClientCommandFacts {
        exe: Some(Path::new(
            "/Applications/Jotra.app/Contents/MacOS/jotra-tauri",
        )),
        bundled: Some(Path::new("/Applications/Jotra.app/Contents/MacOS/jotra")),
        target: Some(&target),
        installed: false,
    });
    assert_eq!(
        command.path,
        PathBuf::from("/Applications/Jotra.app/Contents/MacOS/jotra")
    );
    assert!(!command.needs_install);
    assert!(!command.needs_move);
}

#[test]
fn a_linux_package_hands_clients_the_command_it_put_on_the_path() {
    let target = InstallTarget::Package(PathBuf::from(PACKAGE_COMMAND));
    let unpacked = Path::new("/opt/jotra/usr/bin/jotra");
    let handed = |installed: bool| {
        client_command(ClientCommandFacts {
            exe: Some(Path::new("/opt/jotra/usr/bin/jotra-tauri")),
            bundled: Some(unpacked),
            target: Some(&target),
            installed,
        })
    };

    let command = handed(true);
    assert_eq!(command.path, PathBuf::from("/usr/bin/jotra"));
    assert!(!command.needs_install);
    assert!(!command.needs_move);
    assert_eq!(
        handed(false).path,
        unpacked,
        "a package unpacked somewhere else has no command in /usr/bin"
    );
}

#[test]
fn a_translocated_app_asks_to_be_moved_first() {
    let target = InstallTarget::Link(PathBuf::from(SYSTEM_LINK));
    let command = client_command(ClientCommandFacts {
        exe: Some(Path::new(
            "/private/var/folders/x/T/AppTranslocation/1A/d/Jotra.app/Contents/MacOS/jotra-tauri",
        )),
        bundled: Some(Path::new(
            "/private/var/folders/x/T/AppTranslocation/1A/d/Jotra.app/Contents/MacOS/jotra",
        )),
        target: Some(&target),
        installed: false,
    });
    assert!(command.needs_move);
}

#[test]
fn a_build_with_nothing_bundled_names_the_install_target() {
    let link = InstallTarget::Link(PathBuf::from(SYSTEM_LINK));
    let unix = client_command(ClientCommandFacts {
        exe: None,
        bundled: None,
        target: Some(&link),
        installed: false,
    });
    assert_eq!(unix.path, PathBuf::from(SYSTEM_LINK));

    let windows = client_command(ClientCommandFacts {
        exe: None,
        bundled: None,
        target: Some(&InstallTarget::ByInstaller),
        installed: false,
    });
    assert_eq!(windows.path, PathBuf::from("jotra.exe"));
}

//! A program file a test writes and then runs.
//!
//! On Linux, exec fails with ETXTBSY while any process holds the file open for
//! writing, and a process another test thread forks keeps every descriptor of
//! this test binary until its own exec. The text is written by a `/bin/sh`
//! child instead, so this process never holds the file open, and that child
//! has exited, with its descriptors closed, before the mode is set by path.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `text` to `path` and gives it mode 755.
pub fn write_executable(path: &Path, text: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
        .arg(path)
        .arg(text)
        .stdin(Stdio::null())
        .status()
        .expect("start /bin/sh to write the program");
    assert!(
        status.success(),
        "writing {} ended with {status}",
        path.display()
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make the program executable");
}

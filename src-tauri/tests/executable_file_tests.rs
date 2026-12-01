//! A program a test writes runs at once, while other threads of the same test
//! binary keep starting processes of their own.

#![cfg(unix)]

#[path = "support/executable.rs"]
mod executable;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

const WRITERS: usize = 4;
// macOS checks each new program before its first run, so off Linux, where the race is, fewer are made.
const RUNS_PER_WRITER: usize = if cfg!(target_os = "linux") { 50 } else { 5 };
const SPAWNERS: usize = 2;

/// Writes and runs `RUNS_PER_WRITER` programs in `folder`, and names each run
/// that did not exit 0.
fn write_and_run(folder: PathBuf, writer: usize) -> Vec<String> {
    let mut failures = Vec::new();
    for run in 0..RUNS_PER_WRITER {
        let path = folder.join(format!("program-{writer}-{run}"));
        executable::write_executable(&path, "#!/bin/sh\nexit 0\n");
        match Command::new(&path).stdin(Stdio::null()).status() {
            Ok(status) if status.success() => {}
            Ok(status) => failures.push(format!("{}: {status}", path.display())),
            Err(error) => failures.push(format!("{}: {error}", path.display())),
        }
    }
    failures
}

#[test]
fn a_program_written_while_other_threads_start_processes_runs_every_time() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let done = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..SPAWNERS)
        .map(|_| {
            let done = Arc::clone(&done);
            thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    Command::new("/bin/sh")
                        .args(["-c", "exit 0"])
                        .stdin(Stdio::null())
                        .status()
                        .expect("an unrelated process");
                }
            })
        })
        .collect();
    let writers: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let folder = dir.path().to_path_buf();
            thread::spawn(move || write_and_run(folder, writer))
        })
        .collect();

    let written: Vec<_> = writers.into_iter().map(thread::JoinHandle::join).collect();
    done.store(true, Ordering::Relaxed);
    for spawner in spawners {
        spawner.join().expect("an unrelated spawner");
    }

    let failures: Vec<String> = written
        .into_iter()
        .flat_map(|failures| failures.expect("a writer"))
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} runs failed, first: {:?}",
        failures.len(),
        WRITERS * RUNS_PER_WRITER,
        failures.first()
    );
}

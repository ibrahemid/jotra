//! What more than one test of the command gives it.

use std::process::Stdio;

/// A stream that refuses everything written to it.
///
/// Shut, not left with nobody to read it: a program another test starts in the
/// same moment can hold a copy of the end that reads.
#[cfg(unix)]
pub fn shut_stream() -> Stdio {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (stream, _other) = UnixStream::pair().expect("a pair");
    stream.shutdown(std::net::Shutdown::Write).expect("shut");
    OwnedFd::from(stream).into()
}

/// A stream that refuses everything written to it.
#[cfg(windows)]
pub fn shut_stream() -> Stdio {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    writer.into()
}

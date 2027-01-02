//! What the command writes to stdout and stderr.
//!
//! `print!` and `eprintln!` panic when the stream cannot be written, and a text
//! with no line break at its end stays in `print!`'s buffer until the process
//! ends, where a failed write is reported to nobody.

use std::io::{self, Write};

/// Writes `text` to stdout, to its last byte.
///
/// # Errors
///
/// Whatever kept any part of it from being written.
pub fn write_stdout(text: &str) -> io::Result<()> {
    write_whole(&mut io::stdout().lock(), text)
}

/// Writes `text` to stderr, to its last byte. One that cannot be written is left
/// out: what the command says about its work never ends the work.
pub fn write_stderr(text: &str) {
    let _ = write_whole(&mut io::stderr().lock(), text);
}

/// What the system says of `error`, without the error's number.
pub fn system_words(error: &io::Error) -> String {
    let said = error.to_string();
    match said.rsplit_once(" (os error ") {
        Some((words, _)) => words.to_string(),
        None => said,
    }
}

fn write_whole(stream: &mut impl Write, text: &str) -> io::Result<()> {
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        match once_it_has_room(|| stream.write(rest))? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            written => rest = &rest[written..],
        }
    }
    once_it_has_room(|| stream.flush())
}

/// Runs `write` until there is room for it. The program that started this one
/// can leave it a stream that does not block, which refuses a write where
/// another would wait for its reader.
fn once_it_has_room<T>(mut write: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match write() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(crate::NONBLOCKING_RETRY);
            }
            done => return done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXTS: [&str; 3] = ["one line", "one\ntwo\n", "one\ntwo"];

    /// A disk with no room left.
    struct Full;

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A pipe that will not block, with a reader that takes three bytes at a
    /// time: every other write finds it full.
    #[derive(Default)]
    struct Slow {
        read: Vec<u8>,
        is_full: bool,
    }

    impl Write for Slow {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.is_full = !self.is_full;
            if self.is_full {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let count = bytes.len().min(3);
            self.read.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // Each goes through the buffer stdout has.

    #[test]
    fn a_text_that_was_not_written_is_reported_with_or_without_a_last_line_break() {
        for text in TEXTS {
            let error = write_whole(&mut io::LineWriter::new(Full), text).expect_err(text);
            assert_eq!(error.kind(), io::ErrorKind::StorageFull, "{text:?}");
        }
    }

    #[test]
    fn a_stream_that_refuses_to_wait_gets_every_byte_once() {
        for text in TEXTS {
            let mut stream = io::LineWriter::new(Slow::default());
            write_whole(&mut stream, text).expect(text);
            assert_eq!(stream.get_ref().read, text.as_bytes(), "{text:?}");
        }
    }

    #[test]
    fn the_system_s_words_come_without_the_number() {
        let missing = std::fs::metadata("/no/such/file").expect_err("nothing is there");
        let words = system_words(&missing);
        assert!(missing.to_string().starts_with(&words), "{words}");
        assert!(!words.is_empty() && !words.contains("os error"), "{words}");

        let plain = io::Error::other("nobody is listening");
        assert_eq!(system_words(&plain), "nobody is listening");
    }
}

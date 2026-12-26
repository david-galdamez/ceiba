//! Positional file I/O: reads and writes at an offset, on every platform
//! (ADR 0021).
//!
//! Only the primitive call differs per platform. The loop that handles short
//! counts is shared, so all platforms report the same errors.
//!
//! On Windows the primitives (`seek_read`, `seek_write`) move the file cursor;
//! the unix calls do not. That is harmless here: nothing in `src/` reads a
//! database or WAL file through the cursor.

use std::{
    fs::File,
    io::{Error, ErrorKind, Result},
};

/// Fills `buf` with the bytes of `file` that start at `offset`.
///
/// Short reads are continued and `Interrupted` is retried. On error the
/// content of `buf` is unspecified. On Windows the file cursor moves (see the
/// module docs).
///
/// # Errors
///
/// [`ErrorKind::UnexpectedEof`] if the file ends before `buf` is full. An
/// error if the offset overflows or the system reports more bytes than asked.
/// Any other error of the system call, unchanged.
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    read_loop(|chunk, at| read_at(file, chunk, at), buf, offset)
}

/// Writes all of `buf` into `file`, starting at `offset`.
///
/// Short writes are continued and `Interrupted` is retried. On error part of
/// `buf` may have been written. On Windows the file cursor moves (see the
/// module docs).
///
/// # Errors
///
/// [`ErrorKind::WriteZero`] if a write makes no progress. An error if the
/// offset overflows or the system reports more bytes than asked. Any other
/// error of the system call, unchanged.
pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> Result<()> {
    write_loop(|chunk, at| write_at(file, chunk, at), buf, offset)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// The loop of [`read_exact_at`] over any positional read primitive.
fn read_loop(
    mut read: impl FnMut(&mut [u8], u64) -> Result<usize>,
    mut buf: &mut [u8],
    mut offset: u64,
) -> Result<()> {
    while !buf.is_empty() {
        match read(buf, offset) {
            Ok(0) => {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = std::mem::take(&mut buf)
                    .get_mut(n..)
                    .ok_or_else(too_many_bytes)?;
                offset = advance(offset, n)?;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The loop of [`write_all_at`] over any positional write primitive.
fn write_loop(
    mut write: impl FnMut(&[u8], u64) -> Result<usize>,
    mut buf: &[u8],
    mut offset: u64,
) -> Result<()> {
    while !buf.is_empty() {
        match write(buf, offset) {
            Ok(0) => {
                return Err(Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                buf = buf.get(n..).ok_or_else(too_many_bytes)?;
                offset = advance(offset, n)?;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `offset + n`, or an error if it does not fit in a `u64`.
fn advance(offset: u64, n: usize) -> Result<u64> {
    u64::try_from(n)
        .ok()
        .and_then(|n| offset.checked_add(n))
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "file offset overflow"))
}

fn too_many_bytes() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "I/O call reported more bytes than requested",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};

    const DATA: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    fn kind_of(result: std::io::Result<()>) -> Option<ErrorKind> {
        result.err().map(|e| e.kind())
    }

    /// Copies at most `max` bytes of `DATA` from `at` into `chunk`.
    fn short_read(chunk: &mut [u8], at: u64, max: usize) -> std::io::Result<usize> {
        let from = usize::try_from(at).map_err(Error::other)?;
        let src = DATA.get(from..).unwrap_or_default();
        let mut n = 0;
        for (to, byte) in chunk.iter_mut().zip(src).take(max) {
            *to = *byte;
            n = usize::saturating_add(n, 1);
        }
        Ok(n)
    }

    #[test]
    fn read_continues_after_short_counts() -> Result<()> {
        let mut buf = [0u8; 7];
        let mut offsets = Vec::new();
        read_loop(
            |chunk, at| {
                offsets.push(at);
                short_read(chunk, at, 3)
            },
            &mut buf,
            1,
        )?;
        ensure!(buf == [2, 3, 4, 5, 6, 7, 8]);
        ensure!(offsets == [1, 4, 7]);
        Ok(())
    }

    #[test]
    fn write_continues_after_short_counts() -> Result<()> {
        let mut calls = Vec::new();
        write_loop(
            |chunk, at| {
                let part: Vec<u8> = chunk.iter().copied().take(3).collect();
                let n = part.len();
                calls.push((at, part));
                Ok(n)
            },
            &DATA,
            10,
        )?;
        ensure!(calls == [(10, vec![1, 2, 3]), (13, vec![4, 5, 6]), (16, vec![7, 8])]);
        Ok(())
    }

    #[test]
    fn interrupted_is_retried_at_the_same_offset() -> Result<()> {
        let mut buf = [0u8; 4];
        let mut offsets = Vec::new();
        read_loop(
            |chunk, at| {
                offsets.push(at);
                if offsets.len() == 1 {
                    return Err(ErrorKind::Interrupted.into());
                }
                short_read(chunk, at, 4)
            },
            &mut buf,
            2,
        )?;
        ensure!(buf == [3, 4, 5, 6]);
        ensure!(offsets == [2, 2]);

        offsets.clear();
        write_loop(
            |chunk, at| {
                offsets.push(at);
                if offsets.len() == 1 {
                    return Err(ErrorKind::Interrupted.into());
                }
                Ok(chunk.len())
            },
            &DATA,
            2,
        )?;
        ensure!(offsets == [2, 2]);
        Ok(())
    }

    #[test]
    fn zero_bytes_with_buffer_left_is_an_error() {
        let mut buf = [0u8; 4];
        assert_eq!(
            kind_of(read_loop(|_, _| Ok(0), &mut buf, 0)),
            Some(ErrorKind::UnexpectedEof)
        );
        assert_eq!(
            kind_of(write_loop(|_, _| Ok(0), &DATA, 0)),
            Some(ErrorKind::WriteZero)
        );
    }

    #[test]
    fn offset_overflow_is_an_error() {
        let mut buf = [0u8; 4];
        assert_eq!(
            kind_of(read_loop(|_, _| Ok(2), &mut buf, u64::MAX - 1)),
            Some(ErrorKind::InvalidInput)
        );
        assert_eq!(
            kind_of(write_loop(|_, _| Ok(2), &DATA, u64::MAX - 1)),
            Some(ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn too_many_bytes_is_an_error() {
        let mut buf = [0u8; 4];
        assert_eq!(
            kind_of(read_loop(
                |chunk, _| Ok(chunk.len().saturating_add(1)),
                &mut buf,
                0
            )),
            Some(ErrorKind::InvalidData)
        );
        assert_eq!(
            kind_of(write_loop(
                |chunk, _| Ok(chunk.len().saturating_add(1)),
                &DATA,
                0
            )),
            Some(ErrorKind::InvalidData)
        );
    }

    #[test]
    fn empty_buffer_makes_no_call() -> Result<()> {
        let mut calls = 0;
        read_loop(
            |_, _| {
                calls = u8::saturating_add(calls, 1);
                Ok(0)
            },
            &mut [],
            u64::MAX,
        )?;
        write_loop(
            |_, _| {
                calls = u8::saturating_add(calls, 1);
                Ok(0)
            },
            &[],
            u64::MAX,
        )?;
        ensure!(calls == 0);
        Ok(())
    }

    #[test]
    fn other_errors_pass_through_unchanged() {
        fn fail() -> std::io::Result<usize> {
            Err(Error::new(
                ErrorKind::PermissionDenied,
                "from the primitive",
            ))
        }
        let mut buf = [0u8; 4];
        for result in [
            read_loop(|_, _| fail(), &mut buf, 0),
            write_loop(|_, _| fail(), &DATA, 0),
        ] {
            assert!(matches!(
                result,
                Err(e) if e.kind() == ErrorKind::PermissionDenied
                    && e.to_string() == "from the primitive"
            ));
        }
    }

    #[test]
    fn real_file_round_trip_at_an_offset() -> Result<()> {
        let file = tempfile::tempfile()?;
        write_all_at(&file, &DATA, 100)?;
        ensure!(file.metadata()?.len() == 108);
        let mut buf = [0xffu8; 10];
        read_exact_at(&file, &mut buf, 98)?;
        ensure!(buf == [0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        Ok(())
    }

    #[test]
    fn real_file_read_past_the_end_is_unexpected_eof() -> Result<()> {
        let file = tempfile::tempfile()?;
        write_all_at(&file, &DATA, 0)?;
        let mut buf = [0u8; 4];
        // Straddles the end, starts at it, and starts beyond it.
        for offset in [6, 8, 100] {
            let kind = kind_of(read_exact_at(&file, &mut buf, offset));
            ensure!(kind == Some(ErrorKind::UnexpectedEof), "offset {offset}");
        }
        Ok(())
    }
}

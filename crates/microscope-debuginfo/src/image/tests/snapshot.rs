use std::io::Write as _;

use super::super::AlignedBytes;
use super::super::backing::{FileStamp, ReadError};

fn read_snapshot(
    path: &std::path::Path,
    limit: u64,
) -> Result<(AlignedBytes, FileStamp), ReadError> {
    read_snapshot_with(path, limit, &mut |_| {})
}

fn read_snapshot_with(
    path: &std::path::Path,
    limit: u64,
    between: &mut dyn FnMut(u32),
) -> Result<(AlignedBytes, FileStamp), ReadError> {
    super::super::backing::read_snapshot(path, limit, between, AlignedBytes::zeroed)
}

use crate::test_scratch::ScratchDir;

#[test]
fn a_snapshot_is_the_whole_file() {
    let dir = ScratchDir::new("image-snapshot");

    for length in [0_u16, 1, 4095, 4096, 4097] {
        let path = dir.path().join(format!("{length}"));
        let contents = (0..length)
            .map(|at| at.to_le_bytes()[0])
            .collect::<Vec<_>>();
        std::fs::write(&path, &contents).unwrap();
        let (bytes, stamp) = read_snapshot(&path, 1 << 20).unwrap();
        assert_eq!(&*bytes, contents, "{length}");
        assert_eq!(stamp.length, u64::from(length));
    }

    assert!(matches!(
        read_snapshot(&dir.path().join("4097"), 4096),
        Err(ReadError::TooLarge { .. })
    ));
    assert!(matches!(
        read_snapshot(dir.path(), 1),
        Err(ReadError::NotAFile { .. })
    ));
}

#[test]
fn a_fifo_is_read_as_it_is_written() {
    let dir = ScratchDir::new("image-fifo");
    let path = dir.path().join("fifo");
    nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();

    for (contents, limit) in [(vec![7_u8; 5000], 1 << 20), (vec![1_u8; 65], 64)] {
        let writer = {
            let (path, contents) = (path.clone(), contents.clone());
            std::thread::spawn(move || {
                let _ = std::fs::write(path, contents);
            })
        };

        let read = read_snapshot(&path, limit);
        writer.join().unwrap();
        if contents.len() as u64 <= limit {
            let (bytes, stamp) = read.unwrap();
            assert_eq!(&*bytes, contents);
            assert_eq!(stamp.length, contents.len() as u64);
        } else {
            assert!(matches!(read, Err(ReadError::TooLarge { .. })));
        }
    }
}

#[test]
fn a_file_that_changes_is_read_again() {
    let dir = ScratchDir::new("image-changing");
    let path = dir.path().join("changing");
    std::fs::write(&path, b"first").unwrap();
    let (bytes, _) = read_snapshot_with(&path, 1 << 20, &mut |attempt| {
        if attempt == 0 {
            std::fs::write(&path, b"second, longer").unwrap();
        }
    })
    .unwrap();
    assert_eq!(&*bytes, b"second, longer");

    let error = read_snapshot_with(&path, 1 << 20, &mut |_| {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"!").unwrap();
    })
    .unwrap_err();
    assert!(
        matches!(error, ReadError::Changed { attempts: 3, .. }),
        "{error}"
    );
}

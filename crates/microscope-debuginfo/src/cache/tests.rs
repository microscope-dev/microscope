use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::image::TableKind;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("microscope-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn image(views: &[u8]) -> Image {
    let mut builder = crate::image::Builder::new(microscope_core::TargetDescription::X86_64);
    builder.bytes(TableKind::EmbeddedViews, views.to_vec());
    builder.seal(Limits::default()).unwrap()
}

fn bytes_of(lookup: Lookup) -> Vec<u8> {
    match lookup {
        Lookup::Hit { image, .. } => image.as_bytes().to_vec(),
        other => panic!("{other:?}"),
    }
}

fn files(cache: &ImageCache) -> Vec<String> {
    let mut names = std::fs::read_dir(cache.directory())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn write_entry(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .unwrap();
}

fn set_modified(path: &Path, seconds: i64) {
    let time = nix::sys::time::TimeSpec::new(seconds, 0);
    nix::sys::stat::utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &time,
        &time,
        nix::sys::stat::UtimensatFlags::FollowSymlink,
    )
    .unwrap();
}

#[test]
fn an_entry_reads_back_under_the_key_of_exactly_its_inputs() {
    let keys = [
        Key::of(&[b"ab", b"c"]),
        Key::of(&[b"a", b"bc"]),
        Key::of(&[b"abc"]),
        Key::of(&[b"c", b"ab"]),
        Key::of(&[b"ab", b"c", b""]),
        Key::of(&[]),
    ];

    for (index, key) in keys.iter().enumerate() {
        assert!(!keys[..index].contains(key), "{index}");
    }

    assert_eq!(Key::of(&[b"ab", b"c"]), keys[0]);

    let dir = ScratchDir::new("cache-read-back");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    assert!(matches!(cache.get(keys[0]), Lookup::Miss));
    let (first, second) = (image(b"first"), image(b"second"));
    cache.put(keys[0], &first).unwrap();
    cache.put(keys[1], &second).unwrap();
    assert_eq!(bytes_of(cache.get(keys[0])), first.as_bytes());
    assert_eq!(bytes_of(cache.get(keys[1])), second.as_bytes());

    cache.put(keys[0], &second).unwrap();
    assert_eq!(bytes_of(cache.get(keys[0])), second.as_bytes());
    let mut expected = [format!("{}.image", keys[0]), format!("{}.image", keys[1])];
    expected.sort();
    assert_eq!(files(&cache), expected);
    let mode = std::fs::metadata(cache.directory())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "the cache is its user's alone");
}

#[test]
fn live_images_share_validated_tables_and_replacements_leave_readers_intact() {
    let dir = ScratchDir::new("cache-live-images");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let key = Key::of(&[b"program"]);
    cache.put(key, &image(b"original")).unwrap();
    let Lookup::Hit { image: first, .. } = cache.get(key) else {
        panic!("first image");
    };
    let Lookup::Hit { image: second, .. } = cache.get(key) else {
        panic!("second image");
    };
    assert!(std::ptr::eq(first.as_ref(), second.as_ref()));

    cache.put(key, &image(b"replacement")).unwrap();
    let Lookup::Hit {
        image: replaced, ..
    } = cache.get(key)
    else {
        panic!("replacement image");
    };
    assert!(!std::ptr::eq(first.as_ref(), replaced.as_ref()));
    assert_eq!(first.as_bytes(), second.as_bytes());
    assert_ne!(first.as_bytes(), replaced.as_bytes());
    drop(replaced);
    std::fs::write(cache.path(key), b"damaged while the image is live").unwrap();
    assert!(matches!(cache.get(key), Lookup::Corrupt(_)));
    assert_eq!(first.as_bytes(), second.as_bytes());
}

#[test]
fn a_damaged_entry_is_reported_and_removed() {
    let dir = ScratchDir::new("cache-damaged");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let good = image(b"views").as_bytes().to_vec();
    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 1;
    let damaged = [
        ("flipped", flipped),
        ("truncated", good[..good.len() / 2].to_vec()),
        ("empty", Vec::new()),
        ("not an image", b"#!/bin/sh\n".repeat(20)),
    ];

    for (name, bytes) in damaged {
        let key = Key::of(&[name.as_bytes()]);
        write_entry(&cache.path(key), &bytes);
        assert!(matches!(cache.get(key), Lookup::Corrupt(_)), "{name}");
        assert!(!cache.path(key).exists(), "{name}");
        assert!(matches!(cache.get(key), Lookup::Miss), "{name}");
    }
}

#[test]
fn a_reader_removes_only_the_entry_it_found_unusable() {
    let dir = ScratchDir::new("cache-replaced");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let key = Key::of(&[b"program"]);
    write_entry(&cache.path(key), b"damaged");
    let (_, found) = crate::image::backing::read_input(&cache.path(key)).unwrap();
    let good = image(b"views");
    cache.put(key, &good).unwrap();
    cache.discard(key, &found);
    assert_eq!(bytes_of(cache.get(key)), good.as_bytes());
    let Lookup::Hit { stamp, .. } = cache.get(key) else {
        panic!("a hit")
    };

    cache.discard(key, &stamp);
    assert!(matches!(cache.get(key), Lookup::Miss));
}

#[test]
fn opening_evicts_the_entries_used_longest_ago() {
    let dir = ScratchDir::new("cache-evicts");
    let directory = dir.join("images");
    let cache = ImageCache::open(&directory, DEFAULT_CAPACITY).unwrap();
    let entry = image(b"views");
    let length = entry.as_bytes().len() as u64;
    let keys = (0..4_u8).map(|n| Key::of(&[&[n]])).collect::<Vec<_>>();

    for (age, key) in keys.iter().enumerate() {
        cache.put(*key, &entry).unwrap();
        set_modified(&cache.path(*key), 1_000 + i64::try_from(age).unwrap() * 10);
    }

    let left = directory.join(format!(".{}.1.0.tmp", keys[0]));
    std::fs::write(&left, vec![0; usize::try_from(length).unwrap()]).unwrap();
    set_modified(&left, 1_005);
    std::fs::write(directory.join("notes"), b"mine").unwrap();

    assert!(matches!(cache.get(keys[0]), Lookup::Hit { .. }));

    let cache = ImageCache::open(&directory, 2 * length).unwrap();
    let mut expected = vec![
        format!("{}.image", keys[0]),
        format!("{}.image", keys[3]),
        "notes".to_owned(),
    ];
    expected.sort();
    assert_eq!(files(&cache), expected);
    let cache = ImageCache::open(&directory, 0).unwrap();
    assert_eq!(files(&cache), ["notes"]);
}

#[test]
fn writing_evicts_the_entries_used_longest_ago_to_make_room() {
    let dir = ScratchDir::new("cache-write-evicts");
    let directory = dir.join("images");
    let entry = image(b"views");
    let length = entry.as_bytes().len() as u64;
    let cache = ImageCache::open(&directory, 3 * length).unwrap();
    let keys = (0..4_u8).map(|n| Key::of(&[&[n]])).collect::<Vec<_>>();

    for (age, key) in keys[..3].iter().enumerate() {
        cache.put(*key, &entry).unwrap();
        set_modified(&cache.path(*key), 1_000 + i64::try_from(age).unwrap() * 10);
    }
    let writing = directory.join(format!(".{}.1.0.tmp", keys[3]));
    std::fs::write(&writing, b"").unwrap();
    set_modified(&writing, 900);

    cache.put(keys[3], &entry).unwrap();
    let mut expected = keys[1..]
        .iter()
        .map(|key| format!("{key}.image"))
        .collect::<Vec<_>>();
    expected.push(format!(".{}.1.0.tmp", keys[3]));
    expected.sort();
    assert_eq!(files(&cache), expected);
}

#[test]
fn concurrent_writers_and_readers_see_whole_entries() {
    let dir = ScratchDir::new("cache-concurrent");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let key = Key::of(&[b"shared"]);
    let entries = [image(b"one"), image(b"two")];
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let (cache, entries) = (&cache, &entries);
            scope.spawn(move || {
                for round in 0..50 {
                    cache.put(key, &entries[(thread + round) % 2]).unwrap();
                    let read = bytes_of(cache.get(key));
                    assert!(
                        entries.iter().any(|entry| entry.as_bytes() == read),
                        "a whole entry"
                    );
                }
            });
        }
    });
    assert_eq!(files(&cache), [format!("{key}.image")]);
}

#[test]
fn an_entry_another_user_can_write_is_not_read_until_it_is_written_again() {
    let dir = ScratchDir::new("cache-writable-entry");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let key = Key::of(&[b"program"]);
    let good = image(b"views");

    for mode in [0o620, 0o602] {
        cache.put(key, &good).unwrap();
        std::fs::set_permissions(cache.path(key), std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(cache.get(key), Lookup::Miss), "{mode:o}");

        cache.put(key, &good).unwrap();
        assert_eq!(bytes_of(cache.get(key)), good.as_bytes(), "{mode:o}");
    }
}

#[test]
fn an_unwritable_cache_fails_writes_and_misses() {
    let dir = ScratchDir::new("cache-unwritable");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    std::fs::set_permissions(cache.directory(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let key = Key::of(&[b"program"]);
    let error = cache.put(key, &image(b"views")).unwrap_err();
    assert_eq!(error.error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(matches!(cache.get(key), Lookup::Miss));
    assert!(files(&cache).is_empty());

    std::fs::write(dir.join("file"), b"").unwrap();
    assert!(matches!(
        ImageCache::open(&dir.join("file/images"), DEFAULT_CAPACITY),
        Err(CacheError::Open { .. })
    ));
}

#[test]
fn the_first_source_that_names_a_cache_wins() {
    let os = |text: &'static str| Some(OsStr::new(text));
    let dir = |text: &str| Some(PathBuf::from(text));
    let setting = Some(Setting::Directory("/chosen".into()));
    assert_eq!(
        resolve(setting, os("/variable"), os("/xdg"), os("/home"), true),
        dir("/chosen")
    );
    assert_eq!(
        resolve(Some(Setting::Off), os("/variable"), None, None, false),
        None
    );
    assert_eq!(
        resolve(None, os("/variable"), os("/xdg"), None, true),
        dir("/variable")
    );
    assert_eq!(resolve(None, os(""), os("/xdg"), None, false), None);
    assert_eq!(resolve(None, None, os("/xdg"), os("/home"), true), None);
    assert_eq!(
        resolve(None, None, os("/xdg"), os("/home"), false),
        dir("/xdg/microscope/images")
    );

    assert_eq!(
        resolve(None, None, os("xdg"), os("/home"), false),
        dir("/home/.cache/microscope/images")
    );
    assert_eq!(resolve(None, None, None, None, false), None);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers interval lookup, coalescing, overlap resolution, corruption, permissions, and cap"
)]
fn symbol_cache_round_trips_discards_corrupt_and_respects_permissions_and_cap() {
    use crate::profiler::OwnedLine;
    use microscope_core::{CodeRole, ImageAddress};

    let dir = ScratchDir::new("cache-symbols");
    let cache = ImageCache::open(&dir.join("images"), DEFAULT_CAPACITY).unwrap();
    let key = Key::of(&[b"lazy-symbols-v2", b"program"]);

    assert!(cache.get_symbols(key).is_none());

    let lines_a = vec![
        OwnedLine::new(
            Arc::from("inlined_fn"),
            CodeRole::Wrapper,
            Some("src/a.rs".to_owned()),
            42,
            7,
            Some(("src/a.rs".to_owned(), 40)),
        ),
        OwnedLine::new(Arc::from("outer_fn"), CodeRole::Ordinary, None, 0, 0, None),
    ];
    let data = symbols::SymbolCacheData {
        intervals: vec![
            symbols::CachedInterval {
                start: 0x1000,
                end: 0x1040,
                lines: lines_a.clone(),
            },
            symbols::CachedInterval {
                start: 0x2000,
                end: 0x2001,
                lines: Vec::new(),
            },
        ],
    };

    cache.put_symbols(key, &data).unwrap();
    let loaded = cache.get_symbols(key).expect("round-trip hit");
    assert_eq!(loaded, data);
    assert_eq!(
        loaded.get(ImageAddress::new(0x1000)),
        Some(lines_a.as_slice())
    );
    assert_eq!(
        loaded.get(ImageAddress::new(0x1024)),
        Some(lines_a.as_slice())
    );
    assert_eq!(
        loaded.get(ImageAddress::new(0x103f)),
        Some(lines_a.as_slice())
    );
    assert_eq!(loaded.get(ImageAddress::new(0x1040)), None);
    assert_eq!(loaded.get(ImageAddress::new(0x2000)), Some(&[][..]));

    // World/group-writable entries are ignored until rewritten with 0o600.
    let path = cache.directory().join(format!("{key}.symbols"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
    assert!(cache.get_symbols(key).is_none());
    cache.put_symbols(key, &data).unwrap();
    assert_eq!(cache.get_symbols(key), Some(data));

    // Bit-flip corruption is detected, discarded, and returns None.
    let mut raw = std::fs::read(&path).unwrap();
    let mid = raw.len() / 2;
    raw[mid] ^= 0xff;
    std::fs::write(&path, &raw).unwrap();
    assert!(cache.get_symbols(key).is_none());
    assert!(
        !path.exists(),
        "corrupt symbol cache file should be removed"
    );

    // merge_capped coalesces adjacent identical intervals and enforces MAX_CACHED_INTERVALS.
    let merged_adj = symbols::merge_capped(
        symbols::SymbolCacheData {
            intervals: vec![symbols::CachedInterval {
                start: 0x100,
                end: 0x110,
                lines: lines_a.clone(),
            }],
        },
        vec![symbols::CachedInterval {
            start: 0x110,
            end: 0x120,
            lines: lines_a.clone(),
        }],
    );
    assert_eq!(merged_adj.intervals.len(), 1);
    assert_eq!(
        (merged_adj.intervals[0].start, merged_adj.intervals[0].end),
        (0x100, 0x120)
    );

    let existing = symbols::SymbolCacheData {
        intervals: (0..symbols::MAX_CACHED_INTERVALS as u64)
            .map(|i| symbols::CachedInterval {
                start: i * 4,
                end: i * 4 + 2,
                lines: Vec::new(),
            })
            .collect(),
    };
    let hot = symbols::CachedInterval {
        start: 0xffff_0000,
        end: 0xffff_0040,
        lines: lines_a,
    };
    let merged = symbols::merge_capped(existing, vec![hot.clone()]);
    assert_eq!(merged.intervals.len(), symbols::MAX_CACHED_INTERVALS);
    assert_eq!(
        merged.get(ImageAddress::new(0xffff_0010)),
        Some(hot.lines.as_slice())
    );
}

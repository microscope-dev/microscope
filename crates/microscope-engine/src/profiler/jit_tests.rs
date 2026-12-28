use super::*;
use crate::debug_info::perf_map::Entry;

#[repr(align(64))]
struct Code<const N: usize>([u8; N]);

struct Removed(String);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn test_jit_image(address: u64, size: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = object::write::elf::Writer::new(object::Endianness::Little, true, &mut bytes);
    let text = writer.add_section_name(b".text");
    writer.reserve_file_header();
    writer.reserve_null_section_index();
    writer.reserve_section_index();
    let code = writer.reserve(size, 16);
    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    writer
        .write_file_header(&object::write::elf::FileHeader {
            os_abi: 0,
            abi_version: 0,
            e_type: object::elf::ET_DYN,
            e_machine: object::elf::EM_X86_64,
            e_entry: 0,
            e_flags: 0,
        })
        .expect("a header");
    writer.write_align(16);
    writer.write(&vec![0xcc; size]);
    writer.write_shstrtab();
    writer.write_null_section_header();
    writer.write_section_header(&object::write::elf::SectionHeader {
        name: Some(text),
        sh_type: object::elf::SHT_PROGBITS,
        sh_flags: u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR),
        sh_addr: address,
        sh_offset: code as u64,
        sh_size: size as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 16,
        sh_entsize: 0,
    });
    writer.write_shstrtab_section_header();

    bytes
}

fn function(start: u64, end: u64) -> Jitted {
    Jitted {
        entry: Entry {
            start,
            end,
            name: "f".into(),
        },
        code: None,
    }
}

#[test]
fn anonymous_code_needs_a_module_until_its_functions_have_one() {
    let mut jit = Jit::default();
    jit.mapped(0x1000, 0x2000, true, 0);
    jit.mapped(0x3000, 0x4000, false, 0);
    assert!(jit.needs(0x1000));
    assert!(!jit.needs(0x3000), "file-backed");
    assert!(!jit.needs(0x2000), "past the range");

    jit.functions.insert(
        0x1000,
        Named {
            function: function(0x1000, 0x1010),
            read: 0,
        },
    );
    jit.path = Some("/tmp/perf-1.map".into());
    let stale = jit.refresh(u32::MAX, 0, [0x1008], Vec::new).stale;
    assert_eq!(stale.len(), 1);
    assert_eq!((stale[0].start, stale[0].end), (0x1000, 0x2000));
    assert!(!jit.needs(0x1008), "covered and current");
    assert!(jit.needs(0x1010), "uncovered: the map may name it since");
    assert!(
        jit.refresh(u32::MAX, 0, [0x1008], Vec::new)
            .stale
            .is_empty()
    );

    jit.mapped(0x1800, 0x2800, false, 0);
    assert!(!jit.needs(0x1808));
    assert!(jit.needs(0x1008));
}

#[test]
fn a_new_program_forgets_the_old_ones_code() {
    let mut jit = Jit::default();
    jit.mapped(0x1000, 0x2000, true, 0);
    jit.functions.insert(
        0x1000,
        Named {
            function: function(0x1000, 0x1010),
            read: 0,
        },
    );
    jit.read = 40;
    jit.exec();
    assert!(!jit.needs(0x1008));
    assert!(!jit.covers(0x1008));
    assert_eq!(jit.read, 40);
}

#[test]
fn registered_objects_are_read_when_unnamed_code_runs() {
    let image = test_jit_image(0x7000_1000, 64);
    let entry = Box::new([0, 0, image.as_ptr() as u64, image.len() as u64]);
    let mut descriptor = Box::new([1_u64, 0, std::ptr::from_ref(&*entry) as u64]);
    let at = std::ptr::from_ref(&*descriptor) as u64;
    let pid = std::process::id();
    let code = 0x7000_1008;

    let mut jit = Jit::default();
    let mut time = 0;
    let mut refresh = |jit: &mut Jit, address, descriptors: &dyn Fn() -> Vec<u64>| {
        time += QUIET;
        jit.refresh(pid, time, [address], descriptors).objects
    };
    assert!(refresh(&mut jit, code, &Vec::new).is_empty());

    jit.mapped(0x5000, 0x6000, false, 0);
    let objects = refresh(&mut jit, code, &|| vec![at]);
    assert_eq!(objects.len(), 1);
    assert_eq!(
        (objects[0].start, objects[0].end),
        (0x7000_1000, 0x7000_1040)
    );
    assert!(refresh(&mut jit, code, &|| vec![at]).is_empty());
    assert!(
        refresh(&mut jit, 0x7000_2000, &|| vec![at]).is_empty(),
        "unchanged, so not read"
    );

    descriptor[0] = 1 | (1 << 32);
    assert!(refresh(&mut jit, 0x7000_2000, &|| vec![at]).is_empty());
    assert_eq!(jit.objects.len(), 1);

    jit.mapped(0x7000_0000, 0x7000_2000, true, 0);
    assert_eq!(refresh(&mut jit, code, &|| vec![at]).len(), 1);
}

#[test]
fn an_object_registered_at_a_reused_entry_is_read() {
    let first = test_jit_image(0x7000_1000, 64);
    let second = test_jit_image(0x7000_3000, 64);
    let mut entry = Box::new([0, 0, first.as_ptr() as u64, first.len() as u64]);
    let descriptor = Box::new([1_u64, 0, std::ptr::from_ref(&*entry) as u64]);
    let at = std::ptr::from_ref(&*descriptor) as u64;
    let pid = std::process::id();

    let mut jit = Jit::default();
    let mut time = 0;
    let mut refresh = |jit: &mut Jit, address| {
        time += QUIET;
        jit.refresh(pid, time, [address], || vec![at]).objects
    };
    let objects = refresh(&mut jit, 0x7000_1008);
    assert_eq!(objects.len(), 1);

    entry[2] = second.as_ptr() as u64;
    entry[3] = second.len() as u64;
    std::hint::black_box(&entry);
    let objects = refresh(&mut jit, 0x7000_3008);
    assert_eq!(
        objects
            .iter()
            .map(|object| (object.start, object.end))
            .collect::<Vec<_>>(),
        [(0x7000_3000, 0x7000_3040)]
    );
    drop(descriptor);
}

#[test]
fn an_object_listed_as_it_was_is_not_read_again() {
    let mut first = test_jit_image(0x7000_1000, 64);
    let original = first.clone();
    let second = test_jit_image(0x7000_3000, 64);
    let mut later = Box::new([0, 0, second.as_ptr() as u64, second.len() as u64]);
    let mut entry = Box::new([0, 0, first.as_ptr() as u64, first.len() as u64]);
    let mut descriptor = Box::new([1_u64, 0, std::ptr::from_ref(&*entry) as u64]);
    let at = std::ptr::from_ref(&*descriptor) as u64;
    let pid = std::process::id();

    let mut jit = Jit::default();
    let mut time = 0;
    let mut refresh = |jit: &mut Jit, address| {
        time += QUIET;
        let objects = jit.refresh(pid, time, [address], || vec![at]).objects;
        objects
            .iter()
            .map(|object| object.start)
            .collect::<Vec<_>>()
    };
    assert_eq!(refresh(&mut jit, 0x7000_1008), [0x7000_1000]);

    first[64..128].fill(0x90);
    later[0] = std::ptr::from_ref(&*entry) as u64;
    descriptor[2] = std::ptr::from_ref(&*later) as u64;
    std::hint::black_box((&first, &descriptor));
    assert_eq!(refresh(&mut jit, 0x7000_3008), [0x7000_3000]);
    assert_eq!(
        jit.objects.get(&0x7000_1000).map(|object| &*object.bytes),
        Some(original.as_slice()),
        "read again"
    );

    first.copy_from_slice(&test_jit_image(0x7000_5000, 64));
    entry[1] = 1;
    std::hint::black_box((&first, &entry));
    assert_eq!(refresh(&mut jit, 0x7000_5008), [0x7000_5000]);
    assert!(!jit.objects.contains_key(&0x7000_1000));
}

#[test]
fn a_read_of_the_map_is_bounded() {
    static CODE: Code<32> = Code([0xcc; 32]);
    let pid = std::process::id();
    let path = format!("/tmp/perf-{pid}.map");
    let start = CODE.0.as_ptr() as u64;
    let map = format!("{start:x} 10 first\n{:x} 10 second\n", start + 0x10);
    std::fs::write(&path, &map).expect("write the map");
    let _removed = Removed(path);
    let first = map.find('\n').expect("a line") as u64 + 1;

    let mut jit = Jit::default();
    assert!(jit.read_on_within(pid, first + 4, CODES_READ));
    assert_eq!(jit.functions.len(), 1);
    assert_eq!(jit.read, first);
    assert!(jit.read_on_within(pid, MAP_READ, CODES_READ));
    assert_eq!(jit.functions.len(), 2);
    assert!(jit.take_problem().is_none());

    let mut jit = Jit::default();
    assert!(jit.read_on_within(pid, MAP_READ, 0x10));
    let codes: Vec<bool> = jit
        .functions
        .values()
        .map(|named| named.function.code.is_some())
        .collect();
    assert_eq!(codes, [true, false]);
    let problem = jit.take_problem().expect("a problem");
    assert!(
        problem.contains("the code of 1 of its functions"),
        "{problem}"
    );

    let mut jit = Jit::default();
    assert!(!jit.read_on_within(pid, 4, CODES_READ));
    let problem = jit.take_problem().expect("a problem");
    assert!(problem.contains("longer than 4 bytes"), "{problem}");
}

#[test]
fn a_range_is_made_again_only_for_a_function_its_module_lacks() {
    static CODE: Code<64> = Code([0xcc; 64]);
    let pid = std::process::id();
    let path = format!("/tmp/perf-{pid}.map");
    let start = CODE.0.as_ptr() as u64;
    let other = start + 0x20;
    std::fs::write(&path, format!("{start:x} 10 a\n")).expect("write the map");
    let _removed = Removed(path.clone());
    let append = |line: String| {
        let mut map = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open the map");
        std::io::Write::write_all(&mut map, line.as_bytes()).expect("append to the map");
    };
    let names = |refreshed: Refreshed| -> Vec<Vec<String>> {
        refreshed
            .stale
            .iter()
            .map(|stale| {
                stale
                    .functions
                    .iter()
                    .map(|function| function.entry.name.to_string())
                    .collect()
            })
            .collect()
    };
    let now = super::super::session::monotonic;

    let mut jit = Jit {
        names_only: true,
        ..Jit::default()
    };
    jit.mapped(start, other, true, 0);
    jit.mapped(other, start + 0x40, true, 0);
    assert_eq!(
        names(jit.refresh(pid, now(), [start + 8], Vec::new)),
        [["a"]]
    );

    append(format!("{:x} 10 b\n{other:x} 10 c\n", start + 0x10));
    assert_eq!(
        names(jit.refresh(pid, now(), [other + 8], Vec::new)),
        [["c"]]
    );
    assert!(
        jit.refresh(pid, now(), [start + 8], Vec::new)
            .stale
            .is_empty(),
        "the module names a"
    );
    assert_eq!(
        names(jit.refresh(pid, now(), [start + 0x18], Vec::new)),
        [["a", "b"]]
    );

    append(format!("{start:x} 10 a2\n"));
    assert!(
        jit.refresh(pid, now(), [other + 0x18], Vec::new)
            .stale
            .is_empty()
    );
    assert_eq!(
        names(jit.refresh(pid, now(), [start + 8], Vec::new)),
        [["a2", "b"]]
    );
    assert!(
        jit.functions
            .values()
            .all(|named| named.function.code.is_none())
    );
}

#[test]
fn a_new_function_makes_again_only_the_chunk_that_holds_it() {
    let pid = std::process::id();
    let path = format!("/tmp/perf-{pid}.map");
    let start = 0x7f00_0000_0000_u64;
    let (a, b, c, d) = (
        start + 0x100,
        start + CHUNK - 0x10,
        start + 2 * CHUNK + 0x100,
        start + 2 * CHUNK + 0x200,
    );
    std::fs::write(&path, format!("{a:x} 10 a\n{b:x} 40 b\n{c:x} 10 c\n")).expect("write the map");
    let _removed = Removed(path.clone());
    let stale = |refreshed: Refreshed| -> Vec<(u64, u64, u64, Vec<String>)> {
        refreshed
            .stale
            .into_iter()
            .map(|stale| {
                let names = stale
                    .functions
                    .iter()
                    .map(|function| function.entry.name.to_string())
                    .collect();
                (stale.range, stale.start, stale.end, names)
            })
            .collect()
    };
    let now = super::super::session::monotonic;

    let mut jit = Jit {
        names_only: true,
        ..Jit::default()
    };
    jit.mapped(start, start + 3 * CHUNK, true, 0);
    let b_ends = b + 0x40;
    assert_eq!(
        stale(jit.refresh(pid, now(), [a + 8], Vec::new)),
        [(start, start, b_ends, vec!["a".into(), "b".into()])]
    );
    assert!(
        !jit.needs(b + 0x38),
        "b's end, past the chunk's, is in the module made"
    );
    assert_eq!(
        stale(jit.refresh(pid, now(), [c + 8], Vec::new)),
        [(
            start,
            start + 2 * CHUNK,
            start + 3 * CHUNK,
            vec!["c".into()]
        )]
    );

    let mut map = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open the map");
    std::io::Write::write_all(&mut map, format!("{d:x} 10 d\n").as_bytes())
        .expect("append to the map");
    assert_eq!(
        stale(jit.refresh(pid, now(), [d + 8, a + 8], Vec::new)),
        [(
            start,
            start + 2 * CHUNK,
            start + 3 * CHUNK,
            vec!["c".into(), "d".into()]
        )]
    );
}

#[test]
fn the_map_is_read_on_only_for_samples_taken_after_it_was_last_read() {
    static CODE: Code<64> = Code([0xcc; 64]);
    let pid = std::process::id();
    let path = format!("/tmp/perf-{pid}.map");
    let start = CODE.0.as_ptr() as u64;
    let second = start + 0x20;
    std::fs::write(&path, format!("{start:x} 10 a\n{second:x} 10 b\n")).expect("write the map");
    let _removed = Removed(path.clone());
    let starts = |refreshed: Refreshed| -> Vec<u64> {
        refreshed.stale.iter().map(|stale| stale.start).collect()
    };

    let mut jit = Jit::default();
    jit.mapped(start, second, true, 0);
    jit.mapped(second, start + 0x40, true, 0);
    let taken = super::super::session::monotonic();
    assert_eq!(
        starts(jit.refresh(pid, taken, [start + 8], Vec::new)),
        [start]
    );
    assert_eq!(
        starts(jit.refresh(pid, taken, [second + 8], Vec::new)),
        [second]
    );

    let mut map = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open the map");
    std::io::Write::write_all(&mut map, format!("{:x} 10 c\n", start + 0x10).as_bytes())
        .expect("append to the map");
    assert_eq!(
        starts(jit.refresh(pid, taken, [start + 0x18], Vec::new)),
        Vec::<u64>::new()
    );
    assert_eq!(jit.functions.len(), 2);

    let later = super::super::session::monotonic();
    assert_eq!(
        starts(jit.refresh(pid, later, [start + 0x18], Vec::new)),
        [start]
    );
    assert_eq!(jit.functions.len(), 3);
}

#[test]
fn a_registered_object_that_places_no_code_is_a_problem() {
    let image = test_jit_image(0x7000_1000, 0);
    let entry = Box::new([0, 0, image.as_ptr() as u64, image.len() as u64]);
    let descriptor = Box::new([1_u64, 0, std::ptr::from_ref(&*entry) as u64]);
    let at = std::ptr::from_ref(&*descriptor) as u64;
    let mut jit = Jit::default();
    let pid = std::process::id();
    assert!(
        jit.refresh(pid, 0, [0x7000_1008], || vec![at])
            .objects
            .is_empty()
    );
    let problem = jit.take_problem().expect("a problem");
    assert!(problem.contains("places no code"), "{problem}");
}

const PAGE: u64 = 4096;
const UNIT: u64 = 16;
const PAGES: usize = 3 * (CHUNK / PAGE) as usize;
const BASE: u64 = 0x7f00_0000_0000;

#[derive(Debug, Clone)]
enum Step {
    Map {
        start: usize,
        pages: usize,
        anonymous: bool,
        time: u64,
    },
    Name {
        start: u64,
        units: u64,
        read: u64,
    },
}

fn step() -> impl proptest::strategy::Strategy<Value = Step> {
    use proptest::prelude::*;
    let page = 0..PAGES;
    let pages = prop_oneof![1..4_usize, 1..=PAGES];
    let unit = 0..(PAGES as u64 * PAGE / UNIT);
    let units = prop_oneof![1..8_u64, 1..(2 * CHUNK / UNIT)];
    prop_oneof![
        (page, pages, any::<bool>(), 0..4_u64).prop_map(|(start, pages, anonymous, time)| {
            Step::Map {
                start,
                pages,
                anonymous,
                time,
            }
        }),
        (unit, units, 0..4_u64).prop_map(|(start, units, read)| Step::Name { start, units, read }),
    ]
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// After any mappings and names, each page is in the anonymous
    /// range of the last mapping that covered it, if that was
    /// anonymous, as far as that mapping still holds it; each address
    /// is named by the last function over it unless a mapping since
    /// ended it; and each address's chunk holds it, every address of
    /// the chunk has that chunk, and no function begun in the range is
    /// cut by one.
    #[test]
    fn ranges_and_chunks_follow_the_last_mapping_of_each_page(
        steps in proptest::collection::vec(step(), 1..24),
    ) {
        use proptest::prelude::*;
        let mut jit = Jit::default();

        let mut mapped: Vec<Option<usize>> = vec![None; PAGES];
        let mut named: Vec<(u64, u64, u64)> = Vec::new();

        for (index, step) in steps.iter().enumerate() {
            match *step {
                Step::Map { start, pages, anonymous, time } => {
                    let end = (start + pages).min(PAGES);
                    let (from, to) = (BASE + start as u64 * PAGE, BASE + end as u64 * PAGE);
                    jit.mapped(from, to, anonymous, time);
                    for page in &mut mapped[start..end] {
                        *page = Some(index);
                    }

                    named.retain(|&(start, end, read)| end <= from || start >= to || read > time);
                }
                Step::Name { start, units, read } => {
                    let start = BASE + start * UNIT;
                    let end = start + units * UNIT;
                    jit.name(function(start, end), read);
                    named.retain(|&(earlier, until, _)| until <= start || earlier >= end);
                    named.push((start, end, read));
                }
            }
        }

        let anonymous = |page: usize| {
            mapped[page].is_some_and(|step| matches!(steps[step], Step::Map { anonymous: true, .. }))
        };

        let ranges: Vec<(u64, u64)> = jit.ranges.iter().map(|(&start, range)| (start, range.end)).collect();
        prop_assert!(ranges.iter().all(|(start, end)| start < end));
        prop_assert!(ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0), "{:x?}", ranges);

        for page in 0..PAGES {
            let address = BASE + page as u64 * PAGE;
            let found = jit.range(address).map(|(start, range)| (start, range.end));
            let expected = anonymous(page).then(|| {
                let same = |other: &usize| anonymous(*other) && mapped[*other] == mapped[page];
                let first = (0..=page).rev().take_while(same).last().unwrap_or(page);
                let last = (page..PAGES).take_while(same).last().unwrap_or(page);
                (BASE + first as u64 * PAGE, BASE + (last + 1) as u64 * PAGE)
            });
            prop_assert_eq!(found, expected, "page {}", page);
        }

        let mut addresses: Vec<u64> = named
            .iter()
            .flat_map(|&(start, end, _)| [start - UNIT, start, end - UNIT, end])
            .chain((0..PAGES as u64).map(|page| BASE + page * PAGE))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();

        for &address in &addresses {
            let covered = named.iter().any(|&(start, end, _)| start <= address && address < end);
            prop_assert_eq!(jit.covers(address), covered, "{:#x}", address);

            let Some((start, range)) = jit.range(address) else {
                continue;
            };
            let (lower, upper) = jit.chunk(start, range.end, address);
            prop_assert!(start <= lower && lower <= address && address < upper && upper <= range.end,
                "{:#x} in {:#x}..{:#x}", address, lower, upper);
            prop_assert_eq!(jit.chunk(start, range.end, lower), (lower, upper));
            prop_assert_eq!(jit.chunk(start, range.end, upper - 1), (lower, upper));

            for &(begins, ends, _) in named.iter().filter(|(begins, _, _)| (start..range.end).contains(begins)) {
                for bound in [lower, upper].into_iter().filter(|&bound| bound != range.end) {
                    prop_assert!(bound <= begins || bound >= ends,
                        "{:#x}..{:#x} cuts {:#x}..{:#x}", lower, upper, begins, ends);
                }
            }
        }
    }
}

#[test]
fn code_nothing_names_is_read_for_at_most_once_a_while() {
    let image = test_jit_image(0x7000_1000, 64);
    let entry = Box::new([0, 0, image.as_ptr() as u64, image.len() as u64]);
    let mut descriptor = Box::new([1_u64, 0, 0]);
    let at = std::ptr::from_ref(&*descriptor) as u64;
    let pid = std::process::id();
    let code = 0x7000_1008;

    let mut jit = Jit::default();
    assert!(jit.refresh(pid, 0, [code], || vec![at]).objects.is_empty());
    descriptor[2] = std::ptr::from_ref(&*entry) as u64;
    assert!(
        jit.refresh(pid, QUIET - 1, [code], || vec![at])
            .objects
            .is_empty(),
        "quiet"
    );
    assert_eq!(
        jit.refresh(pid, QUIET, [code], || vec![at]).objects.len(),
        1
    );

    assert!(
        jit.refresh(pid, QUIET, [code], || vec![at])
            .objects
            .is_empty()
    );
    jit.mapped(0x7000_0000, 0x7000_2000, true, 0);
    assert_eq!(
        jit.refresh(pid, QUIET + 1, [code], || vec![at])
            .objects
            .len(),
        1
    );
}

#[test]
fn debug_lines_are_invalidated_on_overwrite_and_unmap_and_move_updates_them() {
    let mut jit = Jit::default();
    jit.apply_jitdump_event(
        jitdump::Event::Load(Jitted {
            entry: Entry {
                start: 0x4000,
                end: 0x4080,
                name: "first".into(),
            },
            code: None,
        }),
        1,
    );
    jit.apply_jitdump_event(
        jitdump::Event::DebugInfo {
            code_addr: 0x4000,
            lines: vec![DebugLine {
                address: 0x4010,
                line: 10,
                file: "first.js".into(),
            }],
        },
        1,
    );
    assert_eq!(jit.lookup(0x4020), Some(("first", Some(("first.js", 10)))));

    // Moving shifts both function range and debug line addresses.
    jit.apply_jitdump_event(
        jitdump::Event::Move {
            old_start: 0x4000,
            new_start: 0x5000,
            size: 0x80,
        },
        2,
    );
    assert_eq!(jit.lookup(0x4020), None);
    assert_eq!(jit.lookup(0x5020), Some(("first", Some(("first.js", 10)))));

    // Unknown MOVE is safely ignored.
    jit.apply_jitdump_event(
        jitdump::Event::Move {
            old_start: 0x9000,
            new_start: 0xa000,
            size: 0x40,
        },
        3,
    );
    assert_eq!(jit.lookup(0xa010), None);

    // Overwriting at the same address drops stale debug lines from the previous function.
    jit.apply_jitdump_event(
        jitdump::Event::Load(Jitted {
            entry: Entry {
                start: 0x5000,
                end: 0x5080,
                name: "second".into(),
            },
            code: None,
        }),
        4,
    );
    assert_eq!(jit.lookup(0x5020), Some(("second", None)));

    // Non-overlapping synthetic range synthesis preserves sorted disjoint ranges invariant.
    jit.mapped(0x5040, 0x6000, true, 0);
    let mut needed = BTreeSet::new();
    jit.collect_newly_covered(&[0x5010], &mut needed);
    let ranges: Vec<(u64, u64)> = jit.ranges.iter().map(|(&s, r)| (s, r.end)).collect();
    assert!(
        ranges.windows(2).all(|w| matches!(w, [a, b] if a.1 <= b.0)),
        "{ranges:x?}"
    );
}

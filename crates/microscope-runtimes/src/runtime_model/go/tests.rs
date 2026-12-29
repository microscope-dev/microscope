use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use object::{Object, ObjectSection};

use proptest::prelude::*;

use super::super::{
    ImageSymbol, Member, RuntimeImage, RuntimeModel, RuntimeStop, TaskRef, ThreadActivity,
};
use microscope_core::{
    ImageAddress, IntegerValue, StackSegment, TaskState, ThreadId, VirtualAddress,
};
use microscope_debuginfo::{ModuleImage, ThreadLocal};

const FIXTURE: &str = "steps-go-o2";

const HEAP: u64 = 0x7000_0000_0000;

const ALLGS: u64 = HEAP + 0x10_0000;

fn fixture_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs")
        .join(FIXTURE)
}

#[derive(Debug)]
struct Image {
    module: Arc<ModuleImage>,
    hidden: Vec<&'static str>,

    tlsg: Option<ThreadLocal>,

    producer: Option<&'static str>,
    sizeless: bool,
}

impl Image {
    fn load() -> Self {
        static MODULE: OnceLock<Arc<ModuleImage>> = OnceLock::new();
        let module = MODULE.get_or_init(|| {
            microscope_debuginfo::debug_info::load_module(
                &fixture_path(),
                microscope_core::ModuleImageId::new(0),
                &microscope_debuginfo::debug_info::DebugFileSearch::default(),
            )
            .expect("run `just build-test-programs`")
            .image
        });
        Self {
            module: Arc::clone(module),
            hidden: Vec::new(),
            tlsg: None,
            producer: None,
            sizeless: false,
        }
    }

    fn hiding(mut self, name: &'static str) -> Self {
        self.hidden.push(name);
        self
    }

    fn shows(&self, name: &str) -> bool {
        !self.hidden.contains(&name)
    }
}

impl RuntimeImage for Image {
    fn target(&self) -> microscope_core::TargetDescription {
        RuntimeImage::target(self.module.as_ref())
    }

    fn producers(&self) -> Vec<&str> {
        self.producer
            .map_or_else(|| self.module.producers().collect(), |name| vec![name])
    }

    fn constant(&self, name: &str) -> Option<IntegerValue> {
        self.shows(name)
            .then(|| RuntimeImage::constant(self.module.as_ref(), name))?
    }

    fn symbol(&self, name: &str) -> Option<ImageSymbol> {
        let symbol = self
            .shows(name)
            .then(|| RuntimeImage::symbol(self.module.as_ref(), name))??;
        Some(ImageSymbol {
            size: symbol.size.filter(|_| !self.sizeless),
            ..symbol
        })
    }

    fn has_function(&self, name: &str) -> bool {
        self.shows(name) && RuntimeImage::has_function(self.module.as_ref(), name)
    }

    fn function_answering(&self, name: &str) -> Option<ImageSymbol> {
        self.shows(name)
            .then(|| RuntimeImage::function_answering(self.module.as_ref(), name))?
    }

    fn symbol_at(&self, address: ImageAddress) -> Option<Arc<str>> {
        RuntimeImage::symbol_at(self.module.as_ref(), address)
    }

    fn function_body(&self, name: &str) -> Option<ImageAddress> {
        self.shows(name)
            .then(|| RuntimeImage::function_body(self.module.as_ref(), name))?
    }

    fn member(&self, type_name: &str, path: &[&str]) -> Option<Member> {
        let name = format!("{type_name}.{}", path.join("."));
        self.shows(&name)
            .then(|| RuntimeImage::member(self.module.as_ref(), type_name, path))?
    }

    fn function_name(&self, address: ImageAddress) -> Option<Arc<str>> {
        RuntimeImage::function_name(self.module.as_ref(), address)
    }

    fn thread_local(&self, name: &str) -> Option<Result<ThreadLocal, Arc<str>>> {
        match self.tlsg {
            Some(place) if name == "runtime.tlsg" => Some(Ok(place)),
            _ => RuntimeImage::thread_local(self.module.as_ref(), name),
        }
    }
}

type Sections = Arc<[(u64, Vec<u8>)]>;

struct Memory {
    file: Sections,
    written: BTreeMap<u64, u8>,
    threads: BTreeMap<ThreadId, u64>,

    reads: RefCell<Vec<(u64, usize)>>,
}

impl Memory {
    fn load() -> Self {
        static FILE: OnceLock<Sections> = OnceLock::new();
        let file = FILE.get_or_init(|| {
            let bytes = std::fs::read(fixture_path()).expect("run `just build-test-programs`");
            let object = object::File::parse(bytes.as_slice()).expect("an executable");
            object
                .sections()
                .filter(|section| section.address() != 0)
                .filter_map(|section| Some((section.address(), section.data().ok()?.to_vec())))
                .filter(|(_, data)| !data.is_empty())
                .collect()
        });
        Self {
            file: Arc::clone(file),
            written: BTreeMap::new(),
            threads: BTreeMap::new(),
            reads: RefCell::default(),
        }
    }

    fn write(&mut self, address: u64, bytes: &[u8]) {
        for (at, byte) in (address..).zip(bytes) {
            self.written.insert(at, *byte);
        }
    }

    fn word(&mut self, address: u64, value: u64) {
        self.write(address, &value.to_le_bytes());
    }

    fn byte(&self, address: u64) -> Option<u8> {
        self.written.get(&address).copied().or_else(|| {
            self.file.iter().find_map(|(start, data)| {
                let index = usize::try_from(address.checked_sub(*start)?).ok()?;
                data.get(index).copied()
            })
        })
    }
}

impl RuntimeStop for Memory {
    fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
        self.reads.borrow_mut().push((address.get(), bytes.len()));
        for (at, byte) in (address.get()..).zip(bytes.iter_mut()) {
            let Some(read) = self.byte(at) else {
                return false;
            };
            *byte = read;
        }

        true
    }

    fn thread_pointer(&self, thread: ThreadId) -> Option<u64> {
        self.threads.get(&thread).copied()
    }

    fn instruction(&self, _thread: ThreadId) -> Option<VirtualAddress> {
        None
    }

    fn load_bias(&self) -> microscope_core::LoadBias {
        microscope_core::LoadBias::default()
    }

    fn threads(&self) -> Vec<ThreadId> {
        self.threads.keys().copied().collect()
    }
}

#[derive(Clone, Copy)]
struct G {
    goid: u64,
    status: u64,
    wait_reason: u64,

    m: u64,
}

struct World<'a> {
    image: &'a Image,
    memory: Memory,
}

impl<'a> World<'a> {
    fn new(image: &'a Image) -> Self {
        Self {
            image,
            memory: Memory::load(),
        }
    }

    fn offset(&self, ty: &str, path: &[&str]) -> u64 {
        RuntimeImage::member(self.image.module.as_ref(), ty, path)
            .unwrap_or_else(|| panic!("{ty}.{}", path.join(".")))
            .offset
    }

    fn status(&self, name: &str) -> u64 {
        match RuntimeImage::constant(self.image.module.as_ref(), &format!("runtime.{name}")) {
            Some(IntegerValue::Signed(value)) => u64::try_from(value).expect("a status"),
            Some(IntegerValue::Unsigned(value)) => u64::try_from(value).expect("a status"),
            None => panic!("no runtime.{name}"),
        }
    }

    fn symbol(&self, name: &str) -> u64 {
        RuntimeImage::symbol(self.image.module.as_ref(), name)
            .unwrap_or_else(|| panic!("no {name}"))
            .address
            .get()
    }

    fn goroutine(&mut self, at: u64, g: G) {
        let size = RuntimeImage::member(self.image.module.as_ref(), "runtime.g", &[])
            .expect("runtime.g")
            .size;
        self.memory
            .write(at, &vec![0; usize::try_from(size).expect("a g's size")]);
        let main = self.symbol("main.main");
        for (path, value) in [
            (&["goid"][..], g.goid),
            (&["m"], g.m),
            (&["startpc"], main),
            (&["gopc"], main),
        ] {
            let offset = self.offset("runtime.g", path);
            self.memory.word(at + offset, value);
        }

        let status = self.offset("runtime.g", &["atomicstatus"]);
        self.memory.write(
            at + status,
            &u32::try_from(g.status).expect("a status").to_le_bytes(),
        );
        let reason = self.offset("runtime.g", &["waitreason"]);
        self.memory.write(
            at + reason,
            &[u8::try_from(g.wait_reason).expect("a reason")],
        );
    }

    fn allgs(&mut self, gs: &[u64], published: u64) {
        let array = ALLGS;
        for (index, g) in (0..).zip(gs) {
            self.memory.word(array + 8 * index, *g);
        }

        let allgs = self.symbol("runtime.allgs");
        self.memory.word(allgs, array);
        self.memory.word(allgs + 8, gs.len() as u64);
        self.memory.word(allgs + 16, gs.len() as u64);
        self.memory.word(self.symbol("runtime.allglen"), published);
    }

    fn goroutines(&mut self, gs: &[G]) -> Vec<u64> {
        let places = (0..)
            .map(|index| HEAP + 0x1000 * index)
            .take(gs.len())
            .collect::<Vec<_>>();
        for (place, g) in places.iter().zip(gs) {
            self.goroutine(*place, *g);
        }

        self.allgs(&places, places.len() as u64);
        places
    }

    fn model(&self) -> Arc<dyn RuntimeModel> {
        let image = Image {
            module: Arc::clone(&self.image.module),
            hidden: self.image.hidden.clone(),
            tlsg: self.image.tlsg,
            producer: self.image.producer,
            sizeless: self.image.sizeless,
        };

        super::detect(Arc::new(image))
            .expect("a Go runtime")
            .expect("the runtime binds")
    }

    fn runtime(&self) -> super::GoRuntime {
        let image = Image {
            module: Arc::clone(&self.image.module),
            hidden: self.image.hidden.clone(),
            tlsg: self.image.tlsg,
            producer: self.image.producer,
            sizeless: self.image.sizeless,
        };
        let version = image
            .producers()
            .iter()
            .find_map(|producer| super::version(producer))
            .expect("a Go producer");

        super::GoRuntime::bind(Arc::new(image), version).expect("the runtime binds")
    }
}

type Listed = (u64, TaskState, Option<String>);

fn listed(model: &dyn RuntimeModel, stop: &Memory) -> (Vec<Listed>, Vec<String>) {
    let page = model
        .task_runtime()
        .expect("tasks")
        .tasks(stop, 0, 64, false);
    let tasks = page
        .value
        .tasks
        .iter()
        .map(|task| {
            (
                task.number,
                task.state.clone(),
                task.detail.as_deref().map(str::to_owned),
            )
        })
        .collect();
    let gaps = page.gaps.iter().map(ToString::to_string).collect();
    (tasks, gaps)
}

#[test]
fn a_goroutine_being_scanned_shows_the_status_it_returns_to() {
    let image = Image::load();
    let mut world = World::new(&image);
    let scan = world.status("_Gscan");
    let waiting = world.status("_Gwaiting");
    let runnable = world.status("_Grunnable");
    let dead = world.status("_Gdead");
    let receive = world.status("waitReasonChanReceive");
    let gs = |bits: u64| {
        [
            G {
                goid: 1,
                status: waiting | bits,
                wait_reason: receive,
                m: 0,
            },
            G {
                goid: 2,
                status: runnable | bits,
                wait_reason: 0,
                m: 0,
            },
            G {
                goid: 3,
                status: dead | bits,
                wait_reason: 0,
                m: 0,
            },
        ]
    };

    world.goroutines(&gs(0));
    let model = world.model();
    let (resting, gaps) = listed(model.as_ref(), &world.memory);
    assert_eq!(
        resting,
        [
            (1, TaskState::Blocked, Some("chan receive".to_owned())),
            (2, TaskState::Runnable, Some("runnable".to_owned())),
        ]
    );
    assert!(gaps.is_empty(), "{gaps:?}");

    world.goroutines(&gs(scan));
    let (scanned, gaps) = listed(world.model().as_ref(), &world.memory);
    assert_eq!(scanned, resting);
    assert!(gaps.is_empty(), "{gaps:?}");
}

fn one_waiting(world: &mut World<'_>) {
    let g = G {
        goid: 1,
        status: world.status("_Gwaiting"),
        wait_reason: world.status("waitReasonChanReceive"),
        m: 0,
    };
    world.goroutines(&[g]);
}

#[test]
fn a_goroutine_of_another_release_is_read_without_a_warning() {
    for producer in ["Go cmd/compile go1.26.12", "Go cmd/compile go1.28rc1"] {
        let mut image = Image::load();
        image.producer = Some(producer);
        let mut world = World::new(&image);
        one_waiting(&mut world);

        let (tasks, gaps) = listed(world.model().as_ref(), &world.memory);
        assert_eq!(tasks.len(), 1, "{producer}");
        assert!(gaps.is_empty(), "{producer}: {gaps:?}");
    }
}

/// Mach-O symbols have no size, so nothing says where the names end.
#[test]
fn a_goroutine_says_what_it_waits_for_without_the_size_of_the_table() {
    let sized = Image::load();
    let mut sizeless = Image::load();
    sizeless.sizeless = true;

    let mut world = World::new(&sizeless);
    one_waiting(&mut world);
    let (tasks, _) = listed(world.model().as_ref(), &world.memory);
    let waits = Some("chan receive".to_owned());
    assert_eq!(tasks, [(1, TaskState::Blocked, waits)]);

    let names = |image| {
        let world = World::new(image);
        super::Names::read(&world.runtime(), &world.memory)
    };
    let (all, found) = (names(&sized), names(&sizeless));
    assert_eq!(found.statuses.get(..5), all.statuses.get(..5));
    assert_eq!(
        found.wait_reasons.get(..all.wait_reasons.len()),
        Some(all.wait_reasons.as_slice())
    );
}

#[test]
fn an_unreadable_goroutine_is_a_gap_among_the_others() {
    let image = Image::load();
    let mut world = World::new(&image);
    let runnable = world.status("_Grunnable");
    let g = |goid| G {
        goid,
        status: runnable,
        wait_reason: 0,
        m: 0,
    };

    let places = world.goroutines(&[g(1), g(3)]);
    let missing = HEAP + 0xdead_0000;
    world.allgs(&[places[0], missing, places[1]], 3);
    let (tasks, gaps) = listed(world.model().as_ref(), &world.memory);
    let numbers = tasks.iter().map(|task| task.0).collect::<Vec<_>>();
    assert_eq!(numbers, [1, 3]);
    assert_eq!(gaps, [format!("goroutine at {missing:#x} is unreadable")]);

    world.allgs(&places, 5);
    let (tasks, gaps) = listed(world.model().as_ref(), &world.memory);
    assert!(tasks.is_empty(), "{tasks:?}");
    assert_eq!(
        gaps,
        ["runtime.allglen is 5, beyond what runtime.allgs holds"]
    );
}

#[test]
fn a_threads_goroutine_is_found_by_each_way_of_keeping_it() {
    let thread = ThreadId::new(4242);
    let pointer = HEAP + 0x50_0000;
    let slot = HEAP + 0x60_0000;

    let below = 0x40_u64;
    for (tlsg, place) in [
        (None, pointer - 8),
        (
            Some(ThreadLocal::Slot(ImageAddress::new(slot))),
            pointer - below,
        ),
    ] {
        let mut image = Image::load();
        image.tlsg = tlsg;
        let mut world = World::new(&image);
        let running = world.status("_Grunning");
        let m = HEAP + 0x40_0000;
        let places = world.goroutines(&[G {
            goid: 7,
            status: running,
            wait_reason: 0,
            m,
        }]);
        let g0 = HEAP + 0x41_0000;

        for (path, value) in [
            ("procid", 4242),
            ("curg", places[0]),
            ("g0", g0),
            ("gsignal", HEAP + 0x42_0000),
        ] {
            let offset = world.offset("runtime.m", &[path]);
            world.memory.word(m + offset, value);
        }

        world.memory.word(slot, below.wrapping_neg());
        world.memory.threads.insert(thread, pointer);
        let model = world.model();
        let activity = |memory: &Memory| {
            model
                .task_runtime()
                .expect("tasks")
                .thread_activity(memory, thread)
        };

        world.memory.word(place, places[0]);
        assert_eq!(
            activity(&world.memory),
            ThreadActivity::Task {
                number: 7,
                stack: StackSegment::Task
            },
            "{tlsg:?}"
        );

        world.memory.word(g0 + world.offset("runtime.g", &["m"]), m);
        world.memory.word(place, g0);
        assert_eq!(
            activity(&world.memory),
            ThreadActivity::Task {
                number: 7,
                stack: StackSegment::System
            },
            "{tlsg:?}"
        );
        world.memory.word(place, 0);
        assert_eq!(activity(&world.memory), ThreadActivity::Idle, "{tlsg:?}");
    }
}

#[test]
fn a_missing_name_makes_only_what_needs_it_unavailable() {
    let thread = ThreadId::new(4242);
    let unavailable = |hidden: &'static str| {
        let image = Image::load().hiding(hidden);
        let mut world = World::new(&image);
        let runnable = world.status("_Grunnable");
        world.goroutines(&[G {
            goid: 1,
            status: runnable,
            wait_reason: 0,
            m: 0,
        }]);
        world.memory.threads.insert(thread, HEAP + 0x50_0000);
        world.memory.word(HEAP + 0x50_0000 - 8, 0);
        let model = world.model();
        let (tasks, gaps) = listed(model.as_ref(), &world.memory);
        let activity = model
            .task_runtime()
            .expect("tasks")
            .thread_activity(&world.memory, thread);

        (tasks.len(), gaps, activity)
    };

    let (tasks, gaps, activity) = unavailable("runtime.g.labels");
    assert_eq!(tasks, 1);
    assert_eq!(
        gaps,
        ["profiler labels are not read: the runtime has no member runtime.g.labels"]
    );
    assert_eq!(activity, ThreadActivity::Idle);

    let (tasks, gaps, activity) = unavailable("runtime.g.stack.lo");
    assert_eq!(tasks, 1);
    assert!(gaps.is_empty(), "{gaps:?}");
    assert_eq!(
        activity,
        ThreadActivity::Unknown("the runtime has no member runtime.g.stack.lo".into())
    );

    let (tasks, gaps, activity) = unavailable("runtime.g.goid");
    assert_eq!(tasks, 0);
    assert_eq!(gaps, ["the runtime has no member runtime.g.goid"]);
    assert_eq!(
        activity,
        ThreadActivity::Unknown("the runtime has no member runtime.g.goid".into())
    );
}

const STATUSES: [&str; 5] = [
    "_Gdead",
    "_Grunnable",
    "_Gwaiting",
    "_Grunning",
    "_Gsyscall",
];

proptest! {
    /// However many goroutines `allgs` holds, and however many are dead,
    /// pages of any limit join into exactly the live ones, in order: each
    /// page reads no more of `allgs` than its scan and the one entry past
    /// it, and each goroutine listed is found by its number, with its
    /// locator, without, and with another goroutine's.
    #[test]
    fn pages_join_into_the_live_goroutines_each_found_by_its_number(
        statuses in proptest::collection::vec(0..STATUSES.len(), 0..40),
        limit in 1..6_usize,
        least in 1..12_u64,
    ) {
        let image = Image::load();
        let mut world = World::new(&image);
        let gs: Vec<G> = (1..)
            .zip(&statuses)
            .map(|(goid, &status)| G {
                goid,
                status: world.status(STATUSES[status]),
                wait_reason: 0,
                m: 0,
            })
            .collect();
        let places = world.goroutines(&gs);
        let runtime = world.runtime();
        let memory = &world.memory;

        let (mut listed, mut start, mut pages) = (Vec::new(), Some(0), 0);
        while let Some(at) = start {
            pages += 1;
            prop_assert!(pages <= gs.len() + 1, "the pages never end");
            memory.reads.borrow_mut().clear();
            let page = runtime.page(memory, at, limit, false, least);
            prop_assert!(page.gaps.is_empty(), "{:?}", page.gaps);
            prop_assert!(page.value.tasks.len() <= limit);

            let read: u64 = memory
                .reads
                .borrow()
                .iter()
                .map(|&(address, length)| {
                    let end = address + length as u64;
                    let array = ALLGS + 8 * gs.len() as u64;
                    end.min(array).saturating_sub(address.max(ALLGS))
                })
                .sum();
            prop_assert!(read / 8 <= least.max(4 * limit as u64) + 1, "{} entries", read / 8);

            listed.extend(page.value.tasks.iter().map(|task| (task.number, task.locator)));
            start = page.value.next;
        }

        let live: Vec<(u64, u64)> = gs
            .iter()
            .zip(&places)
            .filter(|(g, _)| g.status != world.status("_Gdead"))
            .map(|(g, &place)| (g.goid, place))
            .collect();
        prop_assert_eq!(&listed, &live);

        let found = |number: u64, locator: Option<u64>| {
            runtime
                .find(memory, TaskRef { number, locator })
                .map(|found| found.map(|(g, task)| (task.number, g, task.locator)))
        };
        for &(number, g) in &live {
            let expected = Ok(Some((number, g, g)));
            prop_assert_eq!(found(number, Some(g)), expected.clone());
            prop_assert_eq!(found(number, None), expected.clone());
            let other = places.iter().copied().find(|&place| place != g);
            prop_assert_eq!(found(number, other), expected);
        }
        for (g, _) in gs.iter().zip(&places).filter(|(g, _)| g.status == world.status("_Gdead")) {
            prop_assert_eq!(found(g.goid, None), Ok(None));
        }
        prop_assert_eq!(found(gs.len() as u64 + 1, None), Ok(None));
    }
}

#[derive(Debug)]
struct SyntheticArm64GoImage;

impl RuntimeImage for SyntheticArm64GoImage {
    fn target(&self) -> microscope_core::TargetDescription {
        microscope_core::TargetDescription::AARCH64_MACOS
    }
    fn producers(&self) -> Vec<&str> {
        vec!["Go cmd/compile go1.27.0"]
    }
    fn constant(&self, name: &str) -> Option<IntegerValue> {
        let val = match name {
            "runtime._Gidle" => 0,
            "runtime._Grunnable" => 1,
            "runtime._Grunning" => 2,
            "runtime._Gsyscall" => 3,
            "runtime._Gwaiting" => 4,
            "runtime._Gdead" => 6,
            "runtime._Gcopystack" => 8,
            "runtime._Gpreempted" => 9,
            "runtime._Gscan" => 0x1000,
            _ => return None,
        };
        Some(IntegerValue::Unsigned(val))
    }
    fn symbol(&self, name: &str) -> Option<ImageSymbol> {
        let addr = match name {
            "runtime.allgs" => 0x2000,
            "runtime.allglen" => 0x2020,
            "runtime.tls_g" => 0x2080,
            _ => return None,
        };
        Some(ImageSymbol {
            address: ImageAddress::new(addr),
            size: Some(8),
        })
    }
    fn function_answering(&self, _: &str) -> Option<ImageSymbol> {
        None
    }
    fn symbol_at(&self, _: ImageAddress) -> Option<Arc<str>> {
        None
    }
    fn has_function(&self, name: &str) -> bool {
        matches!(
            name,
            "runtime.goexit" | "runtime.asmcgocall" | "runtime.nanotime1" | "runtime.clone"
        )
    }
    fn function_body(&self, _: &str) -> Option<ImageAddress> {
        None
    }
    fn member(&self, type_name: &str, path: &[&str]) -> Option<Member> {
        let (offset, size) = match (type_name, path) {
            ("runtime.g", []) => (0, 128),
            ("runtime.g", ["stack", "lo"]) | ("runtime.m", ["g0"]) => (0, 8),
            ("runtime.g", ["stack", "hi"]) | ("runtime.m", ["gsignal"]) => (8, 8),
            ("runtime.g", ["m"]) | ("runtime.m", ["curg"]) => (16, 8),
            ("runtime.g", ["sched", "sp"]) | ("runtime.m", ["vdsoSP"]) => (24, 8),
            ("runtime.g", ["sched", "pc"]) | ("runtime.m", ["procid"]) => (32, 8),
            ("runtime.g", ["sched", "bp"]) => (40, 8),
            ("runtime.g", ["sched", "lr"]) => (48, 8),
            ("runtime.g", ["atomicstatus", "value"] | ["atomicstatus"]) => (56, 4),
            ("runtime.g", ["goid"]) => (64, 8),
            ("runtime.g", ["waitreason"]) => (72, 1),
            ("runtime.g", ["gopc"]) => (80, 8),
            ("runtime.g", ["startpc"]) => (88, 8),
            ("runtime.g", ["labels"]) => (96, 8),
            ("internal/runtime/pprof/label.Set", ["List"]) => (0, 24),
            ("internal/runtime/pprof/label.Label", []) => (0, 32),
            ("internal/runtime/pprof/label.Label", ["Key"]) => (0, 16),
            ("internal/runtime/pprof/label.Label", ["Value"]) => (16, 16),
            _ => return None,
        };
        Some(Member { offset, size })
    }
    fn function_name(&self, address: ImageAddress) -> Option<Arc<str>> {
        match address.get() {
            0x1100 => Some("runtime.asmcgocall".into()),
            0x1200 => Some("runtime.nanotime1".into()),
            0x1300 => Some("runtime.clone".into()),
            0x1400 => Some("runtime.morestack".into()),
            0x1410 => Some("runtime.morestack.abi0".into()),
            0x1420 => Some("runtime.morestack_noctxt".into()),
            0x1430 => Some("runtime.morestack_noctxt.abi0".into()),
            0x1440 => Some("runtime.mcall".into()),
            _ => None,
        }
    }
    fn thread_local(&self, _: &str) -> Option<Result<ThreadLocal, Arc<str>>> {
        None
    }
}

#[test]
fn arm64_cgo_vdso_and_clone_crossings_use_aarch64_conventions() {
    use super::super::Crossing;
    use microscope_debuginfo::unwind::{RegisterFile, aarch64};

    let img: Arc<dyn RuntimeImage + Send + Sync> = Arc::new(SyntheticArm64GoImage);
    let stack = super::go_stack_layout(img.as_ref())
        .expect("go binary")
        .expect("bound stack layout");
    assert_eq!(stack.sched_lr, Some(48));

    let model = super::detect(img)
        .expect("detected Go")
        .expect("bound Go model");
    let switcher = model.stack_switching().expect("Go stack-switching facet");

    for address in [0x1400, 0x1410, 0x1420, 0x1430] {
        assert!(
            switcher.retries_prologue(ImageAddress::new(address)),
            "expected morestack helper at {address:#x} to retry its caller's prologue"
        );
    }
    for address in [0x1100, 0x1200, 0x1300, 0x1440] {
        assert!(
            !switcher.retries_prologue(ImageAddress::new(address)),
            "did not expect {address:#x} to retry a prologue"
        );
    }

    let mut mem = Memory {
        file: Arc::new([]),
        written: BTreeMap::new(),
        threads: BTreeMap::from([(ThreadId::new(1), 0x9000)]),
        reads: RefCell::default(),
    };
    let g0 = 0x3000_u64;
    let curg = 0x4000_u64;
    let m = 0x5000_u64;
    // Darwin `runtime.tls_g` slot at 0x2080 holds offset 0x18 from thread_pointer (0x9000 -> 0x9018).
    mem.word(0x2080, 0x18);
    mem.word(0x9018, g0);
    // `allgs` slice at 0x2000: `[ptr = 0x2100, cap = 1]` and `allglen` at 0x2020 = 1 -> `[curg]`.
    mem.word(0x2000, 0x2100);
    mem.word(0x2008, 1);
    mem.word(0x2020, 1);
    mem.word(0x2100, curg);
    // `g0`: stack `[0x6000, 0x7000)`, `m = 0x5000`.
    mem.write(g0, &[0; 128]);
    mem.word(g0, 0x6000);
    mem.word(g0 + 8, 0x7000);
    mem.word(g0 + 16, m);
    // `curg`: stack `[0x8000, 0x8800)`, `m = 0x5000`, status = `_Gsyscall` (3), goid = 7.
    mem.write(curg, &[0; 128]);
    mem.word(curg, 0x8000);
    mem.word(curg + 8, 0x8800);
    mem.word(curg + 16, m);
    mem.write(curg + 56, &3_u32.to_le_bytes());
    mem.word(curg + 64, 7);
    // `m`: `g0`, `gsignal = 0`, `curg`, `vdsoSP = 0x8700`.
    mem.word(m, g0);
    mem.word(m + 8, 0);
    mem.word(m + 16, curg);
    mem.word(m + 24, 0x8700);

    // 1. `asmcgocall` on arm64: `[sp] = curg`, `[sp + 8] = saved_depth` (0x120 -> caller SP 0x86e0).
    let g0_sp = 0x6f00_u64;
    mem.word(g0_sp, curg);
    mem.word(g0_sp + 8, 0x120);
    let cgo_frame = RegisterFile::new([(aarch64::PC, 0x1100), (aarch64::SP, g0_sp)]);
    let cgo_cross = switcher
        .cross(&mem, ThreadId::new(1), &cgo_frame, true)
        .expect("arm64 asmcgocall crossing");
    assert!(
        matches!(cgo_cross, Crossing::Resume(ref regs) if regs.get(aarch64::SP) == Some(0x8800 - 0x120)),
        "unexpected cgo crossing: {cgo_cross:?}"
    );

    // 2. `nanotime1` on arm64: saved goroutine SP is in `x20` (not `x86_64` `r12`).
    mem.word(0x9018, curg);
    let vdso_frame = RegisterFile::new([
        (aarch64::PC, 0x1200),
        (aarch64::SP, g0_sp),
        (aarch64::X20, 0x8740),
    ]);
    let vdso_cross = switcher
        .cross(&mem, ThreadId::new(1), &vdso_frame, true)
        .expect("arm64 nanotime1 crossing");
    assert!(
        matches!(vdso_cross, Crossing::Resume(ref regs) if regs.get(aarch64::SP) == Some(0x8740)),
        "unexpected nanotime1 crossing: {vdso_cross:?}"
    );

    // 3. `runtime.clone` on arm64: child stack arg is in `x1` (not `x86_64` `rsi`).
    let clone_frame = RegisterFile::new([
        (aarch64::PC, 0x1300),
        (aarch64::SP, 0x6ff0),
        (aarch64::X1, 0x6ff0),
    ]);
    assert!(matches!(
        switcher.cross(&mem, ThreadId::new(1), &clone_frame, false),
        Ok(Crossing::Outermost)
    ));
}

struct NamespacedStop<'a> {
    inner: &'a Memory,
    host: ThreadId,
    ns_tid: u64,
    tls_queried: std::cell::Cell<bool>,
}

impl RuntimeStop for NamespacedStop<'_> {
    fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
        self.inner.read(address, bytes)
    }
    fn thread_pointer(&self, _: ThreadId) -> Option<u64> {
        self.tls_queried.set(true);
        None
    }
    fn instruction(&self, _: ThreadId) -> Option<VirtualAddress> {
        None
    }
    fn load_bias(&self) -> microscope_core::LoadBias {
        self.inner.load_bias()
    }
    fn threads(&self) -> Vec<ThreadId> {
        vec![self.host]
    }
    fn target_thread_id(&self, thread: ThreadId) -> Option<super::super::TargetThreadId> {
        (thread == self.host)
            .then(|| super::super::TargetThreadId::new(self.ns_tid))
            .flatten()
    }
}

#[test]
fn running_goroutine_resolves_host_thread_when_procid_is_darwin_pthread_or_namespace_tid() {
    use super::super::TaskContext;

    let host_thread = ThreadId::new(20_160_637);
    let darwin_pthread_self = 0x1_6f24_e000_u64;
    let tsd_base = 0x9000_u64;

    let img: Arc<dyn RuntimeImage + Send + Sync> = Arc::new(SyntheticArm64GoImage);
    let model = super::detect(img)
        .expect("detected Go")
        .expect("bound Go model");
    let tasks_rt = model.task_runtime().expect("tasks");

    let mut mem = Memory {
        file: Arc::new([]),
        written: BTreeMap::new(),
        threads: BTreeMap::from([(host_thread, tsd_base)]),
        reads: RefCell::default(),
    };
    let g0 = 0x3000_u64;
    let curg = 0x4000_u64;
    let m = 0x5000_u64;

    // Darwin `runtime.tls_g` slot at 0x2080 holds offset 0x18 -> `0x9018` points to `curg`.
    mem.word(0x2080, 0x18);
    mem.word(tsd_base + 0x18, curg);
    // `allgs` slice at 0x2000: `[ptr = 0x2100, cap = 1]`, `allglen` at 0x2020 = 1.
    mem.word(0x2000, 0x2100);
    mem.word(0x2008, 1);
    mem.word(0x2020, 1);
    mem.word(0x2100, curg);

    // `g0` and running `curg` (status `_Grunning = 2`, `goid = 11`, `m = 0x5000`).
    mem.write(g0, &[0; 128]);
    mem.word(g0, 0x6000);
    mem.word(g0 + 8, 0x7000);
    mem.word(g0 + 16, m);

    mem.write(curg, &[0; 128]);
    mem.word(curg, 0x8000);
    mem.word(curg + 8, 0x8800);
    mem.word(curg + 16, m);
    mem.write(curg + 56, &2_u32.to_le_bytes());
    mem.word(curg + 64, 11);

    // `m`: `g0`, `gsignal = 0`, `curg`, `vdsoSP = 0`, `procid = pthread_self()`.
    mem.word(m, g0);
    mem.word(m + 8, 0);
    mem.word(m + 16, curg);
    mem.word(m + 24, 0);
    mem.word(m + 32, darwin_pthread_self);

    let page = tasks_rt.tasks(&mem, 0, 16, false);
    assert!(page.gaps.is_empty(), "{:?}", page.gaps);
    assert_eq!(page.value.tasks.len(), 1);
    assert_eq!(page.value.tasks[0].thread, Some(host_thread));

    let ctx = tasks_rt
        .task_context(
            &mem,
            TaskRef {
                number: 11,
                locator: Some(curg),
            },
        )
        .expect("task_context")
        .expect("found goroutine 11");
    assert!(
        matches!(ctx, TaskContext::OnThread(tid) if tid == host_thread),
        "expected OnThread({host_thread:?}), got {ctx:?}"
    );

    // Also verify PID-namespace / Linux TID resolution via `TargetThreadId` resolves
    // WITHOUT querying `thread_pointer` (preserving static-Go `LiveStop` unlearned state).
    mem.word(m + 32, 7);
    let ns_stop = NamespacedStop {
        inner: &mem,
        host: ThreadId::new(90_007),
        ns_tid: 7,
        tls_queried: std::cell::Cell::new(false),
    };
    let ns_page = tasks_rt.tasks(&ns_stop, 0, 16, false);
    assert_eq!(ns_page.value.tasks[0].thread, Some(ThreadId::new(90_007)));
    assert!(
        !ns_stop.tls_queried.get(),
        "resolving Linux/namespaced procid must not query thread_pointer"
    );

    // And when `procid` is a Darwin `pthread_t` not matching any `TargetThreadId` AND TLS is absent,
    // `MThreads` falls back to TLS once and resolves `None` instead of fabricating `ThreadId(0x1_6f24_e000)`.
    mem.word(m + 32, darwin_pthread_self);
    let unmapped_stop = NamespacedStop {
        inner: &mem,
        host: host_thread,
        ns_tid: host_thread.get(),
        tls_queried: std::cell::Cell::new(false),
    };
    let unmapped_page = tasks_rt.tasks(&unmapped_stop, 0, 16, false);
    assert_eq!(unmapped_page.value.tasks[0].thread, None);
    assert!(unmapped_stop.tls_queried.get());
}

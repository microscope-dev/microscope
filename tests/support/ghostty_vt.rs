//! Test-only headless Kitty terminal UAT harness over `nixpkgs#libghostty-vt`
//! and a real OS POSIX PTY (`posix_openpt` + `setsid` + `TIOCSCTTY` + `TIOCSWINSZ`).
//!
//! Dynamically loads `libghostty-vt` via `dlopen(MICROSCOPE_LIBGHOSTTY_VT)` so
//! the shipped `microscope` binary links zero C terminal code. Synchronizes
//! every step purely by `poll()`ing the PTY master fd (zero sleeps).

#![allow(
    unsafe_code,
    reason = "test-only C FFI for libghostty-vt and POSIX PTY setup"
)]
#![allow(
    dead_code,
    reason = "shared harness methods used across multiple terminal UAT tests"
)]

use std::ffi::{CStr, CString, c_int, c_void};
use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout};
use nix::sys::termios::{self, Termios};

const GHOSTTY_SUCCESS: c_int = 0;

// GhosttySysOption
const GHOSTTY_SYS_OPT_DECODE_PNG: c_int = 1;

// GhosttyTerminalOption
const GHOSTTY_TERMINAL_OPT_USERDATA: c_int = 0;
const GHOSTTY_TERMINAL_OPT_WRITE_PTY: c_int = 1;
const GHOSTTY_TERMINAL_OPT_SIZE: c_int = 6;
const GHOSTTY_TERMINAL_OPT_COLOR_SCHEME: c_int = 7;
const GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES: c_int = 8;
const GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT: c_int = 15;

// GhosttyTerminalData
const GHOSTTY_TERMINAL_DATA_CURSOR_X: c_int = 3;
const GHOSTTY_TERMINAL_DATA_CURSOR_Y: c_int = 4;
const GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN: c_int = 6;
const GHOSTTY_TERMINAL_DATA_CURSOR_VISIBLE: c_int = 7;
const GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS: c_int = 8;
const GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING: c_int = 11;
const GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS: c_int = 30;

// GhosttyKittyGraphicsData
const GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR: c_int = 1;
const GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION: c_int = 2;

// GhosttyKittyGraphicsPlacementData
const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IMAGE_ID: c_int = 1;
const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_COLUMNS: c_int = 10;
const GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_ROWS: c_int = 11;

// GhosttyKittyGraphicsImageData
const GHOSTTY_KITTY_IMAGE_DATA_WIDTH: c_int = 3;
const GHOSTTY_KITTY_IMAGE_DATA_HEIGHT: c_int = 4;
const GHOSTTY_KITTY_IMAGE_DATA_DATA_PTR: c_int = 7;
const GHOSTTY_KITTY_IMAGE_DATA_DATA_LEN: c_int = 8;

// GhosttyFormatterFormat
const GHOSTTY_FORMATTER_FORMAT_PLAIN: c_int = 0;

// GhosttyColorScheme
const GHOSTTY_COLOR_SCHEME_LIGHT: c_int = 0;
const GHOSTTY_COLOR_SCHEME_DARK: c_int = 1;

#[repr(C)]
struct GhosttySysImage {
    width: u32,
    height: u32,
    data: *mut u8,
    data_len: usize,
}

#[repr(C)]
struct GhosttySizeReportSize {
    rows: u16,
    columns: u16,
    cell_width: u32,
    cell_height: u32,
}

#[repr(C)]
struct GhosttyDeviceAttributesPrimary {
    conformance_level: u16,
    features: [u16; 64],
    num_features: usize,
}

#[repr(C)]
struct GhosttyDeviceAttributesSecondary {
    device_type: u16,
    firmware_version: u16,
    rom_cartridge: u16,
}

#[repr(C)]
struct GhosttyDeviceAttributesTertiary {
    unit_id: u32,
}

#[repr(C)]
struct GhosttyDeviceAttributes {
    primary: GhosttyDeviceAttributesPrimary,
    secondary: GhosttyDeviceAttributesSecondary,
    tertiary: GhosttyDeviceAttributesTertiary,
}

#[repr(C)]
struct GhosttyFormatterScreenExtra {
    size: usize,
    cursor: bool,
    style: bool,
    hyperlink: bool,
    protection: bool,
    kitty_keyboard: bool,
    charsets: bool,
}

#[repr(C)]
struct GhosttyFormatterTerminalExtra {
    size: usize,
    palette: bool,
    modes: bool,
    scrolling_region: bool,
    tabstops: bool,
    pwd: bool,
    keyboard: bool,
    screen: GhosttyFormatterScreenExtra,
}

#[repr(C)]
struct GhosttyFormatterTerminalOptions {
    size: usize,
    emit: c_int,
    unwrap: bool,
    trim: bool,
    extra: GhosttyFormatterTerminalExtra,
    selection: *const c_void,
}

#[repr(C)]
struct GhosttyKittyGraphicsPlacementRenderInfo {
    size: usize,
    pixel_width: u32,
    pixel_height: u32,
    grid_cols: u32,
    grid_rows: u32,
    viewport_col: i32,
    viewport_row: i32,
    viewport_visible: bool,
    source_x: u32,
    source_y: u32,
    source_width: u32,
    source_height: u32,
}

type GhosttySysSetFn = unsafe extern "C" fn(c_int, *const c_void) -> c_int;
type GhosttyAllocFn = unsafe extern "C" fn(*const c_void, usize) -> *mut u8;
type GhosttyFreeFn = unsafe extern "C" fn(*const c_void, *mut u8, usize);
type GhosttyTerminalNewFn =
    unsafe extern "C" fn(*const c_void, *mut *mut c_void, u16, u16) -> c_int;
type GhosttyTerminalFreeFn = unsafe extern "C" fn(*mut c_void);
type GhosttyTerminalResizeFn = unsafe extern "C" fn(*mut c_void, u16, u16, u32, u32) -> c_int;
type GhosttyTerminalSetFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_void) -> c_int;
type GhosttyTerminalGetFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int;
type GhosttyTerminalVtWriteFn = unsafe extern "C" fn(*mut c_void, *const u8, usize);
type GhosttyKittyGraphicsGetFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int;
type GhosttyKittyGraphicsImageFn = unsafe extern "C" fn(*mut c_void, u32) -> *const c_void;
type GhosttyKittyGraphicsImageGetFn =
    unsafe extern "C" fn(*const c_void, c_int, *mut c_void) -> c_int;
type GhosttyPlacementIterNewFn = unsafe extern "C" fn(*const c_void, *mut *mut c_void) -> c_int;
type GhosttyPlacementIterFreeFn = unsafe extern "C" fn(*mut c_void);
type GhosttyPlacementNextFn = unsafe extern "C" fn(*mut c_void) -> bool;
type GhosttyPlacementGetFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int;
type GhosttyPlacementRenderInfoFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    *mut c_void,
    *mut GhosttyKittyGraphicsPlacementRenderInfo,
) -> c_int;
type GhosttyFormatterNewFn = unsafe extern "C" fn(
    *const c_void,
    *mut *mut c_void,
    *mut c_void,
    GhosttyFormatterTerminalOptions,
) -> c_int;
type GhosttyFormatterFormatAllocFn =
    unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut u8, *mut usize) -> c_int;
type GhosttyFormatterFreeFn = unsafe extern "C" fn(*mut c_void);

struct GhosttyVtApi {
    sys_set: GhosttySysSetFn,
    alloc: GhosttyAllocFn,
    free: GhosttyFreeFn,
    terminal_new: GhosttyTerminalNewFn,
    terminal_free: GhosttyTerminalFreeFn,
    terminal_resize: GhosttyTerminalResizeFn,
    terminal_set: GhosttyTerminalSetFn,
    terminal_get: GhosttyTerminalGetFn,
    terminal_vt_write: GhosttyTerminalVtWriteFn,
    kitty_graphics_get: GhosttyKittyGraphicsGetFn,
    kitty_graphics_image: GhosttyKittyGraphicsImageFn,
    kitty_graphics_image_get: GhosttyKittyGraphicsImageGetFn,
    placement_iter_new: GhosttyPlacementIterNewFn,
    placement_iter_free: GhosttyPlacementIterFreeFn,
    placement_next: GhosttyPlacementNextFn,
    placement_get: GhosttyPlacementGetFn,
    placement_render_info: GhosttyPlacementRenderInfoFn,
    formatter_new: GhosttyFormatterNewFn,
    formatter_format_alloc: GhosttyFormatterFormatAllocFn,
    formatter_free: GhosttyFormatterFreeFn,
}

// SAFETY: `GhosttyVtApi` holds only read-only dlsym function pointers resolved once at process init.
unsafe impl Sync for GhosttyVtApi {}
// SAFETY: `GhosttyVtApi` holds only read-only dlsym function pointers resolved once at process init.
unsafe impl Send for GhosttyVtApi {}

static API: OnceLock<GhosttyVtApi> = OnceLock::new();

unsafe extern "C" fn decode_png_callback(
    _userdata: *mut c_void,
    allocator: *const c_void,
    data: *const u8,
    data_len: usize,
    out: *mut GhosttySysImage,
) -> bool {
    if data.is_null() || out.is_null() {
        return false;
    }
    // SAFETY: libghostty-vt passes a valid byte slice of length `data_len`.
    let bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
    let Ok((width, height, rgba)) = microscope_visual::decode_rgba_png(bytes) else {
        return false;
    };
    let Some(api) = API.get() else {
        return false;
    };
    // SAFETY: allocates through the library's own allocator as documented in sys.h.
    let ptr = unsafe { (api.alloc)(allocator, rgba.len()) };
    if ptr.is_null() {
        return false;
    }
    // SAFETY: `ptr` points to `rgba.len()` newly allocated writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(rgba.as_ptr(), ptr, rgba.len());
        (*out).width = width;
        (*out).height = height;
        (*out).data = ptr;
        (*out).data_len = rgba.len();
    }
    true
}

fn load_symbol<T: Copy>(handle: *mut c_void, name: &str) -> T {
    let cname = CString::new(name).expect("valid C symbol name");
    // SAFETY: `handle` is an open dlopen handle and `cname` is NUL-terminated.
    let sym = unsafe { nix::libc::dlsym(handle, cname.as_ptr()) };
    assert!(!sym.is_null(), "missing libghostty-vt symbol `{name}`");
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: `sym` is a valid C function pointer for `name` matching signature `T`.
    unsafe { std::mem::transmute_copy(&sym) }
}

fn api() -> &'static GhosttyVtApi {
    API.get_or_init(|| {
        let lib_path = std::env::var("MICROSCOPE_LIBGHOSTTY_VT").unwrap_or_else(|_| {
            if cfg!(target_os = "macos") {
                "libghostty-vt.dylib".to_owned()
            } else {
                "libghostty-vt.so".to_owned()
            }
        });
        let cpath = CString::new(lib_path.as_str()).expect("valid lib path");
        // SAFETY: loads the pinned Nix libghostty-vt shared library for test execution.
        let handle = unsafe {
            nix::libc::dlopen(cpath.as_ptr(), nix::libc::RTLD_NOW | nix::libc::RTLD_LOCAL)
        };
        if handle.is_null() {
            // SAFETY: dlerror returns a static/thread-local C string describing failure.
            let err = unsafe {
                let p = nix::libc::dlerror();
                if p.is_null() {
                    "unknown dlopen error".to_owned()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            panic!("failed to load libghostty-vt from `{lib_path}`: {err}");
        }

        let loaded = GhosttyVtApi {
            sys_set: load_symbol(handle, "ghostty_sys_set"),
            alloc: load_symbol(handle, "ghostty_alloc"),
            free: load_symbol(handle, "ghostty_free"),
            terminal_new: load_symbol(handle, "ghostty_terminal_new"),
            terminal_free: load_symbol(handle, "ghostty_terminal_free"),
            terminal_resize: load_symbol(handle, "ghostty_terminal_resize"),
            terminal_set: load_symbol(handle, "ghostty_terminal_set"),
            terminal_get: load_symbol(handle, "ghostty_terminal_get"),
            terminal_vt_write: load_symbol(handle, "ghostty_terminal_vt_write"),
            kitty_graphics_get: load_symbol(handle, "ghostty_kitty_graphics_get"),
            kitty_graphics_image: load_symbol(handle, "ghostty_kitty_graphics_image"),
            kitty_graphics_image_get: load_symbol(handle, "ghostty_kitty_graphics_image_get"),
            placement_iter_new: load_symbol(
                handle,
                "ghostty_kitty_graphics_placement_iterator_new",
            ),
            placement_iter_free: load_symbol(
                handle,
                "ghostty_kitty_graphics_placement_iterator_free",
            ),
            placement_next: load_symbol(handle, "ghostty_kitty_graphics_placement_next"),
            placement_get: load_symbol(handle, "ghostty_kitty_graphics_placement_get"),
            placement_render_info: load_symbol(
                handle,
                "ghostty_kitty_graphics_placement_render_info",
            ),
            formatter_new: load_symbol(handle, "ghostty_formatter_terminal_new"),
            formatter_format_alloc: load_symbol(handle, "ghostty_formatter_format_alloc"),
            formatter_free: load_symbol(handle, "ghostty_formatter_free"),
        };

        // SAFETY: installs our process-global PNG decoder callback once at init.
        let rc = unsafe {
            (loaded.sys_set)(
                GHOSTTY_SYS_OPT_DECODE_PNG,
                decode_png_callback as *const c_void,
            )
        };
        assert_eq!(rc, GHOSTTY_SUCCESS, "ghostty_sys_set(DECODE_PNG) failed");
        loaded
    })
}

/// Decoded Kitty graphics placement snapshot extracted from `GhosttyKittyGraphics`.
#[derive(Clone, Debug)]
pub struct KittyPlacement {
    pub image_id: u32,
    pub cols: u32,
    pub rows: u32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct TermCallbackState {
    reply_queue: Vec<u8>,
    reply_log: Vec<u8>,
    cols: u16,
    rows: u16,
    cell_w_px: u32,
    cell_h_px: u32,
    dark: bool,
    silent: bool,
}

unsafe extern "C" fn on_write_pty(
    _term: *mut c_void,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: `userdata` is our pinned `Box<TermCallbackState>`.
    let state = unsafe { &mut *(userdata.cast::<TermCallbackState>()) };
    if state.silent {
        return;
    }
    // SAFETY: `data` points to `len` valid bytes for the duration of the callback.
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    state.reply_queue.extend_from_slice(slice);
    state.reply_log.extend_from_slice(slice);
}

unsafe extern "C" fn on_size_query(
    _term: *mut c_void,
    userdata: *mut c_void,
    out: *mut GhosttySizeReportSize,
) -> bool {
    if userdata.is_null() || out.is_null() {
        return false;
    }
    // SAFETY: `userdata` is our pinned `Box<TermCallbackState>`.
    let state = unsafe { &*(userdata.cast::<TermCallbackState>()) };
    if state.silent {
        return false;
    }
    // SAFETY: `out` is valid writable output storage provided by libghostty-vt.
    unsafe {
        (*out).rows = state.rows;
        (*out).columns = state.cols;
        (*out).cell_width = state.cell_w_px;
        (*out).cell_height = state.cell_h_px;
    }
    true
}

unsafe extern "C" fn on_color_scheme_query(
    _term: *mut c_void,
    userdata: *mut c_void,
    out: *mut c_int,
) -> bool {
    if userdata.is_null() || out.is_null() {
        return false;
    }
    // SAFETY: `userdata` is our pinned `Box<TermCallbackState>`.
    let state = unsafe { &*(userdata.cast::<TermCallbackState>()) };
    if state.silent {
        return false;
    }
    // SAFETY: `out` is valid writable output storage provided by libghostty-vt.
    unsafe {
        *out = if state.dark {
            GHOSTTY_COLOR_SCHEME_DARK
        } else {
            GHOSTTY_COLOR_SCHEME_LIGHT
        };
    }
    true
}

unsafe extern "C" fn on_device_attributes(
    _term: *mut c_void,
    userdata: *mut c_void,
    out: *mut GhosttyDeviceAttributes,
) -> bool {
    if userdata.is_null() || out.is_null() {
        return false;
    }
    // SAFETY: `userdata` is our pinned `Box<TermCallbackState>`.
    let state = unsafe { &*(userdata.cast::<TermCallbackState>()) };
    if state.silent {
        return false;
    }
    // SAFETY: `out` is valid writable output storage provided by libghostty-vt.
    unsafe {
        (*out).primary.conformance_level = 62;
        (*out).primary.features[0] = 22;
        (*out).primary.num_features = 1;
        (*out).secondary.device_type = 1;
        (*out).secondary.firmware_version = 10;
        (*out).secondary.rom_cartridge = 0;
        (*out).tertiary.unit_id = 0;
    }
    true
}

/// Real POSIX PTY + `libghostty-vt` headless terminal driver for zero-sleep E2E UAT.
pub struct HeadlessTerm {
    term: *mut c_void,
    cb_state: Box<TermCallbackState>,
    master: OwnedFd,
    slave_keepalive: OwnedFd,
    slave_path: CString,
    raw_output: Vec<u8>,
}

impl HeadlessTerm {
    pub fn new(cols: u16, rows: u16, cell_px_x: u32, cell_px_y: u32, dark: bool) -> Self {
        Self::create(cols, rows, cell_px_x, cell_px_y, dark, false, false)
    }

    pub fn silent(cols: u16, rows: u16, cell_px_x: u32, cell_px_y: u32) -> Self {
        Self::create(cols, rows, cell_px_x, cell_px_y, true, true, false)
    }

    pub fn refusing(cols: u16, rows: u16, cell_px_x: u32, cell_px_y: u32) -> Self {
        Self::create(cols, rows, cell_px_x, cell_px_y, true, false, true)
    }

    fn create(
        cols: u16,
        rows: u16,
        cell_px_x: u32,
        cell_px_y: u32,
        dark: bool,
        silent: bool,
        refuse_kitty: bool,
    ) -> Self {
        let api = api();
        let (master, slave, slave_path) =
            open_posix_pty(cols, rows, cell_px_x, cell_px_y).expect("open POSIX PTY pair");

        let mut term: *mut c_void = ptr::null_mut();
        // SAFETY: creates a new libghostty-vt terminal instance with default allocator.
        let rc = unsafe { (api.terminal_new)(ptr::null(), &raw mut term, cols, rows) };
        assert_eq!(rc, GHOSTTY_SUCCESS, "ghostty_terminal_new failed");
        assert!(!term.is_null());

        // SAFETY: configures pixel cell geometry for Kitty graphics placement calculations.
        let rc = unsafe { (api.terminal_resize)(term, cols, rows, cell_px_x, cell_px_y) };
        assert_eq!(rc, GHOSTTY_SUCCESS, "ghostty_terminal_resize failed");

        let mut cb_state = Box::new(TermCallbackState {
            reply_queue: Vec::new(),
            reply_log: Vec::new(),
            cols,
            rows,
            cell_w_px: cell_px_x,
            cell_h_px: cell_px_y,
            dark,
            silent,
        });
        let userdata = (&raw mut *cb_state).cast::<c_void>();

        let storage_limit: u64 = if silent || refuse_kitty {
            0
        } else {
            64 * 1024 * 1024
        };
        // SAFETY: registers userdata, callbacks, and Kitty storage limit on `term`.
        unsafe {
            assert_eq!(
                (api.terminal_set)(term, GHOSTTY_TERMINAL_OPT_USERDATA, userdata),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.terminal_set)(
                    term,
                    GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                    on_write_pty as *const c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.terminal_set)(
                    term,
                    GHOSTTY_TERMINAL_OPT_SIZE,
                    on_size_query as *const c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.terminal_set)(
                    term,
                    GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    on_color_scheme_query as *const c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.terminal_set)(
                    term,
                    GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES,
                    on_device_attributes as *const c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.terminal_set)(
                    term,
                    GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                    (&raw const storage_limit).cast::<c_void>()
                ),
                GHOSTTY_SUCCESS
            );
        }

        Self {
            term,
            cb_state,
            master,
            slave_keepalive: slave,
            slave_path,
            raw_output: Vec::new(),
        }
    }

    /// Reopens a fresh slave fd (needed on macOS after a previous session leader exits).
    pub fn reopen_slave(&mut self) -> io::Result<()> {
        // SAFETY: `self.slave_path` is a valid NUL-terminated pts path.
        let raw = unsafe {
            nix::libc::open(
                self.slave_path.as_ptr(),
                nix::libc::O_RDWR | nix::libc::O_NOCTTY,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly opened valid file descriptor.
        unsafe {
            let _ = nix::libc::fcntl(raw, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC);
            self.slave_keepalive = OwnedFd::from_raw_fd(raw);
        }
        Ok(())
    }

    /// Reads the current `Termios` configuration of the PTY via the master fd
    /// (which remains valid on macOS even after a session leader exits).
    pub fn slave_termios(&self) -> Termios {
        termios::tcgetattr(self.master.as_fd()).expect("tcgetattr pty master")
    }

    /// Spawns `program` attached to this PTY as its controlling terminal.
    ///
    /// When `backgrounded` is `true`, the child is placed in a separate non-foreground
    /// process group so `tcgetpgrp(tty) != getpgrp()` (verifying zero `SIGTTOU`).
    pub fn spawn(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        backgrounded: bool,
    ) -> io::Result<Child> {
        let slave_fd = self.slave_keepalive.as_raw_fd();
        let slave_in = self.slave_keepalive.try_clone()?;
        let slave_out = self.slave_keepalive.try_clone()?;
        let slave_err = self.slave_keepalive.try_clone()?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        // SAFETY: `pre_exec` runs async-signal-safe `setsid`, `TIOCSCTTY`, and optional
        // foreground pgrp reassignment before `exec`.
        unsafe {
            cmd.pre_exec(move || {
                if backgrounded {
                    // Put child in its own process group without taking foreground ownership
                    // of the PTY so tcgetpgrp(tty) != getpgrp().
                    let _ = nix::libc::setpgid(0, 0);
                } else {
                    let _ = nix::libc::setsid();
                    #[cfg(target_os = "macos")]
                    let tiocsctty = nix::libc::c_ulong::from(nix::libc::TIOCSCTTY);
                    #[cfg(not(target_os = "macos"))]
                    let tiocsctty = nix::libc::TIOCSCTTY;
                    let _ = nix::libc::ioctl(slave_fd, tiocsctty, 0 as c_int);
                }
                Ok(())
            });
        }
        cmd.spawn()
    }

    /// Spawns `program` in a genuine background process group of a controlling PTY
    /// session (`tcgetpgrp(tty) == leader_pgrp != child_pgrp`).
    ///
    /// Uses pinned `python3` as the foreground session leader (`setsid` + `TIOCSCTTY`),
    /// which spawns `program` in a distinct background process group (`setpgid(0, 0)`)
    /// of the SAME controlling session and waits with `WUNTRACED` so an unguarded
    /// `tcsetattr` causing `SIGTTOU` fails immediately with `128 + SIGTTOU`.
    pub fn spawn_backgrounded_in_session(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<Child> {
        const LEADER_SCRIPT: &str = r"
import fcntl, os, signal, subprocess, sys, termios
os.setsid()
fcntl.ioctl(0, termios.TIOCSCTTY, 0)
p = subprocess.Popen(sys.argv[1:], preexec_fn=lambda: os.setpgid(0, 0))
_, st = os.waitpid(p.pid, os.WUNTRACED)
if os.WIFSTOPPED(st):
    os.kill(p.pid, signal.SIGKILL)
    sys.exit(128 + os.WSTOPSIG(st))
sys.exit(os.WEXITSTATUS(st) if os.WIFEXITED(st) else 128 + os.WTERMSIG(st))
";
        let slave_in = self.slave_keepalive.try_clone()?;
        let slave_out = self.slave_keepalive.try_clone()?;
        let slave_err = self.slave_keepalive.try_clone()?;

        let mut cmd = Command::new("python3");
        cmd.arg("-c")
            .arg(LEADER_SCRIPT)
            .arg(program)
            .args(args)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        cmd.spawn()
    }

    /// Feeds raw bytes directly into the virtual terminal state (e.g., to position
    /// the cursor at the bottom row before spawning a child).
    pub fn feed_vt(&mut self, bytes: &[u8]) {
        // SAFETY: `self.term` is valid and `bytes` is readable.
        unsafe {
            (api().terminal_vt_write)(self.term, bytes.as_ptr(), bytes.len());
        }
    }

    /// Writes bytes directly to the PTY master (simulating user keyboard/mouse input).
    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        write_all_fd(self.master.as_raw_fd(), bytes)
    }

    /// Pumps available PTY master bytes into `libghostty-vt` and flushes any terminal
    /// replies back to the master fd. Returns `true` if bytes were read.
    pub fn pump_once(&mut self, timeout: Duration) -> io::Result<bool> {
        let ms = u16::try_from(timeout.as_millis()).unwrap_or(u16::MAX);
        let mut fds = [PollFd::new(self.master.as_fd(), PollFlags::POLLIN)];
        let n = match nix::poll::poll(&mut fds, PollTimeout::from(ms)) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => return Ok(false),
            Err(e) => return Err(io::Error::from(e)),
        };
        if n == 0 {
            return Ok(false);
        }
        let revents = fds[0].revents().unwrap_or(PollFlags::empty());
        if !revents.contains(PollFlags::POLLIN) {
            return Ok(false);
        }

        let mut buf = [0u8; 16_384];
        let read_n = match nix::unistd::read(self.master.as_fd(), &mut buf) {
            Ok(0) | Err(nix::errno::Errno::EIO | nix::errno::Errno::EAGAIN) => return Ok(false),
            Ok(k) => k,
            Err(e) => return Err(io::Error::from(e)),
        };

        self.raw_output.extend_from_slice(&buf[..read_n]);
        // SAFETY: `self.term` is a valid terminal handle and `buf[..read_n]` is readable.
        unsafe {
            (api().terminal_vt_write)(self.term, buf.as_ptr(), read_n);
        }
        if !self.cb_state.reply_queue.is_empty() {
            let reply = std::mem::take(&mut self.cb_state.reply_queue);
            let _ = write_all_fd(self.master.as_raw_fd(), &reply);
        }
        Ok(true)
    }

    /// Zero-sleep wait loop: pumps the PTY master fd via `poll()` until `child` exits
    /// and all remaining buffered PTY output has been drained.
    pub fn wait_for_exit(&mut self, child: &mut Child, deadline: Duration) -> ExitStatus {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                break status;
            }
            let remaining = deadline.saturating_sub(start.elapsed());
            assert!(
                !remaining.is_zero(),
                "child timed out after {deadline:?}; screen:\n{}",
                self.screen_text()
            );
            let _ = self.pump_once(remaining.min(Duration::from_millis(25)));
        };
        // Drain any remaining bytes buffered in the PTY kernel queue after child exit.
        while self.pump_once(Duration::from_millis(5)).unwrap_or(false) {}
        status
    }

    /// Returns the monotonic `GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION` counter.
    pub fn kitty_generation(&self) -> u64 {
        let api = api();
        let mut gfx: *mut c_void = ptr::null_mut();
        // SAFETY: queries borrowed KittyGraphics handle from `self.term`.
        let rc = unsafe {
            (api.terminal_get)(
                self.term,
                GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&raw mut gfx).cast::<c_void>(),
            )
        };
        if rc != GHOSTTY_SUCCESS || gfx.is_null() {
            return 0;
        }
        let mut generation: u64 = 0;
        // SAFETY: reads uint64_t generation stamp from `gfx`.
        let rc = unsafe {
            (api.kitty_graphics_get)(
                gfx,
                GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,
                (&raw mut generation).cast::<c_void>(),
            )
        };
        if rc == GHOSTTY_SUCCESS { generation } else { 0 }
    }

    /// Extracts all active Kitty graphics placements along with their decoded RGBA8 pixels.
    pub fn placements(&self) -> Vec<KittyPlacement> {
        let api = api();
        let mut gfx: *mut c_void = ptr::null_mut();
        // SAFETY: queries borrowed KittyGraphics handle from `self.term`.
        let rc = unsafe {
            (api.terminal_get)(
                self.term,
                GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&raw mut gfx).cast::<c_void>(),
            )
        };
        if rc != GHOSTTY_SUCCESS || gfx.is_null() {
            return Vec::new();
        }

        let mut iter: *mut c_void = ptr::null_mut();
        // SAFETY: creates and populates placement iterator.
        unsafe {
            assert_eq!(
                (api.placement_iter_new)(ptr::null(), &raw mut iter),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                (api.kitty_graphics_get)(
                    gfx,
                    GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR,
                    (&raw mut iter).cast::<c_void>(),
                ),
                GHOSTTY_SUCCESS
            );
        }

        let mut out = Vec::new();
        // SAFETY: iterates placements and copies decoded RGBA8 image bytes before freeing iterator.
        unsafe {
            while (api.placement_next)(iter) {
                if let Some(p) = read_placement(api, self.term, gfx, iter) {
                    out.push(p);
                }
            }
            (api.placement_iter_free)(iter);
        }
        out
    }

    /// Returns 0-indexed `(cursor_x, cursor_y)`.
    pub fn cursor_pos(&self) -> (u16, u16) {
        let api = api();
        let mut x: u16 = 0;
        let mut y: u16 = 0;
        // SAFETY: reads u16 cursor coordinates from `self.term`.
        unsafe {
            let _ = (api.terminal_get)(
                self.term,
                GHOSTTY_TERMINAL_DATA_CURSOR_X,
                (&raw mut x).cast::<c_void>(),
            );
            let _ = (api.terminal_get)(
                self.term,
                GHOSTTY_TERMINAL_DATA_CURSOR_Y,
                (&raw mut y).cast::<c_void>(),
            );
        }
        (x, y)
    }

    /// Returns `true` if the terminal is currently on the primary screen (not alt-screen).
    pub fn is_primary_screen(&self) -> bool {
        let api = api();
        let mut screen: c_int = 0;
        // SAFETY: reads GhosttyTerminalScreen enum from `self.term`.
        unsafe {
            let _ = (api.terminal_get)(
                self.term,
                GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&raw mut screen).cast::<c_void>(),
            );
        }
        screen == 0
    }

    /// Formats the active screen as plain UTF-8 text via `ghostty_formatter_format_alloc`.
    pub fn screen_text(&self) -> String {
        let api = api();
        let opts = GhosttyFormatterTerminalOptions {
            size: std::mem::size_of::<GhosttyFormatterTerminalOptions>(),
            emit: GHOSTTY_FORMATTER_FORMAT_PLAIN,
            unwrap: false,
            trim: true,
            extra: GhosttyFormatterTerminalExtra {
                size: std::mem::size_of::<GhosttyFormatterTerminalExtra>(),
                palette: false,
                modes: false,
                scrolling_region: false,
                tabstops: false,
                pwd: false,
                keyboard: false,
                screen: GhosttyFormatterScreenExtra {
                    size: std::mem::size_of::<GhosttyFormatterScreenExtra>(),
                    cursor: false,
                    style: false,
                    hyperlink: false,
                    protection: false,
                    kitty_keyboard: false,
                    charsets: false,
                },
            },
            selection: ptr::null(),
        };
        let mut formatter: *mut c_void = ptr::null_mut();
        // SAFETY: creates formatter, formats to heap buffer, copies UTF-8, and frees both.
        unsafe {
            assert_eq!(
                (api.formatter_new)(ptr::null(), &raw mut formatter, self.term, opts),
                GHOSTTY_SUCCESS
            );
            let mut out_ptr: *mut u8 = ptr::null_mut();
            let mut out_len: usize = 0;
            assert_eq!(
                (api.formatter_format_alloc)(
                    formatter,
                    ptr::null(),
                    &raw mut out_ptr,
                    &raw mut out_len
                ),
                GHOSTTY_SUCCESS
            );
            let text = if !out_ptr.is_null() && out_len > 0 {
                let bytes = std::slice::from_raw_parts(out_ptr, out_len);
                let s = String::from_utf8_lossy(bytes).into_owned();
                (api.free)(ptr::null(), out_ptr, out_len);
                s
            } else {
                String::new()
            };
            (api.formatter_free)(formatter);
            text
        }
    }

    pub fn raw_output(&self) -> &[u8] {
        &self.raw_output
    }

    pub fn reply_log(&self) -> &[u8] {
        &self.cb_state.reply_log
    }
}

impl Drop for HeadlessTerm {
    fn drop(&mut self) {
        if !self.term.is_null() {
            // SAFETY: frees the owned libghostty-vt terminal handle.
            unsafe {
                (api().terminal_free)(self.term);
            }
            self.term = ptr::null_mut();
        }
    }
}

fn open_posix_pty(
    cols: u16,
    rows: u16,
    cell_px_x: u32,
    cell_px_y: u32,
) -> io::Result<(OwnedFd, OwnedFd, CString)> {
    // SAFETY: standard POSIX PTY master/slave creation.
    unsafe {
        let master_raw = nix::libc::posix_openpt(nix::libc::O_RDWR | nix::libc::O_NOCTTY);
        if master_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = OwnedFd::from_raw_fd(master_raw);
        let _ = nix::libc::fcntl(master_raw, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC);
        if nix::libc::grantpt(master_raw) != 0 || nix::libc::unlockpt(master_raw) != 0 {
            return Err(io::Error::last_os_error());
        }
        let name_ptr = nix::libc::ptsname(master_raw);
        if name_ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let slave_path = CStr::from_ptr(name_ptr).to_owned();
        let slave_raw =
            nix::libc::open(slave_path.as_ptr(), nix::libc::O_RDWR | nix::libc::O_NOCTTY);
        if slave_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = OwnedFd::from_raw_fd(slave_raw);
        let _ = nix::libc::fcntl(slave_raw, nix::libc::F_SETFD, nix::libc::FD_CLOEXEC);

        let ws = nix::libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: u16::try_from(u32::from(cols).saturating_mul(cell_px_x)).unwrap_or(u16::MAX),
            ws_ypixel: u16::try_from(u32::from(rows).saturating_mul(cell_px_y)).unwrap_or(u16::MAX),
        };
        let _ = nix::libc::ioctl(master_raw, nix::libc::TIOCSWINSZ, &raw const ws);
        Ok((master, slave, slave_path))
    }
}

unsafe fn read_placement(
    api: &GhosttyVtApi,
    term: *mut c_void,
    gfx: *mut c_void,
    iter: *mut c_void,
) -> Option<KittyPlacement> {
    let mut image_id: u32 = 0;
    let mut cols: u32 = 0;
    let mut rows: u32 = 0;
    // SAFETY: caller guarantees valid `term`, `gfx`, and `iter` pointers positioned on an item.
    unsafe {
        let _ = (api.placement_get)(
            iter,
            GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IMAGE_ID,
            (&raw mut image_id).cast::<c_void>(),
        );
        let _ = (api.placement_get)(
            iter,
            GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_COLUMNS,
            (&raw mut cols).cast::<c_void>(),
        );
        let _ = (api.placement_get)(
            iter,
            GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_ROWS,
            (&raw mut rows).cast::<c_void>(),
        );

        let img = (api.kitty_graphics_image)(gfx, image_id);
        if img.is_null() {
            return None;
        }
        let mut width: u32 = 0;
        let mut height: u32 = 0;
        let mut data_ptr: *const u8 = ptr::null();
        let mut data_len: usize = 0;
        let _ = (api.kitty_graphics_image_get)(
            img,
            GHOSTTY_KITTY_IMAGE_DATA_WIDTH,
            (&raw mut width).cast::<c_void>(),
        );
        let _ = (api.kitty_graphics_image_get)(
            img,
            GHOSTTY_KITTY_IMAGE_DATA_HEIGHT,
            (&raw mut height).cast::<c_void>(),
        );
        let _ = (api.kitty_graphics_image_get)(
            img,
            GHOSTTY_KITTY_IMAGE_DATA_DATA_PTR,
            (&raw mut data_ptr).cast::<c_void>(),
        );
        let _ = (api.kitty_graphics_image_get)(
            img,
            GHOSTTY_KITTY_IMAGE_DATA_DATA_LEN,
            (&raw mut data_len).cast::<c_void>(),
        );

        let mut info = GhosttyKittyGraphicsPlacementRenderInfo {
            size: std::mem::size_of::<GhosttyKittyGraphicsPlacementRenderInfo>(),
            pixel_width: 0,
            pixel_height: 0,
            grid_cols: 0,
            grid_rows: 0,
            viewport_col: 0,
            viewport_row: 0,
            viewport_visible: false,
            source_x: 0,
            source_y: 0,
            source_width: 0,
            source_height: 0,
        };
        let _ = (api.placement_render_info)(iter, img, term, &raw mut info);

        let rgba = if !data_ptr.is_null() && data_len > 0 {
            std::slice::from_raw_parts(data_ptr, data_len).to_vec()
        } else {
            Vec::new()
        };
        Some(KittyPlacement {
            image_id,
            cols: if info.grid_cols > 0 {
                info.grid_cols
            } else {
                cols
            },
            rows: if info.grid_rows > 0 {
                info.grid_rows
            } else {
                rows
            },
            viewport_col: info.viewport_col,
            viewport_row: info.viewport_row,
            width,
            height,
            rgba,
        })
    }
}

fn write_all_fd(fd: c_int, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `fd` is a valid PTY master descriptor and `bytes` is readable.
        let n = unsafe { nix::libc::write(fd, bytes.as_ptr().cast::<c_void>(), bytes.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        bytes = &bytes[n.cast_unsigned()..];
    }
    Ok(())
}

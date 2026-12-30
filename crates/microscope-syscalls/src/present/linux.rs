//! Linux signal numbers referenced by kernel struct formatters.
//! The browser build has no libc to ask, so they are spelled out here and
//! verified against `nix::libc` in native Linux x86-64 tests.

macro_rules! constants {
    ($($name:ident: $ty:ty = $value:expr;)*) => {
        $(pub const $name: $ty = $value;)*

        #[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
        #[test]
        fn constants_match_libc() {
            $(assert_eq!($name, nix::libc::$name, stringify!($name));)*
        }
    };
}

constants! {
    AT_FDCWD: i32 = -100;
    SIGBUS: i32 = 7;
    SIGCHLD: i32 = 17;
    SIGFPE: i32 = 8;
    SIGILL: i32 = 4;
    SIGPOLL: i32 = 29;
    SIGSEGV: i32 = 11;
    SIGSYS: i32 = 31;
    SIGTRAP: i32 = 5;
}

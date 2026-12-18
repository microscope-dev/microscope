#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

#[global_allocator]
static ALLOCATOR: microscope::timings::alloc::Counting<microscope::timings::alloc::Selected> =
    microscope::timings::alloc::selected();

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        microscope_cli::main_with_agent(microscope_agent::main)
    }
    #[cfg(not(target_os = "linux"))]
    {
        microscope_cli::main()
    }
}

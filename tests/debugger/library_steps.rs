//! Steps pass over a language's standard library and stop in what it calls back.

use microscope::{StepKind, StopReason};

use crate::support::{Scenario, source_line};

async fn steps_pass_over_the_library(source: &str, build: &str, folded: &[&str]) {
    Scenario::launch(&format!("library-{build}"))
        .steps_stop_only_in(&format!("tests/fixtures/{source}"), folded)
        .await;
}

#[tokio::test]
async fn steps_pass_over_gccs_library() {
    let folded = ["function pointer", "lambda", "last"];
    for (build, folded) in [("cpp-gcc-o0", &[][..]), ("cpp-gcc-o2", &folded)] {
        steps_pass_over_the_library("cpp/library.cpp", build, folded).await;
    }
}

#[tokio::test]
async fn steps_pass_over_the_library_in_clangs_code() {
    steps_pass_over_the_library("cpp/library.cpp", "cpp-clang-o2", &[]).await;
}

#[tokio::test]
async fn steps_pass_over_libcxx() {
    steps_pass_over_the_library("cpp/library.cpp", "cpp-libcxx-o0", &[]).await;
}

#[tokio::test]
async fn steps_pass_over_zigs_library() {
    let folded = ["hash", "comparison"];
    for (build, folded) in [
        ("zig-o0", &[][..]),
        ("zig-o2", &folded),
        ("zig-self-hosted", &[]),
    ] {
        steps_pass_over_the_library("zig/library.zig", build, folded).await;
    }
}

#[tokio::test]
async fn steps_pass_over_odins_library() {
    for build in ["odin-o0", "odin-o2"] {
        steps_pass_over_the_library("odin/library.odin", build, &[]).await;
    }
}

#[tokio::test]
async fn steps_pass_over_ds_library() {
    // The vectorized loop with `map` in it does not run for so few numbers.
    for (build, folded) in [("d-o0", &[][..]), ("d-o2", &["map"])] {
        steps_pass_over_the_library("d/library.d", build, folded).await;
    }
}

#[tokio::test]
async fn steps_pass_over_nims_library() {
    for build in ["nim-gcc-o0", "nim-clang-o2"] {
        steps_pass_over_the_library("nim/library.nim", build, &[]).await;
    }
}

#[tokio::test]
async fn steps_pass_over_adas_library() {
    for (build, folded) in [("ada-o0", &[][..]), ("ada-o2", &["operator", "comparison"])] {
        steps_pass_over_the_library("ada/library.adb", build, folded).await;
    }
}

/// `step` goes to the next call of a comparison. The others are the way out.
#[tokio::test]
async fn next_and_finish_leave_the_library_with_the_callback() {
    let source = "tests/fixtures/cpp/library.cpp";
    let comparison = source_line(source, "INTO: lambda");
    let after = source_line(source, "std::map<Point");
    for fixture in ["library-cpp-gcc-o0", "library-cpp-clang-o2"] {
        for kind in [StepKind::OverSource, StepKind::Out] {
            let mut scenario = Scenario::launch(fixture);
            let breakpoint = scenario.add_source_breakpoint(source, comparison).await;
            let reason = scenario.run_to_stop().await;
            assert!(matches!(reason, StopReason::Breakpoint { .. }));
            scenario.remove_breakpoint(breakpoint.id).await;

            let mut lines = vec![comparison];
            while lines.last() != Some(&after) {
                let reason = scenario.step_to_stop(kind).await;
                assert_eq!(reason, StopReason::Step { kind }, "{fixture}: {lines:?}");
                let location = scenario
                    .operation("location", scenario.handle().current_location())
                    .await;
                let line = location.image.source.expect("a line").line.get();
                assert!(
                    (comparison..=after).contains(&line) && lines.len() < 4,
                    "{fixture}: {line} after {lines:?}"
                );
                lines.push(line);
            }

            scenario.shutdown().await;
        }
    }
}

//! Steps pass over Go's standard library and stop in what it calls back.

#[tokio::test]
async fn steps_stop_only_in_the_program_from_its_first_line_to_its_end() {
    for fixture in ["library-go-o0", "library-go-o2", "library-go-trimpath"] {
        crate::invariants::checked(fixture)
            .steps_stop_only_in("tests/fixtures/go/library/main.go", &[])
            .await;
    }
}

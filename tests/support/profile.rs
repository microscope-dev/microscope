use std::collections::BTreeMap;

use microscope::profiler::{GapReason, Granularity, Look, Profile, Query, SampledStack, Source};

pub fn paths_with(
    profile: &Profile,
    query: &Query,
    mut map_name: impl FnMut(String) -> String,
) -> BTreeMap<Vec<String>, u64> {
    let keys = profile.keys(Granularity::Line);
    let tree = keys.aggregate(query);

    (0..tree.len())
        .filter(|node| tree.own[*node] > 0)
        .map(|node| {
            let mut path = Vec::new();
            let mut at = u32::try_from(node).expect("a node");
            while let Some(&key) = tree.key.get(at as usize) {
                path.push(map_name(keys.name(key)));
                at = tree.parent[at as usize];
            }

            path.reverse();
            (path, tree.own[node])
        })
        .collect()
}

pub fn paths(profile: &Profile, source: Source, look: Look) -> BTreeMap<Vec<String>, u64> {
    paths_with(
        profile,
        &Query {
            source,
            look,
            ..Query::default()
        },
        |name| name,
    )
}

pub fn accounted(profile: &Profile, calls: u64) -> Vec<SampledStack> {
    let stacks = profile.stacks();
    let context = context(profile);
    assert_eq!(profile.counted(), calls, "every call is counted: {context}");
    assert_eq!(
        stacks.len() as u64 + profile.lost_samples(),
        calls,
        "every call is a sample or counted lost: {context}"
    );
    assert_loss_explained(profile);

    stacks
}

pub fn assert_loss_explained(profile: &Profile) {
    let lost = profile.lost_samples() + profile.lost_records();
    assert!(
        lost == 0
            || profile.setting("ring warning").is_some()
            || !profile.paused(GapReason::Behind).is_empty(),
        "records were lost with full rings and the reader keeping up: {}",
        context(profile)
    );
}

fn context(profile: &Profile) -> String {
    format!(
        "counted {}, kept {}, lost {} samples and {} other records; \
         rings of {} pages, {} asked{}; {} spans behind",
        profile.counted(),
        profile.samples(),
        profile.lost_samples(),
        profile.lost_records(),
        profile.setting("ring pages").unwrap_or("?"),
        profile.setting("requested ring pages").unwrap_or("?"),
        profile
            .setting("ring warning")
            .map_or_else(String::new, |warning| format!(" ({warning})")),
        profile.paused(GapReason::Behind).len(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Snapshotting {
    Stopped(std::time::Duration),

    Live(std::time::Duration),
}

impl Snapshotting {
    pub fn options(self) -> microscope::profiler::RecordOptions {
        use microscope::profiler::{RecordOptions, Stopping, Walk};

        let (every, stopping) = match self {
            Self::Stopped(every) => (every, Stopping::Allowed),
            Self::Live(every) => (every, Stopping::Never),
        };
        RecordOptions {
            snapshots: Some(every),
            stopping,
            walk: Walk::Never,
            ..RecordOptions::default()
        }
    }
}

use super::*;

type Sample = (u32, i64, u64, u32);

fn labeled(spans: &[(u32, i64, i64, u32)], samples: &[Sample]) -> Capture {
    labeled_off(spans, samples, &[])
}

type Off = (u32, i64, u64, bool);

fn labeled_off(spans: &[(u32, i64, i64, u32)], samples: &[Sample], off: &[Off]) -> Capture {
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", None, [0; 16], 0);
    let frame = builder.frame(FrameKind::Native, module, 0x10, 0);
    builder.symbolize(frame, module, &[line("a")]);
    let stack = builder.stack(&[frame]);
    let threads = [
        builder.thread(Pid::new(1), Tid::new(1), 0),
        builder.thread(Pid::new(1), Tid::new(2), 0),
    ];

    let tasks: Vec<u32> = (1..=3)
        .map(|number| builder.task("goroutine", number, 0))
        .collect();
    builder.describe_task(tasks[1], NONE, Some("phase=spin"));

    let site = builder.site(
        "route",
        "app.rs",
        1,
        module,
        microscope_probes::abi::SITE_LABEL,
    );

    for &(thread, start, length, value) in spans {
        let value = builder.string(&format!("v{value}"));
        builder.zone(
            threads[thread as usize],
            crate::capture::records::Zone {
                start,
                end: (start + length),
                site,
                flags: 0,
                value,
            },
        );
    }

    for &(thread, time, weight, task) in samples {
        builder.sample(
            threads[thread as usize],
            time,
            weight,
            stack,
            task_row(task),
        );
    }

    for &(thread, time, duration, preempted) in off {
        builder.off_cpu(threads[thread as usize], time, duration, preempted, 0);
    }

    builder.finish()
}

fn samples_carry_the_open_labels(
    spans: &[(u32, i64, i64, u32)],
    samples: &[Sample],
    wanted: u32,
) -> Result<(), TestCaseError> {
    let capture = labeled(spans, samples);
    let keys = Keys::new(&capture, Granularity::Function);

    let route = |&(thread, time, _, _): &Sample| {
        spans
            .iter()
            .enumerate()
            .filter(|(_, (on, start, length, _))| {
                *on == thread && *start <= time && time < start + length
            })
            .max_by_key(|(order, (_, start, length, _))| {
                (
                    *start,
                    std::cmp::Reverse(*length),
                    std::cmp::Reverse(*order),
                )
            })
            .map(|(_, (_, _, _, value))| *value)
    };

    let carries = |sample: &Sample, value: u32| {
        spans.iter().any(|(on, start, length, carried)| {
            *on == sample.0 && *start <= sample.1 && sample.1 < start + length && *carried == value
        })
    };

    let weight = |keep: &dyn Fn(&Sample) -> bool| -> u64 {
        samples
            .iter()
            .filter(|sample| keep(sample))
            .map(|sample| sample.2)
            .sum()
    };

    let query = |labels: Vec<(&str, String)>, by: Option<&str>| Query {
        labels: labels
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
        by_label: by.map(str::to_owned),
        ..Query::default()
    };

    let routed = keys.aggregate(&query(vec![("route", format!("v{wanted}"))], None));
    prop_assert_eq!(routed.weight, weight(&|sample| carries(sample, wanted)));
    let spun = keys.aggregate(&query(vec![("phase", "spin".to_owned())], None));
    prop_assert_eq!(spun.weight, weight(&|sample| sample.3 == 1));
    let by = keys.aggregate(&query(Vec::new(), Some("route")));
    let mut roots = BTreeMap::new();

    for node in (0..by.len()).filter(|&node| by.depth[node] == 0) {
        roots.insert(keys.name(by.key[node]), by.total[node]);
    }

    let mut expected = BTreeMap::new();

    for sample in samples {
        let name = route(sample).map_or_else(
            || "[no route]".to_owned(),
            |value| format!("route=v{value}"),
        );
        *expected.entry(name).or_insert(0) += sample.2;
    }

    if spans.is_empty() {
        expected = expected
            .into_values()
            .map(|weight| ("[no such label]".to_owned(), weight))
            .collect();
    }

    prop_assert_eq!(roots, expected);
    Ok(())
}

#[test]
fn of_two_alike_spans_the_first_recorded_is_innermost() {
    samples_carry_the_open_labels(&[(1, 35, 27, 0), (1, 35, 27, 1)], &[(1, 35, 1, 0)], 0).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn samples_carry_the_labels_open_on_their_thread_and_their_tasks(
        spans in proptest::collection::vec((0..2_u32, 0..100_i64, 0..50_i64, 0..3_u32), 0..12),
        samples in proptest::collection::vec((0..2_u32, 0..160_i64, 1..5_u64, 0..4_u32), 0..40),
        wanted in 0..3_u32,
    ) {
        samples_carry_the_open_labels(&spans, &samples, wanted)?;
    }

    #[test]
    fn a_scope_keeps_the_samples_inside_its_zones_and_nowhere_else(
        spans in proptest::collection::vec((0..2_u32, 0..100_i64, 0..50_i64, 0..3_u32), 0..12),
        samples in proptest::collection::vec((0..2_u32, 0..160_i64, 1..5_u64, 0..4_u32), 0..40),
        band in proptest::option::of((0..40_u64, 0..40_u64)),
        outside: bool,
    ) {
        let band = band.map(|(low, more)| (low, low + more));
        a_scope_keeps_the_samples_inside_its_zones(&spans, &samples, band, outside)?;
    }

    /// A track's blocks draw every zone in the range once, fold only zones
    /// narrower than the fold, and never overlap in a row; a zone drawn
    /// alone is one that was recorded, below every zone it begins inside,
    /// however the zones cross.
    /// However zones fold, a thread's blocks hold exactly the time its
    /// zones in the range cover, and of that, exactly the time it spent
    /// blocked and preempted.
    #[test]
    fn zone_blocks_hold_their_zones_time_off_the_cpu(
        spans in proptest::collection::vec((0..2_u32, 0..400_i64, 0..60_i64, 0..3_u32), 0..30),
        gaps in proptest::collection::vec((0..2_u32, 0..40_i64, 1..40_u64, any::<bool>()), 0..30),
        range in (0..300_i64, 1..300_i64),
        fold in 1..40_i64,
    ) {
        let mut at = [0_i64; 2];
        let off: Vec<Off> = gaps
            .iter()
            .map(|&(thread, gap, length, preempted)| {
                let time = at[thread as usize] + gap;
                at[thread as usize] = time + length.cast_signed();
                (thread, time, length, preempted)
            })
            .collect();
        let capture = labeled_off(&spans, &[], &off);
        let range = (range.0, range.0 + range.1);
        let blocks = zone_blocks(&capture, range, None, fold, None);

        let mut drawn: BTreeMap<u32, (i64, i64, i64)> = BTreeMap::new();
        for block in &blocks {
            prop_assert!(block.blocked + block.preempted <= block.covered, "{:?}", block);
            let totals = drawn.entry(block.thread).or_default();
            *totals = (totals.0 + block.covered, totals.1 + block.blocked, totals.2 + block.preempted);
        }

        let mut expected: BTreeMap<u32, (i64, i64, i64)> = BTreeMap::new();
        for &(thread, start, length, _) in &spans {
            if start + length > range.0 && start < range.1 {
                let totals = expected.entry(thread).or_default();
                totals.0 += length;
                for &(on, time, duration, preempted) in &off {
                    let overlap = ((time + duration.cast_signed()).min(start + length) - time.max(start)).max(0);
                    if on == thread && preempted {
                        totals.2 += overlap;
                    } else if on == thread {
                        totals.1 += overlap;
                    }
                }
            }
        }

        let rows: BTreeMap<u32, (i64, i64, i64)> = drawn
            .into_iter()
            .map(|(row, totals)| (capture.threads.tid[row as usize] - 1, totals))
            .collect();
        prop_assert_eq!(rows, expected);
    }

    /// A run never mixes chosen zones with others, so the chosen ones are
    /// marked at every width: the blocks marked hold exactly the zones of a
    /// length in the band, and the rest exactly the others.
    #[test]
    fn zone_blocks_fold_chosen_zones_only_with_each_other(
        spans in proptest::collection::vec((0..2_u32, 0..400_i64, 0..60_i64, 0..3_u32), 0..40),
        range in (0..300_i64, 1..300_i64),
        fold in 1..400_i64,
        band in (0..60_u64, 0..60_u64),
    ) {
        let capture = labeled(&spans, &[]);
        let range = (range.0, range.0 + range.1);
        let band = (band.0.min(band.1), band.0.max(band.1));
        let sites = sites_named(&capture, "route");
        let chosen = ChosenZones { sites: &sites, band: Some(band) };
        let blocks = zone_blocks(&capture, range, None, fold, Some(chosen));

        let marked: u32 = blocks.iter().filter(|block| block.chosen).map(|block| block.count).sum();
        let rest: u32 = blocks.iter().filter(|block| !block.chosen).map(|block| block.count).sum();
        let (mut inside, mut outside) = (0, 0);
        for &(_, start, length, _) in &spans {
            if start + length > range.0 && start < range.1 {
                if (band.0..=band.1).contains(&length.cast_unsigned()) {
                    inside += 1;
                } else {
                    outside += 1;
                }
            }
        }
        prop_assert_eq!((marked, rest), (inside, outside));

        let none = ChosenZones { sites: &[], band: None };
        let blocks = zone_blocks(&capture, range, None, fold, Some(none));
        prop_assert!(blocks.iter().all(|block| !block.chosen));
    }

    #[test]
    fn zone_blocks_draw_each_zone_once_and_fold_only_narrow_ones(
        spans in proptest::collection::vec((0..2_u32, 0..400_i64, 0..60_i64, 0..3_u32), 0..40),
        range in (0..300_i64, 1..300_i64),
        fold in 1..40_i64,
    ) {
        let capture = labeled(&spans, &[]);
        let range = (range.0, range.0 + range.1);
        let blocks = zone_blocks(&capture, range, None, fold, None);
        let mut drawn: BTreeMap<u32, u32> = BTreeMap::new();

        for pair in blocks.windows(2) {
            if (pair[0].thread, pair[0].depth) == (pair[1].thread, pair[1].depth) {
                prop_assert!(pair[0].end <= pair[1].start, "{:?}", pair);
            }
        }

        for block in &blocks {
            *drawn.entry(block.thread).or_default() += block.count;
            prop_assert!(block.count == 1 || block.end - block.start <= fold, "{:?}", block);
        }

        let mut expected: BTreeMap<u32, u32> = BTreeMap::new();
        let mut recorded: Vec<(u32, i64, i64, String)> = Vec::new();
        for &(thread, start, length, value) in &spans {
            if start + length > range.0 && start < range.1 {
                *expected.entry(thread).or_default() += 1;
                recorded.push((thread, start, start + length, format!("v{value}")));
            }
        }

        prop_assert_eq!(drawn, expected);

        let alone: Vec<_> = blocks.iter().filter(|block| block.count == 1).collect();
        for block in &alone {
            let zone = (block.thread, block.start, block.end, capture.string(block.value).to_owned());
            let found = recorded.iter().position(|recorded| *recorded == zone);
            prop_assert!(found.is_some(), "{:?} was not recorded", zone);
            recorded.swap_remove(found.unwrap_or_default());
        }

        for outer in &alone {
            for inner in alone.iter().filter(|inner| inner.thread == outer.thread) {
                let first = (outer.start, std::cmp::Reverse(outer.end)) < (inner.start, std::cmp::Reverse(inner.end));
                if first && inner.start < outer.end {
                    prop_assert!(outer.depth < inner.depth, "{:?} holds {:?}", outer, inner);
                }
            }
        }
    }
}

fn a_scope_keeps_the_samples_inside_its_zones(
    spans: &[(u32, i64, i64, u32)],
    samples: &[Sample],
    band: Option<(u64, u64)>,
    outside: bool,
) -> Result<(), TestCaseError> {
    let capture = labeled(spans, samples);
    let keys = Keys::new(&capture, Granularity::Function);
    let sites = sites_named(&capture, "route");
    let in_band =
        |length: i64| band.is_none_or(|(low, high)| (low..=high).contains(&length.unsigned_abs()));

    let scope = ZoneScope {
        sites: sites.clone(),
        band,
        outside,
    };
    let query = Query {
        zones: Some(scope.clone()),
        ..Query::default()
    };
    let expected: u64 = samples
        .iter()
        .filter(|&&(thread, time, _, _)| {
            spans.iter().any(|&(on, start, length, _)| {
                on == thread && start <= time && time < start + length && in_band(length) != outside
            })
        })
        .map(|sample| sample.2)
        .sum();
    prop_assert_eq!(keys.aggregate(&query).weight, expected);

    let waits = Query {
        source: Source::Waits,
        zones: Some(scope),
        ..Query::default()
    };
    prop_assert_eq!(keys.aggregate(&waits).weight, 0);

    let stats = zone_stats(&capture, &sites, ((0, 1_000), None), band, Some(20));
    let lengths: Vec<i64> = spans.iter().map(|span| span.2).collect();
    let banded: Vec<i64> = lengths
        .iter()
        .copied()
        .filter(|&length| in_band(length))
        .collect();
    prop_assert_eq!(
        stats.banded,
        (
            banded.len() as u64,
            banded.iter().sum::<i64>().unsigned_abs()
        )
    );
    prop_assert_eq!(
        stats.shorter,
        lengths.iter().filter(|&&length| length < 20).count() as u64
    );
    prop_assert!(
        stats
            .longest
            .iter()
            .all(|zone| in_band(zone.end - zone.start))
    );
    prop_assert_eq!(stats.longest.len(), banded.len().min(10));
    Ok(())
}

#[test]
fn a_plot_keeps_each_bins_extremes_and_counts_what_it_cannot_draw() {
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", None, [0; 16], 0);
    let (one, two) = (
        builder.thread(Pid::new(1), Tid::new(1), 0),
        builder.thread(Pid::new(1), Tid::new(2), 0),
    );
    let kind = microscope_probes::abi::SITE_PLOT;
    let sites = [
        builder.site("depth", "a.rs", 1, module, kind),
        builder.site("depth", "b.rs", 2, module, kind),
        builder.site("rate", "a.rs", 3, module, kind),
    ];

    for (thread, site, time, value) in [
        (one, 0, 5, 3.0),
        (two, 1, 1, 7.0),
        (one, 0, 9, -2.0),
        (two, 1, 12, f64::NAN),
        (one, 0, 15, 4.0),
        (one, 2, 30, 1.0),
        (one, 0, 40, 9.0),
    ] {
        builder.plot(thread, sites[site], time, value);
    }

    let capture = builder.finish();
    let series = plot_series(&capture, (0, 20), None, 2);
    let named: Vec<&str> = series
        .iter()
        .map(|series| capture.string(series.name))
        .collect();
    assert_eq!(named, ["depth"]);
    let depth = &series[0];
    assert_eq!((depth.values, depth.unshown), (4, 1));
    let bins: Vec<(i64, f64, f64, f64, f64)> = depth
        .bins
        .iter()
        .map(|bin| (bin.time, bin.first, bin.last, bin.low, bin.high))
        .collect();
    assert_eq!(bins, [(1, 7.0, -2.0, -2.0, 7.0), (15, 4.0, 4.0, 4.0, 4.0)]);
    assert_eq!((depth.held, depth.continues), (None, true));
    let only = plot_series(&capture, (0, 50), Some(&[two]), 1);
    assert_eq!((only.len(), only[0].values, only[0].unshown), (1, 1, 1));

    let between = plot_series(&capture, (20, 35), None, 1);
    let held: Vec<(&str, Option<f64>, bool, usize)> = between
        .iter()
        .map(|series| {
            let name = capture.string(series.name);
            (name, series.held, series.continues, series.bins.len())
        })
        .collect();
    assert_eq!(
        held,
        [("depth", Some(4.0), true, 0), ("rate", None, false, 1)]
    );

    let after_nan = plot_series(&capture, (10, 14), None, 1);
    assert_eq!(
        (
            after_nan[0].held,
            after_nan[0].unshown,
            after_nan[0].bins.len()
        ),
        (Some(-2.0), 1, 0)
    );
}

#[test]
fn a_plot_of_no_site_is_read() {
    let mut capture = labeled(&[(0, 0, 10, 1)], &[(0, 5, 1, UNNAMED)]);
    capture.plots.push(crate::capture::records::Plot {
        time: 5.into(),
        value: 1.0_f64.to_bits(),
        site: NONE,
        thread: NONE,
    });
    assert_eq!(capture.validate(), Ok(()));

    let series = plot_series(&capture, (0, 10), None, 1);
    assert_eq!(
        series
            .iter()
            .map(|series| (series.name, series.values))
            .collect::<Vec<_>>(),
        [(NONE, 1)]
    );
}

const NAMED: [(&str, &str); 6] = [
    ("a", "/bin/app"),
    ("b", "/bin/app"),
    ("c", "/bin/app"),
    ("a", "/lib/libz.so"),
    ("d", "/lib/libz.so"),
    ("b", "/lib/libz.so"),
];

type WeightedStack = (Vec<usize>, u64);

fn stacks_of(samples: &[WeightedStack], order: &[usize]) -> Capture {
    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let mut frames = [NONE; NAMED.len()];

    for &at in order {
        let (name, path) = NAMED[at];
        let module = builder.module(path, None, [0; 16], 0);
        let frame = builder.frame(FrameKind::Native, module, 0x10 * at as u64, 0);
        builder.symbolize(frame, module, &[line(name)]);
        frames[at] = frame;
    }

    for (time, (stack, weight)) in (0..).zip(samples) {
        let stack: Vec<u32> = stack.iter().map(|&at| frames[at]).collect();
        let stack = builder.stack(&stack);
        builder.sample(thread, time, *weight, stack, NONE);
    }

    builder.finish()
}

fn path_weights(samples: &[WeightedStack]) -> BTreeMap<Vec<&'static str>, (u64, u64)> {
    let mut paths: BTreeMap<Vec<&'static str>, (u64, u64)> = BTreeMap::new();
    for (stack, weight) in samples {
        let path: Vec<&str> = stack.iter().rev().map(|&at| NAMED[at].0).collect();
        paths.entry(path.clone()).or_default().0 += weight;
        for depth in 1..=path.len() {
            paths.entry(path[..depth].to_vec()).or_default().1 += weight;
        }
    }

    paths
}

fn name_costs(samples: &[WeightedStack]) -> BTreeMap<&'static str, (u64, u64)> {
    let mut costs: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
    for (stack, weight) in samples {
        costs.entry(NAMED[stack[0]].0).or_default().0 += weight;
        let mut functions = stack.clone();
        functions.sort_unstable();
        functions.dedup();
        for at in functions {
            costs.entry(NAMED[at].0).or_default().1 += weight;
        }
    }

    costs
}

fn named_functions(samples: &[WeightedStack]) -> BTreeMap<&'static str, usize> {
    let called: std::collections::BTreeSet<usize> = samples
        .iter()
        .flat_map(|(stack, _)| stack.iter().copied())
        .collect();
    let mut count = BTreeMap::new();
    for at in called {
        *count.entry(NAMED[at].0).or_default() += 1;
    }

    count
}

fn weighted_stacks() -> impl Strategy<Value = Vec<WeightedStack>> {
    proptest::collection::vec(
        (proptest::collection::vec(0..NAMED.len(), 1..5), 1..100_u64),
        0..20,
    )
}

fn order() -> impl Strategy<Value = Vec<usize>> {
    Just((0..NAMED.len()).collect::<Vec<_>>()).prop_shuffle()
}

#[expect(
    clippy::too_many_lines,
    reason = "each check reads against the two profiles built above it"
)]
fn a_diff_holds_each_profiles_weight(
    (ours, theirs): (&[WeightedStack], &[WeightedStack]),
    (our_order, their_order): (&[usize], &[usize]),
) -> Result<(), TestCaseError> {
    let (current, base) = (stacks_of(ours, our_order), stacks_of(theirs, their_order));
    let (current_keys, base_keys) = (
        Keys::new(&current, Granularity::Function),
        Keys::new(&base, Granularity::Function),
    );
    let everything = Query::default();
    let diff = diff_trees(
        (&current_keys, &current_keys.aggregate(&everything)),
        (&base_keys, &base_keys.aggregate(&everything)),
    );
    let name = |node: usize| match diff.side[node] {
        Side::Current => current_keys.name(diff.key[node]),
        Side::Base => base_keys.name(diff.key[node]),
    };

    let mut paths: BTreeMap<Vec<&'static str>, [(u64, u64); 2]> = BTreeMap::new();

    for node in 0..diff.len() {
        let mut path = Vec::new();
        let mut at = index(node);
        while at != NONE {
            path.push(name(at as usize));
            at = diff.parent[at as usize];
        }

        path.reverse();
        let shown: Vec<&'static str> = path
            .iter()
            .map(|name| {
                NAMED
                    .iter()
                    .find(|(known, _)| known == name)
                    .expect("a function")
                    .0
            })
            .collect();
        let weights = paths.entry(shown).or_default();
        weights[0].0 += diff.own[node];
        weights[0].1 += diff.total[node];
        weights[1].0 += diff.base_own[node];
        weights[1].1 += diff.base_total[node];

        let inner =
            (node + 1..diff.end[node] as usize).filter(|&child| diff.parent[child] == index(node));
        let (total, base_total) = inner
            .fold((diff.own[node], diff.base_own[node]), |sum, child| {
                (sum.0 + diff.total[child], sum.1 + diff.base_total[child])
            });
        prop_assert_eq!(
            (diff.total[node], diff.base_total[node]),
            (total, base_total)
        );
        prop_assert!(
            (node + 1..diff.end[node] as usize).all(|inside| diff.depth[inside] > diff.depth[node])
        );
    }

    let mut functions_before: BTreeMap<Vec<usize>, (u64, u64)> = BTreeMap::new();
    for (stack, weight) in theirs {
        let path: Vec<usize> = stack.iter().rev().copied().collect();
        functions_before.entry(path.clone()).or_default().0 += weight;
        for depth in 1..=path.len() {
            functions_before
                .entry(path[..depth].to_vec())
                .or_default()
                .1 += weight;
        }
    }

    let function = |key: u32| {
        let name = current_keys.name(key);
        let module = current_keys.module(key).unwrap_or_default();
        NAMED
            .iter()
            .position(|(known, path)| *known == name && path.ends_with(module))
            .expect("a function")
    };

    for node in (0..diff.len()).filter(|&node| diff.side[node] == Side::Current) {
        let mut path = Vec::new();
        let mut at = index(node);
        while at != NONE {
            path.push(function(diff.key[at as usize]));
            at = diff.parent[at as usize];
        }

        path.reverse();
        if let Some(&weights) = functions_before.get(&path) {
            prop_assert_eq!(
                (diff.base_own[node], diff.base_total[node]),
                weights,
                "{:?}",
                path
            );
        }
    }

    let side = |side: usize| -> BTreeMap<Vec<&'static str>, (u64, u64)> {
        paths
            .iter()
            .map(|(path, weights)| (path.clone(), weights[side]))
            .filter(|(_, weights)| *weights != (0, 0))
            .collect()
    };
    prop_assert_eq!(side(0), path_weights(ours));
    prop_assert_eq!(side(1), path_weights(theirs));

    let costs = diff_costs(
        (&current_keys, &current_keys.functions(&everything)),
        (&base_keys, &base_keys.functions(&everything)),
    );

    let mut rows: BTreeMap<String, usize> = BTreeMap::new();
    let mut summed: [BTreeMap<String, (u64, u64)>; 2] = Default::default();
    let mut current_rows = Vec::new();

    let mut costs_before: BTreeMap<usize, (u64, u64)> = BTreeMap::new();
    for (stack, weight) in theirs {
        costs_before.entry(stack[0]).or_default().0 += weight;
        let mut called = stack.clone();
        called.sort_unstable();
        called.dedup();
        for at in called {
            costs_before.entry(at).or_default().1 += weight;
        }
    }

    for cost in costs {
        let name = match cost.side {
            Side::Current => {
                current_rows.push(cost.key);
                if let Some(&before) = costs_before.get(&function(cost.key)) {
                    prop_assert_eq!(
                        (cost.base_own, cost.base_total),
                        before,
                        "{}",
                        current_keys.qualified(cost.key)
                    );
                }

                current_keys.name(cost.key)
            }
            Side::Base => base_keys.name(cost.key),
        };

        *rows.entry(name.clone()).or_default() += 1;
        let now = summed[0].entry(name.clone()).or_default();
        (now.0, now.1) = (now.0 + cost.own, now.1 + cost.total);
        let before = summed[1].entry(name).or_default();
        (before.0, before.1) = (before.0 + cost.base_own, before.1 + cost.base_total);
    }

    let named = |costs: BTreeMap<&str, (u64, u64)>| -> BTreeMap<String, (u64, u64)> {
        costs
            .into_iter()
            .map(|(name, cost)| (name.to_owned(), cost))
            .collect()
    };
    let [now, before] = summed.map(|side| {
        side.into_iter()
            .filter(|(_, cost)| *cost != (0, 0))
            .collect::<BTreeMap<_, _>>()
    });
    prop_assert_eq!(now, named(name_costs(ours)));
    prop_assert_eq!(before, named(name_costs(theirs)));

    current_rows.sort_unstable();
    let rows_now = current_rows.len();
    current_rows.dedup();
    prop_assert_eq!(current_rows.len(), rows_now, "a function has two rows");
    let (ours_named, theirs_named) = (named_functions(ours), named_functions(theirs));
    for (name, count) in &rows {
        let most = ours_named
            .get(name.as_str())
            .copied()
            .unwrap_or(0)
            .max(theirs_named.get(name.as_str()).copied().unwrap_or(0));
        prop_assert_eq!(*count, most, "rows of {}", name);
    }
    prop_assert_eq!(
        rows.len(),
        ours_named
            .keys()
            .chain(theirs_named.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    );
    Ok(())
}

#[test]
fn a_diff_pairs_a_function_with_itself_before_another_of_its_name() {
    let order: Vec<usize> = (0..NAMED.len()).collect();
    a_diff_holds_each_profiles_weight(
        (&[(vec![1], 1)], &[(vec![5], 12), (vec![1], 1)]),
        (&order, &order),
    )
    .unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_diff_holds_each_profiles_weight_on_every_path(
        ours in weighted_stacks(),
        theirs in weighted_stacks(),
        (our_order, their_order) in (order(), order()),
    ) {
        a_diff_holds_each_profiles_weight((&ours, &theirs), (&our_order, &their_order))?;
    }
}

type Call = (u32, i64, i64, Option<Vec<usize>>);

fn traced(
    calls: &[Call],
    samples: &[(u32, i64, Vec<usize>)],
    zones: &[(u32, i64, i64)],
) -> Capture {
    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", None, [0; 16], 0);
    let frames: Vec<u32> = (0_u64..)
        .zip(FUNCTIONS)
        .map(|(index, name)| {
            let frame = builder.frame(FrameKind::Native, module, 0x10 * index, 0);
            builder.symbolize(frame, module, &[line(name)]);
            frame
        })
        .collect();
    let threads = [
        builder.thread(Pid::new(1), Tid::new(1), 0),
        builder.thread(Pid::new(1), Tid::new(2), 0),
    ];
    assert_eq!(threads, [0, 1], "threads are their own rows");

    let mut stack = |choices: &[usize]| {
        let stack: Vec<u32> = choices.iter().map(|&choice| frames[choice]).collect();
        builder.stack(&stack)
    };
    let call_stacks: Vec<u32> = calls
        .iter()
        .map(|(.., choices)| choices.as_deref().map_or(NONE, &mut stack))
        .collect();
    let sample_stacks: Vec<u32> = samples
        .iter()
        .map(|(_, _, choices)| stack(choices))
        .collect();

    for (&(thread, entered, exited, _), stack) in calls.iter().zip(call_stacks) {
        builder.syscall(
            crate::capture::records::Syscall {
                entered,
                exited,
                thread,
                stack,
                ..crate::capture::records::Syscall::zeroed()
            },
            &[],
        );
    }

    for (&(thread, time, _), stack) in samples.iter().zip(sample_stacks) {
        builder.sample(thread, time, 1, stack, NONE);
    }

    let site = builder.site(
        "phase",
        "app.rs",
        1,
        module,
        microscope_probes::abi::SITE_ZONE,
    );
    for &(thread, start, end) in zones {
        builder.zone(
            thread,
            crate::capture::records::Zone {
                start,
                end,
                site,
                flags: 0,
                value: NONE,
            },
        );
    }

    builder.finish()
}

type OfFunction<'n> = (fn(u32) -> Transform, &'n str);

fn kept_calls(capture: &Capture, query: &Query, transform: Option<OfFunction<'_>>) -> Vec<usize> {
    let keys = Keys::new(capture, Granularity::Function);
    let mut query = query.clone();
    if let Some((transform, name)) = transform {
        query.transforms = keys.named(name).into_iter().map(transform).collect();
    }

    keys.syscalls(&query)
        .iter()
        .enumerate()
        .filter_map(|(row, kept)| kept.then_some(row))
        .collect()
}

#[test]
fn a_query_keeps_the_calls_made_under_its_function_on_its_threads_and_in_its_zones() {
    let calls: [Call; 5] = [
        (0, 10, 12, Some(vec![3, 1, 0])),
        (1, 20, 22, Some(vec![3, 1, 0])),
        (0, 30, 32, Some(vec![3, 2, 0])),
        (0, 40, 41, None),
        (1, crate::capture::records::UNSEEN, 52, Some(vec![1, 0])),
    ];
    let capture = traced(&calls, &[], &[(0, 25, 35)]);
    let all = Query::default();

    assert_eq!(kept_calls(&capture, &all, None), [0, 1, 2, 3, 4]);
    let under_b = Some((
        (|key| Transform::Focus(vec![key])) as fn(u32) -> Transform,
        "b",
    ));
    assert_eq!(kept_calls(&capture, &all, under_b), [0, 1, 4]);
    assert_eq!(
        kept_calls(&capture, &all, Some((Transform::Drop, "b"))),
        [2, 3]
    );
    assert_eq!(
        kept_calls(&capture, &all, Some((Transform::Merge, "b"))),
        [0, 1, 2, 3, 4]
    );

    let second = Query {
        threads: Some(vec![1]),
        ..Query::default()
    };
    assert_eq!(kept_calls(&capture, &second, under_b), [1, 4]);

    let ranged = Query {
        range: Some((12, 41)),
        ..Query::default()
    };
    assert_eq!(kept_calls(&capture, &ranged, None), [0, 1, 2]);

    let zoned = Query {
        zones: Some(ZoneScope {
            sites: sites_named(&capture, "phase"),
            band: None,
            outside: false,
        }),
        ..Query::default()
    };
    assert_eq!(kept_calls(&capture, &zoned, None), [2]);
}

#[test]
fn samples_during_calls_are_those_their_threads_took_inside_them() {
    let calls: [Call; 3] = [
        (0, 10, 20, Some(vec![3])),
        (1, 10, 20, Some(vec![3])),
        (0, 50, crate::capture::records::UNSEEN, Some(vec![3])),
    ];
    let samples = [
        (0, 9, vec![0]),
        (0, 10, vec![1]),
        (0, 19, vec![2]),
        (0, 20, vec![0]),
        (1, 15, vec![4]),
        (0, 70, vec![4]),
    ];
    let capture = traced(&calls, &samples, &[]);
    let keys = Keys::new(&capture, Granularity::Function);
    let during = |rows: Vec<u32>| {
        keys.aggregate(&Query {
            during: Some(rows),
            ..Query::default()
        })
        .samples
    };

    assert_eq!(during(vec![0]), 2);
    assert_eq!(during(vec![0, 1]), 3);
    assert_eq!(during(vec![2]), 1);
    assert_eq!(during(Vec::new()), 0);
}

type Sampled = (u32, i64, Vec<usize>);

fn calls_and_samples() -> impl Strategy<Value = (Vec<Call>, Vec<Sampled>)> {
    let stack = prop::collection::vec(0..FUNCTIONS.len(), 1..4);
    let call = (
        0..2_u32,
        0..100_i64,
        0..10_i64,
        prop::option::of(stack.clone()),
    )
        .prop_map(|(thread, entered, length, stack)| (thread, entered, entered + length, stack));
    (
        prop::collection::vec(call, 0..24),
        prop::collection::vec((0..2_u32, 0..120_i64, stack), 0..24),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A query keeps a call of its threads that returned in its range and
    /// whose stack names its focus, or does not name what it drops.
    #[test]
    fn the_calls_a_query_keeps_are_those_its_selection_names(
        (calls, _) in calls_and_samples(),
        thread in prop::option::of(0..2_u32),
        range in prop::option::of((0..110_i64, 0..40_i64)),
        transform in prop::option::of((any::<bool>(), 0..FUNCTIONS.len())),
    ) {
        let capture = traced(&calls, &[], &[]);
        let query = Query {
            threads: thread.map(|thread| vec![thread]),
            range: range.map(|(start, length)| (start, start + length)),
            ..Query::default()
        };
        let named: Option<OfFunction<'_>> = transform.map(|(focus, function)| {
            let make: fn(u32) -> Transform = if focus {
                |key| Transform::Focus(vec![key])
            } else {
                Transform::Drop
            };
            (make, FUNCTIONS[function])
        });

        let expected: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, (called, _, exited, stack))| {
                let names = |function: usize| stack.as_ref().is_some_and(|stack| stack.contains(&function));
                thread.is_none_or(|thread| thread == *called)
                    && query.range.is_none_or(|(start, end)| (start..end).contains(exited))
                    && transform.is_none_or(|(focus, function)| names(function) == focus)
            })
            .map(|(row, _)| row)
            .collect();
        prop_assert_eq!(kept_calls(&capture, &query, named), expected);
    }

    /// The samples during chosen calls are those each thread took while
    /// inside one of its own.
    #[test]
    fn the_samples_during_calls_are_those_inside_them(
        (calls, samples) in calls_and_samples(),
        chosen in prop::collection::vec(any::<bool>(), 24),
    ) {
        let capture = traced(&calls, &samples, &[]);
        let rows: Vec<u32> = (0..calls.len())
            .filter(|&row| chosen[row])
            .map(|row| u32::try_from(row).unwrap_or(u32::MAX))
            .collect();
        let expected = samples
            .iter()
            .filter(|(thread, time, _)| {
                rows.iter().any(|&row| {
                    let (called, entered, exited, _) = &calls[row as usize];
                    called == thread && (*entered..*exited).contains(time)
                })
            })
            .count() as u64;

        let keys = Keys::new(&capture, Granularity::Function);
        let kept = keys.aggregate(&Query { during: Some(rows), ..Query::default() }).samples;
        prop_assert_eq!(kept, expected);
    }
}

#[test]
fn a_kernel_lane_counts_calls_where_they_returned_and_spans_the_calls_a_thread_waited_in() {
    let calls: [Call; 6] = [
        (0, 5, 8, None),
        (0, 12, 47, None),
        (1, 95, 130, None),
        (1, 50, 52, None),
        (0, 200, 210, None),
        (1, 70, UNSEEN_TIME, None),
    ];
    let mut capture = traced(&calls, &[], &[]);
    capture.syscalls.outcome[3] = crate::capture::records::CallOutcome::Failed as u8;
    capture.syscalls.outcome[5] = crate::capture::records::CallOutcome::Unfinished as u8;
    let keys = Keys::new(&capture, Granularity::Function);
    let query = Query {
        range: Some((0, 100)),
        ..Query::default()
    };

    let lanes = kernel_lanes(&capture, &keys, &query, 10);
    let slices = |marked: &[(usize, u32)]| {
        let mut counts = vec![0; 10];
        for &(slice, count) in marked {
            counts[slice] = count;
        }
        counts
    };
    assert_eq!(
        lanes,
        [
            KernelLane {
                thread: 0,
                calls: slices(&[(0, 1), (4, 1)]),
                failed: slices(&[]),
                long: vec![(1, 12, 47)],
            },
            KernelLane {
                thread: 1,
                calls: slices(&[(5, 1), (7, 1)]),
                failed: slices(&[(5, 1)]),
                long: vec![(5, 70, 100), (2, 95, 100)],
            },
        ]
    );

    let one = kernel_lanes(
        &capture,
        &keys,
        &Query {
            threads: Some(vec![1]),
            ..query
        },
        10,
    );
    assert_eq!(one.iter().map(|lane| lane.thread).collect::<Vec<_>>(), [1]);
    assert!(kernel_lanes(&capture, &keys, &Query::default(), 10).is_empty());
}

const UNSEEN_TIME: i64 = crate::capture::records::UNSEEN;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Each call the query keeps that returned in the range counts once,
    /// in the slice its return falls in, and a call that spans a slice's
    /// width is drawn over its part of the range.
    #[test]
    fn a_kernel_lane_holds_each_kept_call_once(
        (calls, _) in calls_and_samples(),
        thread in prop::option::of(0..2_u32),
        (start, length) in (0..60_i64, 1..80_i64),
        buckets in 1..12_usize,
    ) {
        let capture = traced(&calls, &[], &[]);
        let keys = Keys::new(&capture, Granularity::Function);
        let end = start + length;
        let query = Query {
            threads: thread.map(|thread| vec![thread]),
            range: Some((start, end)),
            ..Query::default()
        };
        let lanes = kernel_lanes(&capture, &keys, &query, buckets);

        let mut expected: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let width = length / i64::try_from(buckets).unwrap();
        let mut long: BTreeMap<u32, Vec<(u32, i64, i64)>> = BTreeMap::new();
        for (row, &(called, entered, exited, _)) in calls.iter().enumerate() {
            if thread.is_some_and(|thread| thread != called) {
                continue;
            }
            if (start..end).contains(&exited) {
                let slice = usize::try_from((exited - start) * i64::try_from(buckets).unwrap() / length).unwrap();
                expected.entry(called).or_insert_with(|| vec![0; buckets])[slice] += 1;
            }
            if exited - entered >= width.max(1) && entered.max(start) < exited.min(end) {
                long.entry(called).or_default().push((u32::try_from(row).unwrap(), entered.max(start), exited.min(end)));
            }
        }

        let threads: Vec<u32> = expected.keys().chain(long.keys()).copied().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        prop_assert_eq!(lanes.iter().map(|lane| lane.thread).collect::<Vec<_>>(), threads);
        for lane in &lanes {
            prop_assert_eq!(&lane.calls, &expected.get(&lane.thread).cloned().unwrap_or_else(|| vec![0; buckets]));
            prop_assert!(lane.failed.iter().all(|&failed| failed == 0));
            let mut spans = long.get(&lane.thread).cloned().unwrap_or_default();
            spans.sort_by_key(|&(row, from, _)| (from, row));
            let mut drawn = lane.long.clone();
            drawn.sort_by_key(|&(row, from, _)| (from, row));
            prop_assert_eq!(drawn, spans);
        }
    }
}

#[test]
fn calls_as_leaves_weigh_what_no_sample_of_their_thread_stands_for() {
    let calls: [Call; 3] = [
        (0, 100, 200, Some(vec![1, 0])),
        (1, 50, 90, None),
        (0, 300, UNSEEN_TIME, Some(vec![0])),
    ];
    let samples = [(0, 150, vec![1, 0]), (0, 250, vec![2, 0])];
    let mut capture = traced(&calls, &samples, &[]);
    capture.samples.weight.fill(30);
    let number = capture.syscalls.number[0];
    capture.syscalls.number[1] = number + 1;
    let keys = Keys::new(&capture, Granularity::Function);
    let first = keys.name(keys.syscall(0, number));
    let second = keys.name(keys.syscall(0, number + 1));
    assert!(first.starts_with("[syscall] "), "{first}");

    let paths = |query: &Query| ending_paths(&keys.aggregate(query), &keys);
    let leaves = Query {
        calls: true,
        ..Query::default()
    };
    let path = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        paths(&leaves),
        BTreeMap::from([
            (path(&["a", "b"]), 30),
            (path(&["a", "b", &first]), 70),
            (path(&["a", "c"]), 30),
            (path(&[&second]), 40),
        ])
    );
    assert_eq!(keys.aggregate(&leaves).samples, 2);
    assert!(
        paths(&Query::default())
            .keys()
            .all(|path| !path.iter().any(|name| name.starts_with('[')))
    );

    let focus = Query {
        transforms: vec![Transform::Focus(vec![keys.syscall(0, number)])],
        ..leaves.clone()
    };
    assert_eq!(paths(&focus), BTreeMap::from([(path(&[&first]), 70)]));
    let drop = Query {
        transforms: vec![Transform::Drop(keys.syscall(0, number + 1))],
        ..leaves.clone()
    };
    assert!(!paths(&drop).contains_key(&path(&[&second])));

    let during = Query {
        during: Some(vec![0]),
        ..leaves.clone()
    };
    assert_eq!(
        paths(&during),
        BTreeMap::from([(path(&["a", "b"]), 30), (path(&["a", "b", &first]), 70)])
    );

    let inverted = Query {
        invert: true,
        ..leaves
    };
    assert_eq!(paths(&inverted).get(&path(&[&first, "b", "a"])), Some(&70));
}

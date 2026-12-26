use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::*;
use shared_types::file_entry_policy::Method;

const RUST: Upstream = Upstream::Rust(8086);
const TS: Upstream = Upstream::Ts(60001);

fn get() -> Method {
    Method::GET
}

fn post() -> Method {
    Method::POST
}

fn at(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

fn observation(family: Family, has_user_id: bool) -> Observation<'static> {
    let path = match family {
        Family::Computer => "/api/computer/files-update",
        Family::Git => "/api/git/commit",
        Family::SandboxFiles => "/api/sandbox-files/list",
    };
    Observation {
        family,
        service_type: ServiceTypeClass::ComputerDomain,
        has_user_id,
        write: true,
        to_rust: true,
        method: "POST",
        path,
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn logged(report: &Report, observation: &Observation<'_>) -> String {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || emit(report, observation));
    let bytes = capture
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    String::from_utf8(bytes).expect("log output is UTF-8")
}

#[test]
fn only_the_main_instance_is_observed() {
    for role in [ProxyRole::ManagedAgent, ProxyRole::Standalone] {
        assert_eq!(
            classify(
                role,
                &post(),
                "/api/computer/files-update",
                None,
                Some("7"),
                &RUST
            ),
            None
        );
    }
    assert!(
        classify(
            ProxyRole::MainInstance,
            &post(),
            "/api/computer/files-update",
            None,
            Some("7"),
            &RUST
        )
        .is_some()
    );
}

#[test]
fn only_the_forward_table_families_are_observed() {
    let cases = [
        ("/api/computer/files-update", Some(Family::Computer)),
        ("/api/git/commit", Some(Family::Git)),
        ("/api/sandbox-files/list", Some(Family::SandboxFiles)),
        ("/api/computer/static/7/9/a.png", None),
        ("/api/v1/userapp/12/files", None),
        ("/api/build/start", None),
        ("/internal/pod/ensure", None),
    ];
    for (path, family) in cases {
        let got =
            classify(ProxyRole::MainInstance, &get(), path, None, None, &TS).map(|o| o.family);
        assert_eq!(got, family, "{path}");
    }
}

#[test]
fn the_service_type_is_classified_not_copied() {
    let path = "/api/computer/get-file-list";
    let classes = [
        ("computer-agent-runner", ServiceTypeClass::ComputerDomain),
        ("computer-normal-project", ServiceTypeClass::ComputerDomain),
        ("taskAgent", ServiceTypeClass::ComputerDomain),
        ("normalProject", ServiceTypeClass::ComputerDomain),
        ("userapp", ServiceTypeClass::Userapp),
        ("pageApp", ServiceTypeClass::Other),
        ("something-else", ServiceTypeClass::Other),
    ];
    for (value, class) in classes {
        let got = classify(
            ProxyRole::MainInstance,
            &get(),
            path,
            Some(value),
            None,
            &TS,
        )
        .map(|o| o.service_type);
        assert_eq!(got, Some(class), "{value}");
    }
    let absent =
        classify(ProxyRole::MainInstance, &get(), path, None, None, &TS).map(|o| o.service_type);
    assert_eq!(absent, Some(ServiceTypeClass::Absent));
}

#[test]
fn a_blank_user_id_header_counts_as_absent() {
    let path = "/api/git/status";
    for blank in [None, Some(""), Some("   ")] {
        let got = classify(ProxyRole::MainInstance, &get(), path, None, blank, &RUST)
            .map(|o| o.has_user_id);
        assert_eq!(got, Some(false), "{blank:?}");
    }
    let present = classify(
        ProxyRole::MainInstance,
        &get(),
        path,
        None,
        Some(" 1001 "),
        &RUST,
    )
    .map(|o| o.has_user_id);
    assert_eq!(present, Some(true));
}

#[test]
fn writes_and_the_chosen_upstream_are_recorded() {
    let path = "/api/computer/mkdir";
    let get = get();
    let post = post();
    let read =
        classify(ProxyRole::MainInstance, &get, path, None, Some("7"), &RUST).expect("observed");
    assert!(!read.write && read.to_rust);
    let write =
        classify(ProxyRole::MainInstance, &post, path, None, Some("7"), &TS).expect("observed");
    assert!(write.write && !write.to_rust);
    assert_eq!((write.method, write.path), ("POST", path));
}

#[test]
fn every_family_is_counted_on_its_own() {
    let mut stat = Stat::new();
    let now = Instant::now();
    stat.record(&observation(Family::Computer, true), now);
    stat.record(&observation(Family::Computer, false), now);
    stat.record(&observation(Family::Computer, true), now);
    stat.record(&observation(Family::Git, true), now);
    stat.record(&observation(Family::Git, false), now);
    let report = stat.record(
        &observation(Family::SandboxFiles, false),
        at(SUMMARY_INTERVAL.as_secs() + 7),
    );
    let summary = report.summary;
    assert_eq!(report.window_seconds, SUMMARY_INTERVAL.as_secs() + 7);
    assert_eq!(
        summary,
        vec![
            (
                Family::Computer,
                FamilyCounters {
                    requests: 3,
                    computer_typed: 3,
                    with_user_id: 2,
                    writes: 3,
                    writes_with_user_id: 2,
                    to_rust: 3
                }
            ),
            (
                Family::Git,
                FamilyCounters {
                    requests: 2,
                    computer_typed: 2,
                    with_user_id: 1,
                    writes: 2,
                    writes_with_user_id: 1,
                    to_rust: 2
                }
            ),
            (
                Family::SandboxFiles,
                FamilyCounters {
                    requests: 1,
                    computer_typed: 1,
                    with_user_id: 0,
                    writes: 1,
                    writes_with_user_id: 0,
                    to_rust: 1
                }
            )
        ]
    );
}

#[test]
fn counters_that_stay_zero_are_reported_as_zero() {
    let mut stat = Stat::new();
    let now = Instant::now();
    let untyped_read_to_ts = Observation {
        family: Family::Computer,
        service_type: ServiceTypeClass::Absent,
        has_user_id: false,
        write: false,
        to_rust: false,
        method: "GET",
        path: "/api/computer/get-file-list",
    };
    stat.record(&untyped_read_to_ts, now);
    let report = stat.record(&untyped_read_to_ts, at(60));
    assert_eq!(
        report.summary,
        vec![(
            Family::Computer,
            FamilyCounters {
                requests: 2,
                computer_typed: 0,
                with_user_id: 0,
                writes: 0,
                writes_with_user_id: 0,
                to_rust: 0
            }
        )]
    );
}

#[test]
fn samples_stop_after_the_limit_for_each_group_of_each_family() {
    let mut stat = Stat::new();
    let now = Instant::now();
    let mut samples = Vec::new();
    for _ in 0..SAMPLES_PER_GROUP + 2 {
        samples.push(stat.record(&observation(Family::Git, false), now).sample);
    }
    assert_eq!(samples, vec![true, true, true, false, false]);
    let other_group = stat.record(&observation(Family::Git, true), now).sample;
    assert!(
        other_group,
        "the group with x-user-id has its own sample budget"
    );
    let other_family = stat
        .record(&observation(Family::Computer, false), now)
        .sample;
    assert!(other_family, "every family has its own sample budget");
}

#[test]
fn a_summary_is_written_only_when_the_window_has_elapsed() {
    let mut stat = Stat::new();
    let now = Instant::now();
    assert!(
        stat.record(&observation(Family::Computer, true), now)
            .summary
            .is_empty()
    );
    let early = stat.record(&observation(Family::Computer, true), at(59));
    assert!(early.summary.is_empty());
    let due = stat.record(&observation(Family::Computer, true), at(60));
    assert_eq!(due.summary.len(), 1);
    assert_eq!(
        due.summary[0].1.requests, 3,
        "the request that closes the window is counted in it"
    );
}

#[test]
fn a_summary_starts_a_new_window_and_drops_families_without_traffic() {
    let mut stat = Stat::new();
    let now = Instant::now();
    stat.record(&observation(Family::Computer, true), now);
    stat.record(&observation(Family::Computer, true), at(60));
    let fresh = stat.record(&observation(Family::Computer, true), at(61));
    assert!(
        fresh.summary.is_empty(),
        "the window restarts at the summary"
    );
    let next = stat.record(&observation(Family::Computer, true), at(121));
    assert_eq!(next.window_seconds, 61);
    assert_eq!(
        next.summary,
        vec![(
            Family::Computer,
            FamilyCounters {
                requests: 2,
                computer_typed: 2,
                with_user_id: 2,
                writes: 2,
                writes_with_user_id: 2,
                to_rust: 2
            }
        )],
        "only the two requests of the new window, and only the family that saw traffic"
    );
}

#[test]
fn nothing_is_written_for_a_request_inside_a_quiet_window() {
    let mut stat = Stat::new();
    let now = Instant::now();
    for _ in 0..SAMPLES_PER_GROUP {
        stat.record(&observation(Family::Computer, true), now);
    }
    let later = stat.record(&observation(Family::Computer, true), at(5));
    assert!(!later.sample && later.summary.is_empty());
    let text = logged(&later, &observation(Family::Computer, true));
    assert!(text.is_empty(), "{text}");
}

#[test]
fn the_summary_line_names_the_family_the_window_and_every_count() {
    let mut stat = Stat::new();
    let now = Instant::now();
    for has_user_id in [
        true, true, true, true, true, true, true, true, true, true, false, false,
    ] {
        stat.record(
            &Observation {
                service_type: if has_user_id {
                    ServiceTypeClass::ComputerDomain
                } else {
                    ServiceTypeClass::Absent
                },
                ..observation(Family::Git, has_user_id)
            },
            now,
        );
    }
    let report = stat.record(
        &Observation {
            service_type: ServiceTypeClass::Userapp,
            write: false,
            to_rust: true,
            method: "GET",
            ..observation(Family::Git, false)
        },
        at(90),
    );
    let text = logged(&report, &observation(Family::Git, true));
    assert_eq!(text.lines().count(), 2, "{text}");
    let summary = text
        .lines()
        .find(|line| line.contains("x-user-id check"))
        .expect("summary line");
    for part in [
        "family=\"git\"",
        "seconds=90",
        "requests=13",
        "computer_typed=10",
        "with_user_id=10",
        "writes=12",
        "writes_with_user_id=10",
        "to_rust=13",
    ] {
        assert!(summary.contains(part), "{part} missing from {summary}");
    }
}

#[test]
fn the_sample_line_shows_how_the_request_was_identified_and_where_it_went() {
    let report = Report {
        sample: true,
        window_seconds: 0,
        summary: Vec::new(),
    };
    let request = Observation {
        family: Family::Computer,
        service_type: ServiceTypeClass::Other,
        has_user_id: false,
        write: true,
        to_rust: false,
        method: "POST",
        path: "/api/computer/upload-file",
    };
    let text = logged(&report, &request);
    let sample = text
        .lines()
        .find(|line| line.contains("x-user-id sample"))
        .expect("sample line");
    for part in [
        "family=\"computer\"",
        "service_type=Other",
        "x_user_id=false",
        "upstream=\"ts\"",
        "method=\"POST\"",
        "path=\"/api/computer/upload-file\"",
    ] {
        assert!(sample.contains(part), "{part} missing from {sample}");
    }
}

#[test]
fn header_values_are_never_written() {
    let post = post();
    let request = classify(
        ProxyRole::MainInstance,
        &post,
        "/api/git/commit",
        Some("secret-service-type-9f3a"),
        Some("secret-user-id-7c21"),
        &RUST,
    )
    .expect("observed");
    let report = Report {
        sample: true,
        window_seconds: 0,
        summary: Vec::new(),
    };
    let text = logged(&report, &request);
    assert!(text.contains("service_type=Other") && text.contains("x_user_id=true"));
    assert!(
        !text.contains("secret-"),
        "header values must not reach the log: {text}"
    );
}

#[test]
fn the_process_wide_counter_takes_requests_from_many_threads() {
    let handles = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..200 {
                    observe(&observation(Family::Computer, true));
                }
            })
        })
        .collect::<Vec<_>>();
    for handle in handles {
        handle.join().expect("no thread panics");
    }
    let counted = STAT.lock().unwrap_or_else(PoisonError::into_inner).counters
        [Family::Computer.index()]
    .requests;
    assert!(counted >= 1_600, "{counted}");
}

#[test]
fn a_fresh_stat_has_no_window_and_no_samples() {
    let fresh = Stat::new();
    assert!(fresh.started.is_none());
    assert!(
        fresh
            .counters
            .iter()
            .all(|counters| *counters == FamilyCounters::ZERO)
    );
    assert!(fresh.samples.iter().all(|groups| *groups == [0; 2]));
}

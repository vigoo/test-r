use camino::Utf8PathBuf;
use cargo_test_r::inspect_events::inspect;
use cargo_test_r::run::cargo_args;
use cargo_test_r::selection::{Filters, SelectedBinary};
use cargo_test_r::supervise::parse_duration;
use std::io::Write;
use std::time::Duration;
use tear_pbt::prelude::*;

const PACKAGES: [&str; 4] = ["alpha", "beta", "alpha-core", "gamma"];
const KINDS: [&str; 5] = ["lib", "proc-macro", "bin", "test", "example"];
const BIN_NAMES: [&str; 4] = ["unit", "integration", "smoke", "unit_extra"];
const PKG_PATTERNS: [&str; 5] = ["alpha*", "beta", "*core", "gamma", "none*"];
const TEST_PATTERNS: [&str; 4] = ["unit*", "smoke", "*extra", "missing*"];

/// Independent tiny glob matcher supporting `*` (used only as an independent reference
/// oracle for our small fixed pattern set).
fn simple_glob_match(pat: &str, text: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == text;
    }
    let mut rest = text;
    if let Some(first) = parts.first() {
        let Some(after) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after;
    }
    if let Some(last) = parts.last() {
        let Some(before) = rest.strip_suffix(last) else {
            return false;
        };
        rest = before;
    }
    for mid in &parts[1..parts.len() - 1] {
        let Some(pos) = rest.find(mid) else {
            return false;
        };
        rest = &rest[pos + mid.len()..];
    }
    true
}

/// Independent reference specification of `Filters::matches`.
fn reference_matches(filters: &Filters, binary: &SelectedBinary) -> bool {
    let pkg_ok = filters.package.is_empty()
        || filters
            .package
            .iter()
            .any(|p| simple_glob_match(p, &binary.package_name));
    let not_excluded = !filters
        .exclude
        .iter()
        .any(|p| simple_glob_match(p, &binary.package_name));
    let id_ok = filters.binary_id.is_empty() || filters.binary_id.contains(&binary.binary_id);

    let any_target = filters.lib || filters.bins || filters.tests || !filters.test.is_empty();
    let target_ok = if !any_target {
        true
    } else {
        (filters.lib && matches!(binary.kind.as_str(), "lib" | "proc-macro"))
            || (filters.bins && binary.kind == "bin")
            || (filters.tests
                && matches!(binary.kind.as_str(), "lib" | "proc-macro" | "bin" | "test"))
            || (binary.kind == "test"
                && filters
                    .test
                    .iter()
                    .any(|p| simple_glob_match(p, &binary.name)))
    };

    pkg_ok && not_excluded && id_ok && target_ok
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbBinary {
    #[arbitrary(with = gens::usize_range(0..=3))]
    pkg_idx: usize,
    #[arbitrary(with = gens::usize_range(0..=4))]
    kind_idx: usize,
    #[arbitrary(with = gens::usize_range(0..=3))]
    name_idx: usize,
}

impl ArbBinary {
    fn into_selected(self, idx: usize) -> SelectedBinary {
        let pkg = PACKAGES[self.pkg_idx];
        let kind = KINDS[self.kind_idx];
        let name = BIN_NAMES[self.name_idx];
        SelectedBinary {
            binary_id: format!("{pkg}::{kind}::{name}::{idx}"),
            package_id: format!("path+file:///ws/{pkg}#0.1.0"),
            package_name: pkg.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            build_variant: "test".to_string(),
            executable: Utf8PathBuf::from(format!("/tmp/{pkg}-{name}-{idx}")),
            working_directory: Utf8PathBuf::from("/tmp"),
            sha256: None,
            mode: None,
            dependencies: None,
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct FilterCase {
    #[arbitrary(with = gens::vec(ArbBinary::arbitrary(), 0..=8))]
    binaries: Vec<ArbBinary>,
    #[arbitrary(with = gens::vec(gens::usize_range(0..=4), 0..=3))]
    package_pats: Vec<usize>,
    #[arbitrary(with = gens::vec(gens::usize_range(0..=4), 0..=3))]
    exclude_pats: Vec<usize>,
    lib: bool,
    bins: bool,
    tests: bool,
    #[arbitrary(with = gens::vec(gens::usize_range(0..=3), 0..=2))]
    test_pats: Vec<usize>,
    #[arbitrary(with = gens::vec(gens::usize_range(0..=7), 0..=3))]
    binary_id_picks: Vec<usize>,
    #[arbitrary(with = gens::usize_range(0..=4))]
    extra_exclude_pat: usize,
}

/// Property: `cargo_test_r::selection::Filters::matches` matches the full specification
/// (package globs, exclude dominance over package & binary_id, binary_id, lib/bins/tests/test
/// target selectors including test globs) and obeys exclude-monotonicity.
#[tear_pbt::test(runs = 300)]
fn cargo_test_r_selection_filters_contract(cx: &mut PropCx, case: FilterCase) {
    let binaries: Vec<SelectedBinary> = case
        .binaries
        .into_iter()
        .enumerate()
        .map(|(i, b)| b.into_selected(i))
        .collect();

    let empty = Filters::default();
    prop_assert!(empty.is_empty());
    for b in &binaries {
        prop_assert!(empty.matches(b), "empty Filters must match every binary");
    }

    let filters = Filters {
        package: case
            .package_pats
            .iter()
            .map(|&i| PKG_PATTERNS[i].to_string())
            .collect(),
        exclude: case
            .exclude_pats
            .iter()
            .map(|&i| PKG_PATTERNS[i].to_string())
            .collect(),
        lib: case.lib,
        bins: case.bins,
        tests: case.tests,
        test: case
            .test_pats
            .iter()
            .map(|&i| TEST_PATTERNS[i].to_string())
            .collect(),
        binary_id: case
            .binary_id_picks
            .iter()
            .filter_map(|&i| binaries.get(i).map(|b| b.binary_id.clone()))
            .collect(),
    };

    cx.collect(if filters.is_empty() {
        "empty-filter"
    } else {
        "active-filter"
    });

    // 1. Exact equivalence with independent specification on every binary.
    for b in &binaries {
        let got = filters.matches(b);
        let want = reference_matches(&filters, b);
        prop_assert_eq!(
            got,
            want,
            "Filters::matches mismatch for {:?} under {:?}",
            b.binary_id,
            filters
        );
    }

    // 2. Exclude dominance: adding an exclude pattern can only shrink or keep the matched set,
    //    and any binary matching that exclude pattern must be rejected even if in `binary_id`.
    let added_pat = PKG_PATTERNS[case.extra_exclude_pat].to_string();
    let mut stricter = Filters {
        package: filters.package.clone(),
        exclude: filters.exclude.clone(),
        lib: filters.lib,
        bins: filters.bins,
        tests: filters.tests,
        test: filters.test.clone(),
        binary_id: filters.binary_id.clone(),
    };
    stricter.exclude.push(added_pat.clone());
    for b in &binaries {
        if simple_glob_match(&added_pat, &b.package_name) {
            prop_assert!(
                !stricter.matches(b),
                "exclude pattern '{added_pat}' failed to reject {}",
                b.binary_id
            );
        }
        if stricter.matches(b) {
            prop_assert!(
                filters.matches(b),
                "adding exclude pattern '{added_pat}' expanded match set to include {}",
                b.binary_id
            );
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum ArgToken {
    DeadlineSplit,
    DeadlineEq,
    KillGraceSplit,
    KillGraceEq,
    InvocationIdSplit,
    InvocationIdEq,
    KeepLeftovers,
    /// Prefix-similar flags that must NOT be stripped!
    DeadlineFoo,
    KeepLeftoversEq,
    CargoPackage,
    CargoRelease,
    /// Always prefixed with `x-` so it can never collide with cargo-test-r flag names.
    OtherFlag(#[arbitrary(with = gens::string_of(gens::char_range('a'..='z'), 1..=6))] String),
}

impl ArgToken {
    fn push_into(&self, out: &mut Vec<String>) {
        match self {
            ArgToken::DeadlineSplit => {
                out.push("--deadline".to_string());
                out.push("10s".to_string());
            }
            ArgToken::DeadlineEq => out.push("--deadline=10s".to_string()),
            ArgToken::KillGraceSplit => {
                out.push("--kill-grace".to_string());
                out.push("2s".to_string());
            }
            ArgToken::KillGraceEq => out.push("--kill-grace=2s".to_string()),
            ArgToken::InvocationIdSplit => {
                out.push("--invocation-id".to_string());
                out.push("inv-1".to_string());
            }
            ArgToken::InvocationIdEq => out.push("--invocation-id=inv-1".to_string()),
            ArgToken::KeepLeftovers => out.push("--keep-leftovers".to_string()),
            ArgToken::DeadlineFoo => out.push("--deadline-foo".to_string()),
            ArgToken::KeepLeftoversEq => out.push("--keep-leftovers=true".to_string()),
            ArgToken::CargoPackage => {
                out.push("-p".to_string());
                out.push("my-crate".to_string());
            }
            ArgToken::CargoRelease => out.push("--release".to_string()),
            ArgToken::OtherFlag(s) => out.push(format!("--x-{s}")),
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct CargoArgsCase {
    #[arbitrary(with = gens::vec(ArgToken::arbitrary(), 0..=8))]
    before_sep: Vec<ArgToken>,
    has_sep: bool,
    /// Tests a dangling `--deadline` with no value at the very end when `!has_sep`.
    trailing_dangling_deadline: bool,
    #[arbitrary(with = gens::vec(ArgToken::arbitrary(), 0..=6))]
    after_sep: Vec<ArgToken>,
}

/// Property: `cargo_test_r::run::cargo_args` strips only cargo-test-r wrapper flags
/// before `--`, leaves prefix-similar flags intact, handles dangling value flags safely,
/// and preserves everything from `--` onward verbatim.
#[tear_pbt::test(runs = 300)]
fn cargo_test_r_cargo_args_stripping_contract(cx: &mut PropCx, case: CargoArgsCase) {
    let mut raw = Vec::new();
    let mut expected = Vec::new();
    for tok in &case.before_sep {
        tok.push_into(&mut raw);
        match tok {
            ArgToken::DeadlineSplit
            | ArgToken::DeadlineEq
            | ArgToken::KillGraceSplit
            | ArgToken::KillGraceEq
            | ArgToken::InvocationIdSplit
            | ArgToken::InvocationIdEq
            | ArgToken::KeepLeftovers => {}
            ArgToken::DeadlineFoo
            | ArgToken::KeepLeftoversEq
            | ArgToken::CargoPackage
            | ArgToken::CargoRelease
            | ArgToken::OtherFlag(_) => {
                tok.push_into(&mut expected);
            }
        }
    }
    if case.has_sep {
        cx.collect("with-separator");
        raw.push("--".to_string());
        expected.push("--".to_string());
        for tok in &case.after_sep {
            tok.push_into(&mut raw);
            tok.push_into(&mut expected);
        }
    } else if case.trailing_dangling_deadline {
        cx.collect("dangling-deadline");
        raw.push("--deadline".to_string());
    } else {
        cx.collect("no-separator");
    }

    let got = cargo_args(&raw);
    prop_assert_eq!(got, expected);
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum DurationUnit {
    Ms,
    S,
    M,
    H,
}

#[derive(Clone, Debug, Arbitrary)]
struct DurationCase {
    #[arbitrary(with = gens::u64_range(0..=10_000))]
    small_val: u64,
    unit: DurationUnit,
    #[arbitrary(with = gens::string().max_len(24))]
    arbitrary_text: String,
}

/// Property: `cargo_test_r::supervise::parse_duration` converts valid `<n><unit>` strings
/// accurately, rejects u64 overflow and invalid formats cleanly, and never panics.
#[tear_pbt::test(runs = 300)]
fn cargo_test_r_parse_duration_contract(cx: &mut PropCx, case: DurationCase) {
    let (suffix, mult) = match case.unit {
        DurationUnit::Ms => ("ms", 1_u64),
        DurationUnit::S => ("s", 1_000_u64),
        DurationUnit::M => ("m", 60_000_u64),
        DurationUnit::H => ("h", 3_600_000_u64),
    };
    let valid_str = format!("{}{suffix}", case.small_val);
    let parsed = parse_duration(&valid_str).expect("valid duration must parse");
    prop_assert_eq!(parsed, Duration::from_millis(case.small_val * mult));

    // Exact overflow boundary for each unit: max valid succeeds, max + 1 fails.
    let max_valid = u64::MAX / mult;
    let max_str = format!("{max_valid}{suffix}");
    prop_assert_eq!(
        parse_duration(&max_str).expect("max valid boundary must parse"),
        Duration::from_millis(max_valid * mult)
    );
    let over = u128::from(max_valid) + 1;
    prop_assert!(parse_duration(&format!("{over}{suffix}")).is_err());

    // Invalid syntactic boundary cases must all be rejected.
    for bad in ["", "ms", "s", "-1s", "+1s", "10 s", "1.5s", "10d", "10MS"] {
        prop_assert!(
            parse_duration(bad).is_err(),
            "parse_duration unexpectedly accepted {bad:?}"
        );
    }

    // Arbitrary text must never panic; if accepted, it must consist strictly of
    // non-empty ASCII digits followed by one of the four units.
    let res = parse_duration(&case.arbitrary_text);
    cx.collect(if res.is_ok() { "arb-ok" } else { "arb-err" });
    if let Ok(dur) = res {
        let matched_unit = [("ms", 1_u64), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)]
            .into_iter()
            .find_map(|(u, m)| case.arbitrary_text.strip_suffix(u).map(|num| (num, m)));
        let Some((num_part, m)) = matched_unit else {
            prop_assert!(
                false,
                "parse_duration accepted unexpected suffix: {:?}",
                case.arbitrary_text
            );
            unreachable!();
        };
        prop_assert!(
            !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit()),
            "parse_duration accepted non-digit prefix: {:?}",
            case.arbitrary_text
        );
        let n: u64 = num_part.parse().unwrap();
        prop_assert_eq!(dur, Duration::from_millis(n * m));
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct CorruptStreamCase {
    #[arbitrary(with = gens::vec(gens::bytes().max_len(80), 0..=6))]
    trailing_chunks: Vec<Vec<u8>>,
    include_valid_start: bool,
    /// Inject a semantically invalid `binary-finished` JSON line carrying a report path
    /// (e.g., wrong seq or finish-without-start) to verify rollback prevents report leaks.
    inject_malformed_report_record: bool,
    truncate_last_newline: bool,
}

/// Property: `cargo_test_r::inspect_events::inspect` never panics on corrupted/arbitrary
/// byte streams, never claims `complete == true` when `outcome.is_none()` or `issues` is
/// non-empty, and never leaks reports from a semantically malformed trailing record.
#[tear_pbt::test(runs = 200)]
fn cargo_test_r_inspect_events_fuzz_resilience(cx: &mut PropCx, case: CorruptStreamCase) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("corrupt.jsonl");
    let mut f = std::fs::File::create(&path).expect("create");

    if case.include_valid_start {
        cx.collect("with-valid-start");
        writeln!(
            f,
            "{{\"v\":1,\"seq\":0,\"time\":\"2026-01-01T00:00:00.000Z\",\"elapsed-ms\":0,\"invocation-id\":\"inv-fuzz\",\"event\":\"invocation-started\",\"binary-ids\":[\"pkg::b0\"]}}"
        )
        .unwrap();
    } else {
        cx.collect("no-valid-start");
    }

    if case.inject_malformed_report_record {
        // Semantically invalid: `binary-finished` without a preceding `binary-started`
        // (and carries a report entry that MUST NOT leak into `insp.reports`).
        writeln!(
            f,
            "{{\"v\":1,\"seq\":1,\"time\":\"2026-01-01T00:00:01.000Z\",\"elapsed-ms\":1,\"invocation-id\":\"inv-fuzz\",\"event\":\"binary-finished\",\"binary-id\":\"pkg::b0\",\"attempt\":1,\"outcome\":\"passed\",\"exit-code\":0,\"signal\":null,\"duration-ms\":1,\"leftovers-killed\":null,\"reports\":[{{\"path\":\"/tmp/leaked.json\",\"format\":\"ctrf\"}}]}}"
        )
        .unwrap();
    }

    for (i, chunk) in case.trailing_chunks.iter().enumerate() {
        f.write_all(chunk).unwrap();
        let is_last = i + 1 == case.trailing_chunks.len();
        if !(is_last && case.truncate_last_newline) {
            f.write_all(b"\n").unwrap();
        }
    }
    drop(f);

    let insp = inspect(&path, Some("inv-fuzz"), Some("ctrf")).expect("inspect must not Err");

    // Invariant 1: `complete` is strictly `outcome.is_some() && issues.is_empty()`.
    prop_assert_eq!(
        insp.complete,
        insp.outcome.is_some() && insp.issues.is_empty()
    );
    prop_assert_eq!(insp.v, 1);

    // Invariant 2: A malformed trailing record carrying reports must NEVER leak into `insp.reports`.
    if case.inject_malformed_report_record {
        prop_assert!(
            !insp.reports.iter().any(|r| r.path == "/tmp/leaked.json"),
            "report from malformed binary-finished leaked into committed prefix: {:?}",
            insp.reports
        );
    }

    // Invariant 3: Reports are always strictly sorted and deduplicated.
    for pair in insp.reports.windows(2) {
        prop_assert!(pair[0] < pair[1], "reports not strictly sorted/deduped");
    }
}

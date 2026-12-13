use serial_test::serial;
use std::time::{Duration, Instant};

#[test]
#[serial]
fn sequential_suites_finish_with_idle_workers() {
    let mut build = std::process::Command::new("cargo");
    build.current_dir(env!("CARGO_MANIFEST_DIR")).args([
        "test",
        "--test",
        "scheduler_fixture",
        "--no-run",
        "--message-format=json",
    ]);
    if !cfg!(feature = "tokio") {
        build.arg("--no-default-features");
    }
    let build = build.output().unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let executable = String::from_utf8(build.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| message["executable"].as_str().map(str::to_owned))
        .expect("scheduler fixture executable");

    for (threads, nocapture) in [(14, false), (14, true), (1, false)] {
        for filtered in [false, true] {
            // Repeat the captured, concurrent case to expose the scheduling race.
            let attempts = if threads == 14 && !nocapture { 10 } else { 1 };
            for attempt in 0..attempts {
                let mut command = std::process::Command::new(&executable);
                command
                    .args([
                        "--include-ignored",
                        "--color",
                        "never",
                        "--test-threads",
                        &threads.to_string(),
                    ])
                    .env("TOKIO_WORKER_THREADS", "14")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                if nocapture {
                    command.arg("--nocapture");
                }
                if filtered {
                    command.args(["sequential::", "parallel::"]);
                }
                let mut child = command.spawn().unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                let timed_out = loop {
                    if child.try_wait().unwrap().is_some() {
                        break false;
                    }
                    if Instant::now() >= deadline {
                        child.kill().unwrap();
                        break true;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                let output = child.wait_with_output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let context = format!(
                    "threads={threads}, nocapture={nocapture}, filtered={filtered}, attempt={attempt}\n{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!timed_out, "scheduler hung: {context}");
                assert!(output.status.success(), "{context}");
                assert!(stdout.contains("7 passed"), "{context}");

                let mut sequential_running = false;
                let mut sequential_finished = 0;
                for line in stdout
                    .lines()
                    .filter(|line| line.contains("::sequential::"))
                {
                    if line.contains("Running test:") {
                        assert!(
                            !sequential_running,
                            "sequential tests overlapped: {context}"
                        );
                        sequential_running = true;
                    } else if line.contains("Finished test:") {
                        assert!(sequential_running, "{context}");
                        sequential_running = false;
                        sequential_finished += 1;
                    }
                }
                assert_eq!(sequential_finished, 4, "{context}");
                assert!(!sequential_running, "{context}");
            }
        }
    }
}

mod ctrf_retry_tests {
    use super::*;
    use serde_json::Value;

    #[test]
    #[serial]
    fn ctrf_preserves_retry_evidence() {
        let root = std::env::current_dir()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        for example in ["example", "example-tokio"] {
            for nocapture in [false, true] {
                for show_output in [false, true] {
                    for scenario in [
                        "pass", "recover", "partial", "fail", "nested", "suite", "mixed",
                        "detached", "prove",
                    ] {
                        if scenario == "nested" && nocapture {
                            continue;
                        }
                        let dir = std::env::temp_dir().join(format!(
                            "test-r-retries-{}-{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_nanos()
                        ));
                        std::fs::create_dir(&dir).unwrap();
                        let mut cmd = std::process::Command::new("cargo");
                        cmd.current_dir(root.join(example))
                            .args([
                                "test",
                                "--test",
                                "tests",
                                "--",
                                if scenario == "suite" {
                                    "retry_suite_evidence"
                                } else if scenario == "prove" {
                                    "retry_non_flaky_evidence"
                                } else {
                                    "retry_evidence"
                                },
                                "--include-ignored",
                                "--test-threads",
                                "1",
                                "--format",
                                "ctrf",
                                "--logfile",
                            ])
                            .arg(dir.join("report.json"))
                            .env("TEST_R_RETRY_SCENARIO", scenario)
                            .env("TEST_R_RETRY_MARKER", dir.join("marker"));
                        if scenario == "mixed" {
                            cmd.arg("retry_forced_capture");
                        }
                        if nocapture {
                            cmd.arg("--nocapture");
                        }
                        if show_output {
                            cmd.arg("--show-output");
                        }
                        if scenario == "nested" || scenario == "suite" {
                            cmd.args(["--flaky-run", "2"]);
                        }
                        let output = cmd.output().unwrap();
                        assert_eq!(
                            output.status.success(),
                            !matches!(scenario, "fail" | "detached" | "prove"),
                            "{example} {scenario} nocapture={nocapture} show_output={show_output}: status={}\nstdout:\n{}\nstderr:\n{}",
                            output.status,
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        );
                        let report_path = std::fs::read_dir(&dir)
                            .unwrap()
                            .map(|entry| entry.unwrap().path())
                            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
                            .unwrap();
                        let report: Value =
                            serde_json::from_slice(&std::fs::read(report_path).unwrap()).unwrap();
                        let results = &report["results"];
                        let logical_count = if scenario == "mixed" { 2 } else { 1 };
                        assert_eq!(results["summary"]["tests"], logical_count);
                        assert_eq!(results["tests"].as_array().unwrap().len(), logical_count);
                        assert_eq!(
                            results["summary"]["failed"],
                            usize::from(matches!(scenario, "fail" | "detached" | "prove"))
                        );
                        let test = results["tests"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|test| {
                                !test["name"]
                                    .as_str()
                                    .unwrap()
                                    .ends_with("::retry_forced_capture")
                            })
                            .unwrap();
                        if scenario == "pass" || scenario == "suite" {
                            assert!(test["extra"].is_null());
                        } else {
                            let attempts = test["extra"]["testR"]["attempts"].as_array().unwrap();
                            assert_eq!(attempts.len(), 2);
                            assert_eq!(test["retries"], 1);
                            for (index, attempt) in attempts.iter().enumerate() {
                                assert_eq!(attempt["attempt"], index + 1);
                                let failed = if scenario == "prove" {
                                    index == 1
                                } else {
                                    index == 0 || matches!(scenario, "fail" | "detached")
                                };
                                assert_eq!(
                                    attempt["status"],
                                    if failed { "failed" } else { "passed" }
                                );
                                assert!(attempt["duration"].is_number());
                                if failed {
                                    assert!(
                                        attempt["message"]
                                            .as_str()
                                            .unwrap()
                                            .contains(&format!("failure invocation {}", index + 1))
                                    );
                                }
                                if !nocapture && (failed || show_output) {
                                    assert_eq!(
                                        attempt["stdout"],
                                        serde_json::json!([format!(
                                            "stdout invocation {}",
                                            index + 1
                                        )])
                                    );
                                    assert!(
                                        attempt["stderr"]
                                            .as_array()
                                            .unwrap()
                                            .iter()
                                            .any(|line| line
                                                == &format!("stderr invocation {}", index + 1))
                                    );
                                    assert!(
                                        !attempt["stdout"]
                                            .to_string()
                                            .contains(&format!("stdout invocation {}", 2 - index))
                                    );
                                } else {
                                    assert!(
                                        attempt["stdout"]
                                            .as_array()
                                            .is_none_or(|lines| lines.is_empty())
                                    );
                                }
                            }
                            if scenario == "detached" {
                                let first = attempts[0]["duration"].as_f64().unwrap();
                                let last = attempts[1]["duration"].as_f64().unwrap();
                                assert!(first >= 350.0);
                                assert!(
                                    last < first,
                                    "final invocation includes prior duration: {first} then {last}"
                                );
                                assert!(test["duration"].as_f64().unwrap() >= first + last);
                            }
                            if scenario == "prove" && !nocapture {
                                let expected = if show_output {
                                    serde_json::json!([
                                        "stdout invocation 1",
                                        "stdout invocation 2"
                                    ])
                                } else {
                                    serde_json::json!(["stdout invocation 2"])
                                };
                                assert_eq!(test["stdout"], expected);
                                assert_eq!(
                                    test["stderr"].to_string().contains("stderr invocation 1"),
                                    show_output
                                );
                            }
                        }
                        if scenario == "mixed" {
                            for stream in [&output.stdout, &output.stderr] {
                                let output = String::from_utf8_lossy(stream);
                                let markers = output
                                    .lines()
                                    .filter(|line| {
                                        line.len() == 36
                                            && line.bytes().enumerate().all(|(index, byte)| {
                                                if [8, 13, 18, 23].contains(&index) {
                                                    byte == b'-'
                                                } else {
                                                    byte.is_ascii_hexdigit()
                                                }
                                            })
                                    })
                                    .count();
                                // Uncaptured workers already print one logical-test finish
                                // marker. Invocation markers must not add terminal noise.
                                assert_eq!(markers, usize::from(nocapture), "{example}: {output}");
                            }
                            let sibling = results["tests"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .find(|test| {
                                    test["name"]
                                        .as_str()
                                        .unwrap()
                                        .ends_with("::retry_forced_capture")
                                })
                                .unwrap();
                            let attempts =
                                sibling["extra"]["testR"]["attempts"].as_array().unwrap();
                            assert_eq!(attempts.len(), 2);
                            assert_eq!(
                                attempts[0]["stdout"],
                                serde_json::json!(["captured sibling invocation 1"])
                            );
                            if show_output {
                                assert_eq!(
                                    attempts[1]["stdout"],
                                    serde_json::json!(["captured sibling invocation 2"])
                                );
                            } else {
                                assert!(
                                    attempts[1]["stdout"]
                                        .as_array()
                                        .is_none_or(|lines| lines.is_empty())
                                );
                            }
                            if show_output {
                                assert_eq!(
                                    sibling["stdout"],
                                    serde_json::json!([
                                        "captured sibling invocation 1",
                                        "captured sibling invocation 2"
                                    ])
                                );
                            }
                        }
                        if scenario == "nested" || scenario == "suite" {
                            let history = &results["extra"]["testR"];
                            assert_eq!(history["suiteAttempt"], 2);
                            assert_eq!(history["complete"], true);
                            let previous = history["previousSuiteAttempts"].as_array().unwrap();
                            assert_eq!(previous.len(), 1);
                            assert_eq!(previous[0]["suiteAttempt"], 1);
                            assert_eq!(previous[0]["summary"]["failed"], 1);
                            if scenario == "nested" {
                                assert_eq!(
                                    previous[0]["tests"][0]["extra"]["testR"]["attempts"][1]["status"],
                                    "failed"
                                );
                            } else {
                                let failed = &previous[0]["tests"][0];
                                assert!(
                                    failed["message"]
                                        .as_str()
                                        .unwrap()
                                        .contains("first suite failure")
                                );
                                if !nocapture {
                                    assert_eq!(
                                        failed["stderr"],
                                        serde_json::json!(["failed suite diagnostic"])
                                    );
                                }
                            }
                        }
                        std::fs::remove_dir_all(dir).unwrap();
                    }
                }
            }
        }
    }
}

mod retry_failed_tests {
    use super::*;

    /// Runs `retry_failed_fixture` with `args` and returns its exit code, the
    /// invocation count of every fixture function, and its CTRF report.
    fn run(
        tokio: bool,
        nocapture: bool,
        args: &[&str],
    ) -> (Option<i32>, Vec<(String, usize)>, serde_json::Value, String) {
        let dir = std::env::temp_dir().join(format!(
            "test-r-retry-failed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut command = std::process::Command::new("cargo");
        command.args([
            "test",
            "--quiet",
            "-p",
            "test-r",
            "--test",
            "retry_failed_fixture",
        ]);
        if !tokio {
            command.arg("--no-default-features");
        }
        command
            .args([
                "--",
                "--include-ignored",
                "--exact",
                "--test-threads",
                "1",
                "--format",
                "ctrf",
            ])
            .args(args)
            .env("TEST_R_RETRY_FAILED_DIR", dir.join("calls"));
        if nocapture {
            command.arg("--nocapture");
        }
        let process = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&process.stdout).into_owned();
        let context = format!(
            "tokio={tokio} nocapture={nocapture} {args:?}\n{stdout}\n{}",
            String::from_utf8_lossy(&process.stderr)
        );
        let mut calls: Vec<_> = std::fs::read_dir(dir.join("calls"))
            .map(|entries| {
                entries
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        let name = path.file_name().unwrap().to_string_lossy().into_owned();
                        (name, std::fs::read_to_string(path).unwrap().len())
                    })
                    .collect()
            })
            .unwrap_or_default();
        calls.sort();
        let report = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .next_back()
            .unwrap_or_default();
        let _ = std::fs::remove_dir_all(dir);
        (process.status.code(), calls, report, context)
    }

    fn calls(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
        let mut expected: Vec<_> = expected.iter().map(|(n, c)| (n.to_string(), *c)).collect();
        expected.sort();
        expected
    }

    #[test]
    #[serial]
    fn retry_failed_reruns_only_retryable_failures() {
        for tokio in [false, true] {
            for nocapture in [false, true] {
                // Recovery: passing tests run once; failed tests rerun until they
                // pass, with a fresh dependency per rerun.
                let (code, actual, report, context) = run(
                    tokio,
                    nocapture,
                    &[
                        "--retry-failed",
                        "2",
                        "passes",
                        "panics_once",
                        "errs_once",
                        "fails_twice",
                        "needs_fresh_dep",
                    ],
                );
                assert_eq!(code, Some(0), "{context}");
                assert_eq!(
                    actual,
                    calls(&[
                        ("passes", 1),
                        ("panics_once", 2),
                        ("errs_once", 2),
                        ("fails_twice", 3),
                        ("needs_fresh_dep", 2),
                        ("fresh_dep", 2)
                    ]),
                    "{context}"
                );
                let results = &report["results"];
                assert_eq!(results["summary"]["tests"], 5, "{context}");
                assert_eq!(results["summary"]["passed"], 5, "{context}");
                for test in results["tests"].as_array().unwrap() {
                    let name = test["name"].as_str().unwrap().rsplit("::").next().unwrap();
                    let failures = match name {
                        "passes" => 0,
                        "fails_twice" => 2,
                        _ => 1,
                    };
                    if failures == 0 {
                        assert!(test["extra"].is_null(), "{context}");
                        continue;
                    }
                    assert_eq!(test["retries"], failures, "{context}");
                    assert_eq!(test["flaky"], true, "{context}");
                    let attempts = test["extra"]["testR"]["attempts"].as_array().unwrap();
                    assert_eq!(attempts.len(), failures + 1, "{context}");
                    for (index, attempt) in attempts.iter().enumerate() {
                        let failed = index < failures;
                        assert_eq!(
                            attempt["status"],
                            if failed { "failed" } else { "passed" },
                            "{context}"
                        );
                        if failed {
                            assert!(
                                attempt["message"]
                                    .as_str()
                                    .unwrap()
                                    .contains(&format!("failure invocation {}", index + 1)),
                                "{context}"
                            );
                        }
                    }
                }

                // Budget: a persistent failure runs 1 + COUNT times and stays failed.
                let (code, actual, report, context) = run(
                    tokio,
                    nocapture,
                    &["--retry-failed", "2", "passes", "always_fails"],
                );
                assert_eq!(code, Some(101), "{context}");
                assert_eq!(
                    actual,
                    calls(&[("passes", 1), ("always_fails", 3)]),
                    "{context}"
                );
                assert_eq!(report["results"]["summary"]["failed"], 1, "{context}");

                // Fail closed: a harness failure or a test with its own flakiness
                // control blocks every retry, including of retryable failures.
                for (blocker, runs) in [
                    ("should_panic_once", 1),
                    ("flaky_exhausts", 2),
                    ("non_flaky_fails", 2),
                ] {
                    let (code, actual, _, context) = run(
                        tokio,
                        nocapture,
                        &["--retry-failed", "2", "panics_once", blocker],
                    );
                    assert_eq!(code, Some(101), "{context}");
                    assert_eq!(
                        actual,
                        calls(&[("panics_once", 1), (blocker, runs)]),
                        "{context}"
                    );
                }
                if tokio {
                    let (code, actual, _, context) = run(
                        tokio,
                        nocapture,
                        &[
                            "--retry-failed",
                            "2",
                            "asynchronous::async_panics_once",
                            "asynchronous::async_times_out_once",
                        ],
                    );
                    assert_eq!(code, Some(101), "{context}");
                    assert_eq!(
                        actual,
                        calls(&[("async_panics_once", 1), ("async_times_out_once", 1)]),
                        "{context}"
                    );
                }

                // Dependency setup failures abort the run instead of retrying.
                let (code, actual, _, context) = run(
                    tokio,
                    nocapture,
                    &["--retry-failed", "2", "needs_broken_dep"],
                );
                assert_ne!(code, Some(0), "{context}");
                assert_eq!(actual, calls(&[("broken_dep", 1)]), "{context}");

                // Without the opt-in nothing is retried.
                let (code, actual, _, context) = run(tokio, nocapture, &["panics_once"]);
                assert_eq!(code, Some(101), "{context}");
                assert_eq!(actual, calls(&[("panics_once", 1)]), "{context}");
            }

            // One total budget: suite-level retries cannot be combined.
            let (code, _, _, context) = run(
                tokio,
                false,
                &["--retry-failed", "2", "--flaky-run", "2", "passes"],
            );
            assert_eq!(code, Some(2), "{context}");
            assert!(context.contains("cannot be used with"), "{context}");
        }
    }
}

mod cargo_tests {
    use super::*;

    #[test]
    #[serial]
    fn dependency_cycles_fail_at_compile_time() {
        let root = std::env::current_dir().unwrap();
        let fixture = std::env::temp_dir().join(format!("test-r-cycles-{}", std::process::id()));
        std::fs::create_dir_all(fixture.join("src")).unwrap();
        std::fs::copy(
            root.parent().unwrap().join("Cargo.lock"),
            fixture.join("Cargo.lock"),
        )
        .unwrap();
        std::fs::write(
            fixture.join("Cargo.toml"),
            format!(
                "[package]\nname = \"dependency-cycle-check\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
                 [workspace]\n[dependencies]\ntest-r = {{ path = {:?}, default-features = false }}\n\
                 [features]\ntokio = [\"test-r/tokio\"]\n",
                root
            ),
        )
        .unwrap();

        let cases = [
            ("self", "#[test_r::test_dep] fn a(_: &A) -> A { A }", false),
            (
                "indirect",
                "#[test_r::test_dep] fn a(_: &B) -> A { A }\n#[test_r::test_dep] fn b(_: &C) -> B { B }\n#[test_r::test_dep] fn c(_: &A) -> C { C }",
                false,
            ),
            (
                "tagged",
                "#[test_r::test_dep(tagged_as = \"one\")] fn a(#[tagged_as(\"two\")] _: &A) -> A { A }\n#[test_r::test_dep(tagged_as = \"two\")] fn b(#[tagged_as(\"one\")] _: &A) -> A { A }",
                false,
            ),
            (
                "acyclic",
                "#[test_r::test_dep(tagged_as = \"one\")] fn a() -> A { A }\n#[test_r::test_dep(tagged_as = \"two\")] fn b(#[tagged_as(\"one\")] _: &A) -> A { A }\nmod inner { use super::{A, C}; test_r::inherit_test_dep!(#[tagged_as(\"two\")] A); #[test_r::test_dep] fn c(#[tagged_as(\"two\")] _: &A) -> C { C } }",
                true,
            ),
            (
                "inherited_inputs_are_not_rebound",
                "#[test_r::test_dep] fn b() -> B { B }\n#[test_r::test_dep] fn a(_: &B) -> A { A }\nmod inner { use super::{A, B}; test_r::inherit_test_dep!(A); #[test_r::test_dep] fn b(_: &A) -> B { B } }",
                true,
            ),
            (
                "rpc_stub_cycle",
                "#[test_r::test_dep(scope = Hosted, worker = rpc(Control))] fn a(_: &ControlStub) -> A { A }",
                false,
            ),
            (
                "both_owner_cycle",
                "#[test_r::test_dep(scope = Hosted, worker = both(Control))] fn a(_: &A) -> A { A }",
                false,
            ),
            (
                "both_stub_cycle",
                "#[test_r::test_dep(scope = Hosted, worker = both(Control))] fn a(_: &ControlStub) -> A { A }",
                false,
            ),
            (
                "hosted_acyclic",
                "#[test_r::test_dep(tagged_as = \"input\")] fn b() -> B { B }\n#[test_r::test_dep(scope = Hosted, worker = both(Control), tagged_as = \"owner\")] fn a(#[tagged_as(\"input\")] _: &B) -> A { A }\n#[test_r::test_dep] fn c(#[tagged_as(\"owner\")] _: &A, #[tagged_as(\"owner\")] _: &ControlStub) -> C { C }",
                true,
            ),
        ];
        let types = r#"
            struct A; struct B; struct C;
            #[test_r::hosted_rpc]
            pub trait Control { fn value(&self) -> u64; }
            impl Control for A { fn value(&self) -> u64 { 0 } }
            impl test_r::core::HostedDep for A {
                fn descriptor(&self) -> Vec<u8> { vec![] }
                fn from_descriptor(_: &[u8]) -> Self { A }
            }
            impl test_r::core::HostedRpcDep for A {
                type Stub = ControlStub;
                fn dispatch(&mut self, method_idx: u32, args: &[u8]) -> Result<Vec<u8>, String> {
                    ControlDispatch::dispatch_control(self, method_idx, args)
                }
                fn build_stub(channel: test_r::core::HostedRpcChannel) -> Self::Stub {
                    ControlStub::new(channel)
                }
            }
        "#;
        for tokio in [false, true] {
            for (name, source, succeeds) in cases {
                let source = if tokio {
                    source.replace("fn ", "async fn ")
                } else {
                    source.to_string()
                };
                std::fs::write(
                    fixture.join("src/lib.rs"),
                    format!("#![allow(dead_code)]\n{types}\n{source}"),
                )
                .unwrap();
                let mut command = std::process::Command::new("cargo");
                command.args(["check", "--tests", "--offline"]);
                if tokio {
                    command.args(["--features", "tokio"]);
                }
                let output = command
                    .current_dir(&fixture)
                    .env("CARGO_TARGET_DIR", root.parent().unwrap().join("target"))
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.success(),
                    succeeds,
                    "{name}, tokio={tokio}: {stderr}"
                );
                if !succeeds {
                    assert!(stderr.contains("cycle detected"), "{name}: {stderr}");
                }
            }
        }
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[serial]
    fn invalid_dependency_labels_fail_at_compile_time() {
        let root = std::env::current_dir().unwrap();
        let fixture = std::env::temp_dir().join(format!("test-r-labels-{}", std::process::id()));
        std::fs::create_dir_all(fixture.join("src")).unwrap();
        std::fs::copy(
            root.parent().unwrap().join("Cargo.lock"),
            fixture.join("Cargo.lock"),
        )
        .unwrap();
        std::fs::write(
            fixture.join("Cargo.toml"),
            format!(
                "[package]\nname = \"dependency-label-check\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
                 [workspace]\n[dependencies]\ntest-r = {{ path = {:?}, default-features = false }}\n",
                root
            ),
        )
        .unwrap();

        let cases = [
            ("valid", r#"label("k", "1"), label("j", "")"#, None),
            (
                "duplicate",
                r#"label("k", "1"), label("k", "2")"#,
                Some("duplicate `label` key `k`"),
            ),
            ("empty_key", r#"label("", "1")"#, Some("must not be empty")),
            ("one_argument", r#"label("k")"#, Some("two string literals")),
            (
                "not_a_literal",
                r#"label("k", 1)"#,
                Some("two string literals"),
            ),
            ("name_value", r#"label = "k""#, Some("two string literals")),
        ];
        for (name, label, expected_error) in cases {
            std::fs::write(
                fixture.join("src/lib.rs"),
                format!("#![allow(dead_code)]\nstruct A;\n#[test_r::test_dep({label})] fn a() -> A {{ A }}\n"),
            )
            .unwrap();
            let output = std::process::Command::new("cargo")
                .args(["check", "--tests", "--offline"])
                .current_dir(&fixture)
                .env("CARGO_TARGET_DIR", root.parent().unwrap().join("target"))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            match expected_error {
                None => assert!(output.status.success(), "{name}: {stderr}"),
                Some(error) => {
                    assert!(!output.status.success(), "{name} must not compile");
                    assert!(stderr.contains(error), "{name}: {stderr}");
                }
            }
        }
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    #[serial]
    fn worker_retry_reporting_matches_direct_execution() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for tokio in [false, true] {
            for (threads, capture) in [(1, false), (1, true), (3, true)] {
                for show_output in [false, true] {
                    let mut command = std::process::Command::new("cargo");
                    command.args(["test", "--quiet", "--test", "retry_fixture"]);
                    if !tokio {
                        command.arg("--no-default-features");
                    }
                    command.args([
                        "--",
                        "--include-ignored",
                        "--format",
                        "ctrf",
                        "--test-threads",
                        &threads.to_string(),
                    ]);
                    if !capture {
                        command.arg("--nocapture");
                    }
                    if show_output {
                        command.arg("--show-output");
                    }
                    let process = command.current_dir(root).output().unwrap();
                    let stdout = String::from_utf8(process.stdout).unwrap();
                    let stderr = String::from_utf8_lossy(&process.stderr);
                    let context = format!(
                        "tokio={tokio}, threads={threads}, capture={capture}, show_output={show_output}\n{stdout}\n{stderr}"
                    );
                    assert_eq!(process.status.code(), Some(101), "{context}");
                    let report: serde_json::Value = serde_json::from_str(&stdout)
                        .unwrap_or_else(|error| panic!("{error}: {context}"));
                    let results = &report["results"];
                    let tests = results["tests"].as_array().unwrap();
                    let factor = if tokio { 2 } else { 1 };
                    assert_eq!(tests.len(), 7 * factor, "{context}");
                    assert_eq!(results["summary"]["passed"], 5 * factor, "{context}");
                    assert_eq!(results["summary"]["failed"], 2 * factor, "{context}");
                    for test in tests {
                        let name = test["name"].as_str().unwrap();
                        let case = name.rsplit("::").next().unwrap();
                        if case.ends_with("recovers") {
                            assert_eq!(test["status"], "passed", "{context}");
                            assert_eq!(test["retries"], 1, "{context}");
                            assert_eq!(test["flaky"], true, "{context}");
                        } else if case.ends_with("exhausts") {
                            assert_eq!(test["status"], "failed", "{context}");
                            assert_eq!(test["retries"], 2, "{context}");
                            assert_eq!(test["flaky"], true, "{context}");
                        } else if case.ends_with("proves") {
                            assert_eq!(test["status"], "passed", "{context}");
                            assert_eq!(test["retries"], 2, "{context}");
                            assert_eq!(test["flaky"], false, "{context}");
                        } else {
                            assert!(case.ends_with("immediate"), "{context}");
                            assert_eq!(test["status"], "passed", "{context}");
                            assert!(test["retries"].is_null(), "{context}");
                            assert!(test["flaky"].is_null(), "{context}");
                        }
                    }
                }
            }

            // Pretty output consumes the same callbacks, including attempt
            // numbers and reasons rather than only CTRF's aggregate count.
            let mut command = std::process::Command::new("cargo");
            command.args(["test", "--quiet", "--test", "retry_fixture"]);
            if !tokio {
                command.arg("--no-default-features");
            }
            let process = command
                .args([
                    "--",
                    "--include-ignored",
                    "--format",
                    "pretty",
                    "--color",
                    "never",
                    "--test-threads",
                    "3",
                ])
                .current_dir(root)
                .output()
                .unwrap();
            assert_eq!(process.status.code(), Some(101));
            let stdout = String::from_utf8(process.stdout).unwrap();
            let repeats: Vec<_> = stdout
                .lines()
                .filter(|line| line.contains("Retrying test:"))
                .collect();
            assert_eq!(repeats.len(), if tokio { 16 } else { 8 }, "{stdout}");
            for line in repeats {
                assert!(!line.contains("immediate"), "{line}");
                assert!(line.contains("[2/3]") || line.contains("[3/3]"), "{line}");
                assert!(
                    line.contains("because test is known to be flaky")
                        || line.contains("to ensure test is not flaky"),
                    "{line}"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn listing_respects_filters_in_both_runners() {
        let cwd = std::env::current_dir().unwrap();
        for (example, crate_name, third_test) in [
            (
                "example",
                "test_r_example",
                "inner::tests::inner_test_works",
            ),
            (
                "example-tokio",
                "test_r_example_tokio",
                "tests::panic_test_1",
            ),
        ] {
            let root = cwd.parent().unwrap().join(example);
            let tagged_tests = vec![
                format!("{crate_name}::tests::it_does_work"),
                format!("{crate_name}::tests::this_too"),
                format!("{crate_name}::{third_test}"),
            ];
            for (filters, mut expected) in [
                (vec![":tag:output_capture_test"], tagged_tests.clone()),
                (
                    vec![":tag:output_capture_test", "--skip", "this_too"],
                    vec![tagged_tests[0].clone(), tagged_tests[2].clone()],
                ),
                (vec![":tag:nonexistent_tag"], vec![]),
                (
                    vec!["tests::this_too", "--exact"],
                    vec![tagged_tests[1].clone()],
                ),
            ] {
                let process = std::process::Command::new("cargo")
                    .args(["test", "--lib", "--", "--list"])
                    .args(&filters)
                    .current_dir(&root)
                    .output()
                    .unwrap();
                assert!(
                    process.status.success(),
                    "{example} {filters:?}: {}",
                    String::from_utf8_lossy(&process.stderr)
                );
                let stdout = String::from_utf8(process.stdout).unwrap();
                let mut listed: Vec<_> = stdout
                    .lines()
                    .filter(|line| line.starts_with(&format!("{crate_name}::")))
                    .map(str::to_owned)
                    .collect();
                listed.sort();
                expected.sort();
                assert_eq!(listed, expected, "{example} {filters:?}: {stdout}");
                assert!(stdout.contains(&format!("{} tests", expected.len())));
            }
        }
    }

    #[test]
    #[serial]
    fn flaky_returned_errors_are_retried() {
        for tokio in [false, true] {
            for nocapture in [false, true] {
                let mut cases = vec![
                    ("attribute_sync", 2, true),
                    ("sync_transient", 2, true),
                    ("sync_persistent", 3, false),
                    ("sync_success", 1, true),
                    ("sync_unmarked", 1, false),
                    ("sync_panic", 2, true),
                ];
                if tokio {
                    cases.extend([
                        ("attribute_async", 2, true),
                        ("async_transient", 2, true),
                        ("async_persistent", 3, false),
                        ("async_success", 1, true),
                        ("async_unmarked", 1, false),
                        ("async_panic", 2, true),
                        ("async_timeout", 1, false),
                    ]);
                }
                for (name, attempts, passed) in cases {
                    let mut command = std::process::Command::new("cargo");
                    command.args(["test", "-p", "test-r", "--test", "flaky_fixture"]);
                    command.arg(if tokio {
                        "--all-features"
                    } else {
                        "--no-default-features"
                    });
                    let full_name = if name.starts_with("attribute_") {
                        name.to_string()
                    } else {
                        format!("generated::{name}")
                    };
                    command.args([
                        "--",
                        &full_name,
                        "--exact",
                        "--include-ignored",
                        "--test-threads",
                        "1",
                        "--format",
                        "ctrf",
                        "--show-output",
                    ]);
                    if nocapture {
                        command.arg("--nocapture");
                    }
                    let process = command.output().unwrap();
                    let stdout = String::from_utf8(process.stdout).unwrap();
                    let stderr = String::from_utf8(process.stderr).unwrap();
                    let context =
                        format!("{name}, tokio={tokio}, nocapture={nocapture}\n{stdout}\n{stderr}");
                    assert_eq!(
                        process.status.code(),
                        Some(if passed { 0 } else { 101 }),
                        "{context}"
                    );
                    let report = stdout
                        .lines()
                        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                        .expect(&context);
                    let tests = report["results"]["tests"].as_array().unwrap();
                    assert_eq!(tests.len(), 1, "{context}");
                    let test = &tests[0];
                    assert_eq!(
                        test["status"],
                        if passed { "passed" } else { "failed" },
                        "{context}"
                    );
                    assert_eq!(
                        test["retries"].as_u64().unwrap_or(0),
                        attempts - 1,
                        "{context}"
                    );
                    let output = if nocapture {
                        stdout.clone()
                    } else {
                        test["stdout"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|line| line.as_str().unwrap())
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    assert_eq!(
                        output
                            .lines()
                            .filter(|line| line.starts_with("ATTEMPT "))
                            .count() as u64,
                        attempts,
                        "{context}"
                    );
                    assert!(output.contains(&format!("ATTEMPT {attempts}")), "{context}");
                    if name.ends_with("persistent") || name.ends_with("unmarked") {
                        assert_eq!(
                            test["message"],
                            format!("error on attempt {attempts}"),
                            "{context}"
                        );
                    } else if name.ends_with("timeout") {
                        assert_eq!(test["message"], "Test timed out", "{context}");
                    }
                }
            }
        }
    }

    #[test]
    #[serial]
    fn can_run_sync_examples() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("--")
            .arg("--skip")
            .arg("other::tests::result_based_test_err")
            .arg("--skip")
            .arg("tests::it_does_work")
            .current_dir(root)
            .status()
            .unwrap();

        assert_eq!(process.code(), Some(0));
    }

    #[test]
    #[serial]
    fn can_run_async_examples() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("--")
            .arg("--skip")
            .arg("inner::tests::sleeping_test_3_timeout")
            .arg("--skip")
            .arg("inner::tests::sleeping_test_3_timeout_hr")
            .arg("--skip")
            .arg("tests::it_does_work")
            .arg("--skip")
            .arg("tests::panic_test_2b")
            .arg("--skip")
            .arg("tests::result_based_test_err")
            .arg("--skip")
            .arg("suite_timeout_tests::suite_timeout_exceeds")
            .arg("--skip")
            .arg("suite_timeout_macro_tests::suite_timeout_macro_exceeds")
            .current_dir(root)
            .status()
            .unwrap();

        assert_eq!(process.code(), Some(0));
    }

    #[test]
    #[serial]
    fn exit_code_is_101_on_failure() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("tests::it_does_work")
            .current_dir(root)
            .status()
            .unwrap();

        assert_eq!(process.code(), Some(101));
    }

    #[test]
    #[serial]
    fn async_output_capturing_works() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:output_capture_test")
            .arg("--")
            .arg("--format")
            .arg("json")
            .arg("--show-output")
            .current_dir(root)
            .output()
            .unwrap();

        let mut output_it_does_work = "".to_string();
        let mut output_this_too = "".to_string();
        let mut output_panic_test_1 = "".to_string();

        let output = String::from_utf8(process.stdout).unwrap();
        for line in output.lines() {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(line)
            {
                let event = map.get("event").unwrap().as_str().unwrap();
                if (event == "ok" || event == "failed")
                    && let Some(serde_json::Value::String(s)) = map.get("name")
                {
                    if s == "test_r_example_tokio::tests::it_does_work" {
                        output_it_does_work =
                            map.get("stdout").unwrap().as_str().unwrap().to_string();
                    } else if s == "test_r_example_tokio::tests::this_too" {
                        output_this_too = map.get("stdout").unwrap().as_str().unwrap().to_string();
                    } else if s == "test_r_example_tokio::tests::panic_test_1" {
                        output_panic_test_1 =
                            map.get("stdout").unwrap().as_str().unwrap().to_string();
                    }
                }
            }
        }

        assert!(output_it_does_work.contains("Print from 'it_does_work'\n"));
        assert!(output_it_does_work.contains("Stderr from 'it_does_work'\n"));
        assert!(output_this_too.contains("Print from 'this_too'"));
        assert!(output_this_too.contains("Stderr from 'this_too'"));
        assert!(output_panic_test_1.contains("Print from 'panic_test_1'"));
        assert!(output_panic_test_1.contains("Stderr from 'panic_test_1'"));
    }

    #[test]
    #[serial]
    fn sync_output_capturing_works() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:output_capture_test")
            .arg("--")
            .arg("--format")
            .arg("json")
            .arg("--show-output")
            .current_dir(root)
            .output()
            .unwrap();

        let mut output_it_does_work = "".to_string();
        let mut output_this_too = "".to_string();
        let mut output_inner_test_works = "".to_string();

        let output = String::from_utf8(process.stdout).unwrap();
        for line in output.lines() {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(line)
            {
                let event = map.get("event").unwrap().as_str().unwrap();
                if (event == "ok" || event == "failed")
                    && let Some(serde_json::Value::String(s)) = map.get("name")
                {
                    if s == "test_r_example::tests::it_does_work" {
                        output_it_does_work =
                            map.get("stdout").unwrap().as_str().unwrap().to_string();
                    } else if s == "test_r_example::tests::this_too" {
                        output_this_too = map.get("stdout").unwrap().as_str().unwrap().to_string();
                    } else if s == "test_r_example::inner::tests::inner_test_works" {
                        output_inner_test_works =
                            map.get("stdout").unwrap().as_str().unwrap().to_string();
                    }
                }
            }
        }

        assert!(output_it_does_work.contains("Print from 'it_does_work'\n"));
        assert!(output_it_does_work.contains("Stderr from 'it_does_work'\n"));
        assert!(output_this_too.contains("Print from 'this_too'"));
        assert!(output_this_too.contains("Stderr from 'this_too'"));
        assert!(output_inner_test_works.contains("Print from inner test"));
        assert!(output_inner_test_works.contains("Stderr from inner test"));
    }

    #[test]
    #[serial]
    fn nested_module_can_be_executed_by_suite_tag() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:a")
            .arg("--")
            .arg("--format")
            .arg("json")
            .arg("--show-output")
            .current_dir(root)
            .output()
            .unwrap();

        let output = String::from_utf8(process.stdout).unwrap();

        let mut found = false;
        for line in output.lines() {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(line)
            {
                let event = map.get("event").unwrap().as_str().unwrap();
                if event == "ok"
                    && let Some(serde_json::Value::String(name)) = map.get("name")
                    && name == "test_r_example::other::tests::nested::nested_module_test_works"
                {
                    found = true;
                    break;
                }
            }
        }
        assert!(found)
    }

    #[test]
    #[serial]
    fn nested_module_can_be_executed_by_standalone_suite_tag() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:b")
            .arg("--")
            .arg("--format")
            .arg("json")
            .arg("--show-output")
            .current_dir(root)
            .output()
            .unwrap();

        let output = String::from_utf8(process.stdout).unwrap();
        let mut found = false;
        for line in output.lines() {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(line)
            {
                let event = map.get("event").unwrap().as_str().unwrap();
                if event == "ok"
                    && let Some(serde_json::Value::String(name)) = map.get("name")
                    && name == "test_r_example::other::tests::nested::nested_module_test_works"
                {
                    found = true;
                    break;
                }
            }
        }
        assert!(found)
    }

    #[test]
    #[serial]
    fn nested_module_can_be_executed_by_nested_suite_tag() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:c")
            .arg("--")
            .arg("--format")
            .arg("json")
            .arg("--show-output")
            .current_dir(root)
            .output()
            .unwrap();

        let output = String::from_utf8(process.stdout).unwrap();
        let mut found = false;
        for line in output.lines() {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(line)
            {
                let event = map.get("event").unwrap().as_str().unwrap();
                if event == "ok"
                    && let Some(serde_json::Value::String(name)) = map.get("name")
                    && name == "test_r_example::other::tests::nested::nested_module_test_works"
                {
                    found = true;
                    break;
                }
            }
        }
        assert!(found)
    }
}

mod timing_tests {
    use super::*;

    #[test]
    #[serial]
    fn timeout_works() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        let start = Instant::now();
        let _process = std::process::Command::new("cargo")
            .arg("test")
            .arg("inner::tests::sleeping_test_3_timeout")
            .arg("--")
            .arg("--exact")
            .current_dir(root)
            .status()
            .unwrap();
        let elapsed = start.elapsed();

        assert!(elapsed < Duration::from_secs(15));
    }

    #[test]
    #[serial]
    fn suite_timeout_attribute_works() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        // Keep compilation and Cargo lock waits outside the execution deadline.
        let build = std::process::Command::new("cargo")
            .args(["test", "--lib", "--no-run", "--message-format=json"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "Example build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let executable = String::from_utf8(build.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find_map(|message| {
                (message["reason"] == "compiler-artifact" && message["profile"]["test"] == true)
                    .then(|| message["executable"].as_str().map(std::path::PathBuf::from))
                    .flatten()
            })
            .expect("Cargo did not report the example library test executable");

        let start = Instant::now();
        let process = std::process::Command::new(&executable)
            .arg("suite_timeout_tests::suite_timeout_exceeds")
            .arg("--exact")
            .current_dir(&root)
            .output()
            .unwrap();
        let elapsed = start.elapsed();
        let stdout = String::from_utf8_lossy(&process.stdout);
        let stderr = String::from_utf8_lossy(&process.stderr);

        // The test should fail due to timeout, and it should complete quickly (not wait 30s)
        assert!(
            !process.status.success() && stdout.contains("suite_timeout_exceeds (Test timed out)"),
            "Expected the suite timeout to fail the test: {}\n{stdout}\n{stderr}",
            process.status
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "Suite timeout took {elapsed:?}\n{stdout}\n{stderr}"
        );

        // A short test in the same suite should pass
        let process = std::process::Command::new(&executable)
            .arg("suite_timeout_tests::suite_timeout_short_test")
            .arg("--exact")
            .current_dir(&root)
            .status()
            .unwrap();
        assert_eq!(process.code(), Some(0));

        // A test with its own per-test timeout should use the per-test timeout (override)
        let process = std::process::Command::new(&executable)
            .arg("suite_timeout_tests::suite_timeout_overridden")
            .arg("--exact")
            .current_dir(&root)
            .status()
            .unwrap();
        assert_eq!(process.code(), Some(0));
    }

    #[test]
    #[serial]
    fn suite_timeout_macro_works() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        let start = Instant::now();
        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("suite_timeout_macro_tests::suite_timeout_macro_exceeds")
            .arg("--")
            .arg("--exact")
            .current_dir(&root)
            .status()
            .unwrap();
        let elapsed = start.elapsed();

        assert_ne!(process.code(), Some(0));
        assert!(elapsed < Duration::from_secs(15));

        // A short test in the same suite should pass
        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("suite_timeout_macro_tests::suite_timeout_macro_short_test")
            .arg("--")
            .arg("--exact")
            .current_dir(&root)
            .status()
            .unwrap();
        assert_eq!(process.code(), Some(0));
    }
}

mod lazy_dep_pruning_tests {
    use super::*;

    fn run_example_test(filter: &str) -> String {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(filter)
            .arg("--")
            .arg("--exact")
            .arg("--nocapture")
            .current_dir(root)
            .output()
            .unwrap();

        assert_eq!(
            process.status.code(),
            Some(0),
            "Test failed: {}",
            String::from_utf8_lossy(&process.stderr)
        );

        let stdout = String::from_utf8(process.stdout).unwrap();
        let stderr = String::from_utf8(process.stderr).unwrap();
        format!("{stdout}{stderr}")
    }

    #[test]
    #[serial]
    fn unused_deps_are_not_created() {
        let output = run_example_test("lazy_dep_pruning::test_uses_dep_a");

        assert!(
            output.contains("LAZY_DEPS_MARKER: Creating DepA"),
            "DepA should be created"
        );
        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepB"),
            "DepB should NOT be created"
        );
        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepC"),
            "DepC should NOT be created"
        );
    }

    #[test]
    #[serial]
    fn no_deps_created_when_test_uses_none() {
        let output = run_example_test("lazy_dep_pruning::test_uses_none");

        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepA"),
            "DepA should NOT be created"
        );
        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepB"),
            "DepB should NOT be created"
        );
        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepC"),
            "DepC should NOT be created"
        );
    }

    #[test]
    #[serial]
    fn transitive_deps_are_kept() {
        let output = run_example_test("lazy_dep_pruning::test_uses_dep_c");

        assert!(
            output.contains("LAZY_DEPS_MARKER: Creating DepA"),
            "DepA should be created (transitive dep of DepC)"
        );
        assert!(
            !output.contains("LAZY_DEPS_MARKER: Creating DepB"),
            "DepB should NOT be created"
        );
        assert!(
            output.contains("LAZY_DEPS_MARKER: Creating DepC"),
            "DepC should be created"
        );
    }

    #[test]
    #[serial]
    fn all_deps_created_when_both_used() {
        let output = run_example_test("lazy_dep_pruning::test_uses_both");

        assert!(
            output.contains("LAZY_DEPS_MARKER: Creating DepA"),
            "DepA should be created"
        );
        assert!(
            output.contains("LAZY_DEPS_MARKER: Creating DepB"),
            "DepB should be created"
        );
    }

    /// `matrix_suite!` multiplies tests at runtime (Strategy B). Verify via
    /// `--list` that each `&DbDep`-taking test in `matrix_suite_example`
    /// appears once per case with the `<test>_<case>` naming, that the
    /// non-`DbDep`-taking `no_dep_test` is NOT multiplied, and that the
    /// `:tag:db_postgres` / `:tag:db_sqlite` selectors resolve to the right
    /// subsets.
    #[test]
    #[serial]
    fn matrix_suite_list_multiplies_tests() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("--")
            .arg("--list")
            .current_dir(&root)
            .output()
            .unwrap();

        // `--list` always exits 0 regardless of whether some tests would fail.
        assert_eq!(
            process.status.code(),
            Some(0),
            "cargo test -- --list should exit 0; stderr: {}",
            String::from_utf8_lossy(&process.stderr)
        );

        let stdout = String::from_utf8_lossy(&process.stdout);

        // Each DbDep-taking test is multiplied into a postgres + sqlite case.
        for needle in [
            "matrix_features_e2e::matrix_suite_example::thing_one_postgres",
            "matrix_features_e2e::matrix_suite_example::thing_one_sqlite",
            "matrix_features_e2e::matrix_suite_example::thing_two_postgres",
            "matrix_features_e2e::matrix_suite_example::thing_two_sqlite",
        ] {
            assert!(
                stdout.contains(needle),
                "`--list` should contain `{needle}`, got:\n{stdout}"
            );
        }

        // The non-DbDep test runs exactly once — it must NOT be multiplied.
        assert!(
            stdout.contains("matrix_features_e2e::matrix_suite_example::no_dep_test"),
            "`--list` should contain the unmultiplied `no_dep_test`, got:\n{stdout}"
        );
        assert!(
            !stdout.contains("matrix_features_e2e::matrix_suite_example::no_dep_test_postgres"),
            "`no_dep_test` must not be multiplied, but a `_postgres` variant appeared:\n{stdout}"
        );
        assert!(
            !stdout.contains("matrix_features_e2e::matrix_suite_example::no_dep_test_sqlite"),
            "`no_dep_test` must not be multiplied, but a `_sqlite` variant appeared:\n{stdout}"
        );
    }

    /// Running the example with `:tag:db_sqlite` selects exactly the
    /// `_sqlite`-suffixed matrix cases (plus any other sqlite-tagged tests)
    /// and they all pass.
    #[test]
    #[serial]
    fn matrix_suite_tag_selector_runs_only_sqlite_cases() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg(":tag:db_sqlite")
            .current_dir(&root)
            .status()
            .unwrap();

        assert_eq!(
            process.code(),
            Some(0),
            "selecting :tag:db_sqlite should run only sqlite matrix cases and pass"
        );
    }
}

mod nocapture_no_spawn_workers_tests {
    use super::*;

    /// Regression: when the tokio runner runs in `--nocapture` mode (which
    /// forces `spawn_workers = false`), every `Cloneable` dep constructor
    /// must run exactly once end-to-end. Historically the runner would
    /// compute the Cloneable wire bytes in
    /// `collect_parent_shared_dependencies_async` (running the constructor
    /// once), then discard those bytes — so `materialize_deps` re-ran the
    /// constructor a second time inside the execution tree.
    ///
    /// The example-tokio fixture
    /// `sharing::cloneable_no_double_init::tests::cloneable_no_double_init_test`
    /// prints a unique marker every time its Cloneable constructor runs.
    /// We invoke that fixture under `--nocapture` and grep-count the marker
    /// on stdout: it must appear exactly once.
    /// End-to-end regression for the parent-side host-capture path
    /// (see `test-r-core/src/host_capture.rs`). The fixture in
    /// `example/src/sharing/host_capture_demo.rs` defines a
    /// `HostedRpc` dep whose owner:
    ///   * spawns a background thread that `println!`s
    ///     `HOST_BG_THREAD_TICK` every 20ms, and
    ///   * `println!`s `HOST_DISPATCH_HIT` from inside `dispatch`.
    ///
    /// Both lines originate in the **parent** process (not in any
    /// worker subprocess), so before host capture they were either
    /// silently dropped by `cargo test`'s outer capture or, worse,
    /// corrupting the structured `--format=json`/`junit` output.
    ///
    /// We run the fixture with `--show-output` (pretty mode) so the
    /// per-test captured output is printed. The host-capture pipeline
    /// must:
    ///   1. collect lines emitted in the parent during the test's
    ///      window;
    ///   2. surface them tagged `[host]` inside the test's
    ///      `---- … stdout/err ----` block.
    ///
    /// Both markers must appear at least once.
    #[test]
    #[serial]
    fn host_capture_surfaces_parent_side_output_under_pretty_format() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("sharing::host_capture_demo::tests::host_capture_demo_emits_both_markers")
            .arg("--")
            .arg("--exact")
            .arg("--show-output")
            .current_dir(&root)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&process.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&process.stderr).into_owned();

        assert_eq!(
            process.status.code(),
            Some(0),
            "fixture test must pass; stderr:\n{stderr}\nstdout:\n{stdout}"
        );

        let combined = format!("{stdout}{stderr}");
        assert!(
            combined.contains("[host] HOST_DISPATCH_HIT"),
            "host-capture must surface the dispatcher print as `[host] HOST_DISPATCH_HIT` \
             under the test's captured output block.\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            combined.contains("[host] HOST_BG_THREAD_TICK"),
            "host-capture must surface the background-thread print as \
             `[host] HOST_BG_THREAD_TICK` under the test's captured output block.\n\
             stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    #[serial]
    fn cloneable_constructor_runs_once_under_nocapture() {
        let cwd = std::env::current_dir().unwrap();
        let root = cwd.parent().unwrap().join("example-tokio");

        let process = std::process::Command::new("cargo")
            .arg("test")
            .arg("sharing::cloneable_no_double_init::tests::cloneable_no_double_init_test")
            .arg("--")
            .arg("--exact")
            .arg("--nocapture")
            .current_dir(&root)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&process.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&process.stderr).into_owned();

        assert_eq!(
            process.status.code(),
            Some(0),
            "fixture test must pass under --nocapture; stderr:\n{stderr}\nstdout:\n{stdout}"
        );

        let marker = "CLONEABLE_NO_DOUBLE_INIT_MARKER: build_probe()";
        let combined = format!("{stdout}{stderr}");
        let marker_count = combined.matches(marker).count();

        assert_eq!(
            marker_count, 1,
            "Cloneable constructor must run exactly once in --nocapture mode, \
             but the marker `{marker}` appeared {marker_count} time(s) on the \
             test runner's output.\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

mod discovery_tests {
    use serde_json::Value;
    use serial_test::serial;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    /// Builds the discovery fixture with the sync (`tokio == false`) or the
    /// Tokio runner and returns its executable.
    fn fixture(tokio: bool) -> PathBuf {
        let mut build = Command::new("cargo");
        build.current_dir(env!("CARGO_MANIFEST_DIR")).args([
            "test",
            "--test",
            "discovery_fixture",
            "--no-run",
            "--message-format=json",
        ]);
        if !tokio {
            build.arg("--no-default-features");
        }
        let build = build.output().unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        String::from_utf8(build.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .expect("discovery fixture executable")
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("test-r-discovery-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(executable: &Path, args: &[&str], markers: &Path) -> Output {
        Command::new(executable)
            .args(args)
            .env("DISCOVERY_MARKERS", markers)
            .output()
            .unwrap()
    }

    fn markers(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn with_prefix(markers: &[String], prefix: &str) -> BTreeSet<String> {
        markers
            .iter()
            .filter_map(|marker| marker.strip_prefix(prefix).map(str::to_owned))
            .collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// Discovers `selection`, checks discovery constructed and ran nothing,
    /// then runs the same selection for real and checks the report's
    /// retained constructors and runnable cases match what executed.
    fn discover_and_compare(
        executable: &Path,
        dir: &Path,
        runtime: &str,
        selection: &[&str],
    ) -> Value {
        let tag = selection.join("_").replace([':', '/'], "_");
        let report = dir.join(format!("report-{tag}.json"));
        let discovery_markers = dir.join(format!("discovery-markers-{tag}"));
        let mut args = vec!["--discover-to", report.to_str().unwrap()];
        args.extend_from_slice(selection);
        let output = run(executable, &args, &discovery_markers);
        assert!(
            output.status.success(),
            "discovery of {selection:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let observed = markers(&discovery_markers);
        assert!(
            !observed.is_empty() && observed.iter().all(|marker| marker == "generator"),
            "discovery of {selection:?} may only run generators, observed {observed:?}"
        );
        let document: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
        assert_eq!(document["format"], "test-r-discovery");
        assert_eq!(document["version"], 1);
        assert_eq!(document["harness"]["runtime"], runtime);

        let run_markers = dir.join(format!("run-markers-{tag}"));
        let output = run(executable, selection, &run_markers);
        assert!(
            output.status.success(),
            "run of {selection:?} failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let observed = markers(&run_markers);
        let retained: BTreeSet<String> = document["retained"]
            .as_array()
            .unwrap()
            .iter()
            .map(|dep| dep["labels"]["fixture.ctor"].as_str().unwrap().to_owned())
            .collect();
        // The planner retains an ignored case's setup. Captured runs skip it
        // before dispatching to a worker; `--nocapture` runs construct it.
        let constructed = with_prefix(&observed, "ctor:");
        if document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|case| case["ignored"] == true)
        {
            assert!(
                constructed.is_subset(&retained),
                "constructors run for {selection:?} are not all retained: {constructed:?} vs {retained:?}"
            );
        } else {
            assert_eq!(
                constructed, retained,
                "constructors run for {selection:?} differ from the retained set"
            );
        }
        let runnable: BTreeSet<String> = document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| case["ignored"] == false)
            .map(|case| case["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            with_prefix(&observed, "body:"),
            runnable,
            "test bodies run for {selection:?} differ from the runnable cases"
        );
        document
    }

    fn case<'a>(document: &'a Value, name: &str) -> &'a Value {
        document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name)
            .unwrap_or_else(|| panic!("no case {name} in {document:#}"))
    }

    fn retained<'a>(document: &'a Value, ctor: &str, module: &str) -> &'a Value {
        document["retained"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dep| dep["labels"]["fixture.ctor"] == ctor && dep["module"] == module)
            .unwrap_or_else(|| panic!("no retained {module}::{ctor} in {document:#}"))
    }

    fn ctor_labels(document: &Value) -> BTreeSet<String> {
        document["retained"]
            .as_array()
            .unwrap()
            .iter()
            .map(|dep| dep["labels"]["fixture.ctor"].as_str().unwrap().to_owned())
            .collect()
    }

    fn case_names(document: &Value) -> Vec<&str> {
        document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| case["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    #[serial]
    fn discovery_matches_constructed_dependencies_in_both_runners() {
        for (tokio, runtime) in [(false, "sync"), (true, "tokio")] {
            let executable = fixture(tokio);
            let dir = scratch(runtime);

            // A matrix case retains only its own backend and the shared base.
            for selection in [
                &[":tag:backend_gc"][..],
                &["matrix::matrix::matrix_gc", "--exact"][..],
            ] {
                let document = discover_and_compare(&executable, &dir, runtime, selection);
                assert_eq!(case_names(&document), ["matrix::matrix::matrix_gc"]);
                assert_eq!(ctor_labels(&document), set(&["base", "guest_gc"]));
                let gc = retained(&document, "guest_gc", "");
                let base = retained(&document, "base", "");
                assert_eq!(
                    case(&document, "matrix::matrix::matrix_gc")["direct"],
                    serde_json::json!([gc["id"]])
                );
                assert_eq!(gc["inputs"], serde_json::json!([base["id"]]));
                assert_eq!(gc["labels"]["fixture.wasm"], "guest_gc");
                assert_eq!(
                    case(&document, "matrix::matrix::matrix_gc")["tags"],
                    serde_json::json!(["backend_gc"])
                );
            }

            // Known empty needs, no matches, and an ignored case.
            let document =
                discover_and_compare(&executable, &dir, runtime, &["plain::empty", "--exact"]);
            assert_eq!(
                case(&document, "plain::empty")["direct"],
                serde_json::json!([])
            );
            assert_eq!(document["retained"], serde_json::json!([]));

            let document = discover_and_compare(&executable, &dir, runtime, &["no_such_test"]);
            assert_eq!(document["cases"], serde_json::json!([]));
            assert_eq!(document["retained"], serde_json::json!([]));

            let document =
                discover_and_compare(&executable, &dir, runtime, &["plain::skipped", "--exact"]);
            assert_eq!(case(&document, "plain::skipped")["ignored"], true);
            assert_eq!(ctor_labels(&document), set(&["base", "guest_plain"]));
            // `literal` and `tt` macro fragments both reach the label.
            assert_eq!(
                retained(&document, "guest_plain", "")["labels"],
                serde_json::json!({
                    "fixture.ctor": "guest_plain",
                    "fixture.tag": "plain",
                    "fixture.wasm": "guest_plain",
                })
            );
            let nocapture_markers = dir.join("skipped-nocapture-markers");
            let output = run(
                &executable,
                &["plain::skipped", "--exact", "--nocapture"],
                &nocapture_markers,
            );
            assert!(output.status.success());
            let observed = markers(&nocapture_markers);
            assert_eq!(with_prefix(&observed, "ctor:"), ctor_labels(&document));
            assert!(with_prefix(&observed, "body:").is_empty());

            // Shadowing resolves at the lexical node; constructor inputs at
            // the constructor's node.
            let document = discover_and_compare(&executable, &dir, runtime, &["shadow::"]);
            let outer = retained(&document, "outer_local", "shadow");
            let inner = retained(&document, "inner_local", "shadow::inner");
            let base = retained(&document, "base", "");
            assert_eq!(outer["name"], inner["name"]);
            assert_eq!(
                case(&document, "shadow::outer_uses_local")["direct"],
                serde_json::json!([outer["id"]])
            );
            assert_eq!(
                case(&document, "shadow::inner::inner_uses_local")["direct"],
                serde_json::json!([inner["id"]])
            );
            assert_eq!(
                case(&document, "shadow::inner::inner_inherits_base")["direct"],
                serde_json::json!([base["id"]])
            );
            assert_eq!(inner["inputs"], serde_json::json!([base["id"]]));

            let document =
                discover_and_compare(&executable, &dir, runtime, &["shadow::", "--skip", "inner"]);
            assert_eq!(case_names(&document), ["shadow::outer_uses_local"]);
            assert_eq!(ctor_labels(&document), set(&["outer_local"]));

            // A generated case with unknown needs keeps ancestor setup.
            let document = discover_and_compare(&executable, &dir, runtime, &["generated::"]);
            assert_eq!(
                case(&document, "generated::dynamic::opaque")["direct"],
                Value::Null
            );
            assert_eq!(
                case(&document, "generated::dynamic::known")["direct"],
                serde_json::json!([])
            );
            assert_eq!(
                ctor_labels(&document),
                set(&["base", "gen_scoped", "guest_gc", "guest_plain", "unused"])
            );

            // Hosted halves are companions, not constructor inputs.
            let document = discover_and_compare(&executable, &dir, runtime, &["hosted::"]);
            let input = retained(&document, "hosted_input", "hosted");
            let halves: Vec<&Value> = document["retained"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|dep| dep["labels"]["fixture.ctor"] == "hosted_owner")
                .collect();
            assert_eq!(halves.len(), 2);
            let (stub, owner) = if halves[0]["scope"] == "hosted_rpc" {
                (halves[0], halves[1])
            } else {
                (halves[1], halves[0])
            };
            assert_eq!(stub["scope"], "hosted_rpc");
            assert_eq!(owner["scope"], "hosted");
            assert_eq!(
                case(&document, "hosted::uses_stub")["direct"],
                serde_json::json!([stub["id"]])
            );
            assert_eq!(stub["companions"], serde_json::json!([owner["id"]]));
            assert_eq!(owner["companions"], serde_json::json!([stub["id"]]));
            assert_eq!(stub["inputs"], serde_json::json!([input["id"]]));
            assert_eq!(owner["inputs"], serde_json::json!([input["id"]]));

            let document = discover_and_compare(&executable, &dir, runtime, &[]);
            assert_eq!(document["cases"].as_array().unwrap().len(), 11);

            // The same invocation produces byte-identical reports.
            let first = dir.join("stable-1.json");
            let second = dir.join("stable-2.json");
            let throwaway = dir.join("stable-markers");
            for path in [&first, &second] {
                let output = run(
                    &executable,
                    &["--discover-to", path.to_str().unwrap(), "--include-ignored"],
                    &throwaway,
                );
                assert!(output.status.success());
            }
            assert_eq!(
                std::fs::read(&first).unwrap(),
                std::fs::read(&second).unwrap()
            );
            let document: Value = serde_json::from_slice(&std::fs::read(&first).unwrap()).unwrap();
            assert_eq!(document["selection"]["include_ignored"], true);

            // Refusals leave no report behind and never replace one.
            let output = run(
                &executable,
                &["--discover-to", first.to_str().unwrap(), "plain::"],
                &throwaway,
            );
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("already exists"));
            assert_eq!(
                std::fs::read(&first).unwrap(),
                std::fs::read(&second).unwrap()
            );

            let output = Command::new(&executable)
                .current_dir(&dir)
                .args(["--discover-to", "relative.json"])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(!dir.join("relative.json").exists());

            let conflict = dir.join("conflict.json");
            for flag in [
                &["--list"][..],
                &["--format", "json"],
                &["--retry-failed", "1"],
                &["--ignored"],
            ] {
                let mut args = vec!["--discover-to", conflict.to_str().unwrap()];
                args.extend_from_slice(flag);
                let output = run(&executable, &args, &throwaway);
                assert!(
                    !output.status.success(),
                    "{flag:?} must conflict with --discover-to"
                );
                assert!(!conflict.exists());
            }

            let leftovers: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "temporary files left behind: {leftovers:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

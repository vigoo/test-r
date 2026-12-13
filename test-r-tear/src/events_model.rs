//! Tear model-based test (`tear-host`) driving `cargo-test-r`'s real structured event writer
//! (`events::Events` + `BinaryEvents` + `RunResult`) against `inspect_events::inspect`.
//!
//! Run with:
//!   tear test test-r-tear --test cargo-test-r-events --runs 300
//!   tear test test-r-tear --test cargo-test-r-events --plant-bug

use camino::Utf8PathBuf;
use cargo_test_r::events::Events;
use cargo_test_r::inspect_events::{Report, inspect};
use cargo_test_r::run::{BinaryOutcome, Options, RunResult, StopReason};
use cargo_test_r::selection::{SelectedBinary, Selection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tear_host::{
    Choice, Failure, Host, HostCtx, HostRng, Hosts, Sent, Test, TestInfo, World, expect_eq,
};

const BUG_OMIT_DEADLINE_STOP: &str = "omit-deadline-stop";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportPlan {
    /// No report index file created (`reports: null`).
    None,
    /// Empty report index file (`reports: []`).
    Empty,
    /// One CTRF report plus a malformed index line (must be ignored by writer).
    CtrfPlusNoise,
    /// One JUnit report (no CTRF).
    JunitOnly,
    /// Duplicate CTRF report entries (must be deduped by inspector).
    DuplicateCtrf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FinishKind {
    Passed,
    Failed101,
    CrashedSig9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopKind {
    Deadline,
    Signal15,
}

impl StopKind {
    fn into_reason(self) -> StopReason {
        match self {
            StopKind::Deadline => StopReason::Deadline,
            StopKind::Signal15 => StopReason::Signal(15),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum EventsAction {
    /// Run the next admitted binary to normal/crash completion (no stop).
    /// Optionally simulates a mid-run cleanup failure (which stops subsequent binaries in `run.rs`).
    RunBinary {
        reports: ReportPlan,
        outcome: FinishKind,
        cleanup_failed: bool,
    },
    /// Start the next binary, hit a deadline/signal while running (optionally a signal
    /// arriving during deadline cleanup), and finish with the resulting stop outcome.
    RunBinaryInterrupted {
        reports: ReportPlan,
        first_stop: StopKind,
        signal_during_cleanup: bool,
    },
    /// Hit a stop right before spawning the next admitted binary.
    StopBeforeSpawn {
        first_stop: StopKind,
        signal_after_deadline: bool,
    },
    /// Fail to spawn the next admitted binary.
    LaunchFail,
    /// Observe a late stop between binaries / after the final binary (logged by `events.finish`).
    LateStop { kind: StopKind },
    /// Finalize the invocation via `events.finish(&run_result)`.
    FinishInvocation { cleanup_failed: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StepReply {
    complete: bool,
    outcome: Option<String>,
    issues: Vec<String>,
    exit_code: Option<i32>,
    configure_env_ok: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
struct EventsSnapshot {
    admitted: usize,
    outcomes_recorded: usize,
    stopped: bool,
    finished: bool,
    has_deadline: bool,
    has_signal: bool,
    inspect_complete: bool,
    inspect_issues: Vec<String>,
}

/// Independent model-side outcome record (never calls `RunResult::verdict`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RecordedOutcome {
    Passed,
    Failed(i32),
    Crashed(i32),
    LaunchFailed,
    TimedOut,
    Cancelled(i32),
}

impl RecordedOutcome {
    fn exit_code(self) -> i32 {
        match self {
            RecordedOutcome::Passed => 0,
            RecordedOutcome::Failed(c) => c,
            RecordedOutcome::Crashed(sig) => 128 + sig,
            RecordedOutcome::LaunchFailed => 1,
            RecordedOutcome::TimedOut => 124,
            RecordedOutcome::Cancelled(sig) => 128 + sig,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct EventsModelState {
    finished: bool,
    outcomes: Vec<RecordedOutcome>,
    has_deadline: bool,
    signal: Option<i32>,
    cleanup_failed: bool,
    expected_reports: BTreeSet<(String, Option<String>)>,
    binaries_with_ctrf: BTreeSet<usize>,
    last_exit_code: Option<i32>,
}

impl EventsModelState {
    /// Independent oracle for invocation `(outcome, exit_code)` derived strictly from
    /// observed actions—does NOT delegate to `RunResult::verdict`.
    fn independent_verdict(&self) -> (&'static str, i32) {
        if let Some(sig) = self.signal {
            ("cancelled", 128 + sig)
        } else if self.has_deadline {
            ("timed-out", 124)
        } else if let Some(code) = self
            .outcomes
            .iter()
            .map(|o| o.exit_code())
            .find(|&c| c != 0)
        {
            ("failed", code)
        } else if self.cleanup_failed {
            ("failed", 1)
        } else {
            ("passed", 0)
        }
    }

    fn record_reports_for_plan(&mut self, bin_idx: usize, plan: ReportPlan) {
        match plan {
            ReportPlan::None | ReportPlan::Empty => {}
            ReportPlan::CtrfPlusNoise | ReportPlan::DuplicateCtrf => {
                self.expected_reports.insert((
                    format!("/tmp/bin_{bin_idx}.ctrf.json"),
                    Some("ctrf".to_string()),
                ));
                self.binaries_with_ctrf.insert(bin_idx);
            }
            ReportPlan::JunitOnly => {
                self.expected_reports.insert((
                    format!("/tmp/bin_{bin_idx}.junit.xml"),
                    Some("junit".to_string()),
                ));
            }
        }
    }
}

struct EventsApp {
    _tempdir: tempfile::TempDir,
    started: Instant,
    log_path: PathBuf,
    invocation_id: String,
    selection: Selection,
    args: Vec<String>,
    no_fail_fast: bool,
    events: Events,
    outcomes: Vec<BinaryOutcome>,
    stopped: bool,
    cleanup_failed: bool,
    stop_reason: Option<StopReason>,
    stops: Vec<(StopReason, Duration)>,
    finished: bool,
    plant_omit_deadline_stop: bool,
    last_inspect_complete: bool,
    last_inspect_issues: Vec<String>,
}

impl EventsApp {
    fn open(ctx: &HostCtx) -> Result<Self, Failure> {
        let mut rng = HostRng::new(ctx.seed ^ 0xca70_e7e7);
        let tempdir = tempfile::tempdir()
            .map_err(|e| Failure::assert("tempdir", format!("tempdir failed: {e}")))?;
        let log_path = tempdir.path().join("events.jsonl");
        let invocation_id = format!("inv-{}", ctx.seed);
        let no_fail_fast = rng.next_range(2) == 0;
        let num_binaries = 1 + (rng.next_range(4) as usize);

        let binaries: Vec<SelectedBinary> = (0..num_binaries)
            .map(|i| SelectedBinary {
                binary_id: format!("pkg::bin_{i}"),
                package_id: "path+file:///workspace/pkg#0.1.0".to_string(),
                package_name: "pkg".to_string(),
                kind: "test".to_string(),
                name: format!("bin_{i}"),
                build_variant: "test".to_string(),
                executable: Utf8PathBuf::from(format!("/tmp/fake-bin-{i}")),
                working_directory: Utf8PathBuf::from("/tmp"),
                sha256: None,
                mode: None,
                dependencies: None,
            })
            .collect();

        let selection = Selection {
            format: "cargo-test-r-selection".to_string(),
            version: 1,
            inputs: Vec::new(),
            binaries,
            snapshot: None,
        };
        let options = Options {
            no_fail_fast,
            deadline: Some(Duration::from_secs(30)),
            kill_grace: Duration::from_secs(5),
            keep_leftovers: false,
        };

        let started = Instant::now();
        let mut events = Events::new(Some(&log_path), Some(invocation_id.clone()), started)
            .map_err(|e| Failure::assert("events-new", format!("Events::new failed: {e}")))?;
        events.started(&"0".repeat(64), &selection, &options);

        let initial = inspect(&log_path, Some(&invocation_id), None)
            .map_err(|e| Failure::assert("inspect", format!("inspect failed: {e}")))?;

        Ok(Self {
            _tempdir: tempdir,
            started,
            log_path,
            invocation_id,
            selection,
            args: vec!["--format".to_string(), "ctrf".to_string()],
            no_fail_fast,
            events,
            outcomes: Vec::new(),
            stopped: false,
            cleanup_failed: false,
            stop_reason: None,
            stops: Vec::new(),
            finished: false,
            plant_omit_deadline_stop: ctx.bug.as_deref() == Some(BUG_OMIT_DEADLINE_STOP),
            last_inspect_complete: initial.complete,
            last_inspect_issues: initial.issues,
        })
    }

    fn has_deadline(&self) -> bool {
        self.stops.iter().any(|(r, _)| *r == StopReason::Deadline)
    }

    fn has_signal(&self) -> bool {
        self.stops
            .iter()
            .any(|(r, _)| matches!(r, StopReason::Signal(_)))
    }

    fn next_binary_index(&self) -> Option<usize> {
        let idx = self.outcomes.len();
        (idx < self.selection.binaries.len()).then_some(idx)
    }

    fn record_stop(&mut self, reason: StopReason) {
        if !self.stops.iter().any(|(r, _)| *r == reason) {
            self.stops.push((reason, self.started.elapsed()));
        }
        if self.stop_reason.is_none() || matches!(reason, StopReason::Signal(_)) {
            self.stop_reason = Some(reason);
        }
    }

    fn verify_and_extract_env(
        cmd: &std::process::Command,
        expected_invocation_id: &str,
        expected_binary_id: &str,
    ) -> (bool, Option<PathBuf>) {
        let mut inv_ok = false;
        let mut bin_ok = false;
        let mut attempt_ok = false;
        let mut report_index = None;
        for (k, v) in cmd.get_envs() {
            match k.to_str() {
                Some("TEST_R_INVOCATION_ID") => {
                    inv_ok = v.and_then(|s| s.to_str()) == Some(expected_invocation_id);
                }
                Some("TEST_R_BINARY_ID") => {
                    bin_ok = v.and_then(|s| s.to_str()) == Some(expected_binary_id);
                }
                Some("TEST_R_ATTEMPT") => {
                    attempt_ok = v.and_then(|s| s.to_str()) == Some("1");
                }
                Some("TEST_R_REPORT_INDEX") => {
                    report_index = v.map(PathBuf::from);
                }
                _ => {}
            }
        }
        (
            inv_ok && bin_ok && attempt_ok && report_index.is_some(),
            report_index,
        )
    }

    fn write_reports(
        index_path: Option<&PathBuf>,
        bin_idx: usize,
        plan: ReportPlan,
    ) -> Result<(), Failure> {
        let Some(path) = index_path else {
            return Ok(());
        };
        match plan {
            ReportPlan::None => {}
            ReportPlan::Empty => {
                std::fs::File::create(path).map_err(|e| {
                    Failure::assert("create-report-index", format!("create failed: {e}"))
                })?;
            }
            ReportPlan::CtrfPlusNoise => {
                let mut f = std::fs::File::create(path).map_err(|e| {
                    Failure::assert("create-report-index", format!("create failed: {e}"))
                })?;
                let rpath = format!("/tmp/bin_{bin_idx}.ctrf.json");
                writeln!(f, "{{\"path\":\"{rpath}\",\"format\":\"ctrf\"}}")
                    .and_then(|()| writeln!(f, "{{not valid json"))
                    .and_then(|()| writeln!(f, "{{\"missing_path\":true}}"))
                    .map_err(|e| {
                        Failure::assert("write-report-index", format!("write failed: {e}"))
                    })?;
            }
            ReportPlan::JunitOnly => {
                let mut f = std::fs::File::create(path).map_err(|e| {
                    Failure::assert("create-report-index", format!("create failed: {e}"))
                })?;
                let rpath = format!("/tmp/bin_{bin_idx}.junit.xml");
                writeln!(f, "{{\"path\":\"{rpath}\",\"format\":\"junit\"}}").map_err(|e| {
                    Failure::assert("write-report-index", format!("write failed: {e}"))
                })?;
            }
            ReportPlan::DuplicateCtrf => {
                let mut f = std::fs::File::create(path).map_err(|e| {
                    Failure::assert("create-report-index", format!("create failed: {e}"))
                })?;
                let rpath = format!("/tmp/bin_{bin_idx}.ctrf.json");
                let line = format!("{{\"path\":\"{rpath}\",\"format\":\"ctrf\"}}");
                writeln!(f, "{line}")
                    .and_then(|()| writeln!(f, "{line}"))
                    .map_err(|e| {
                        Failure::assert("write-report-index", format!("write failed: {e}"))
                    })?;
            }
        }
        Ok(())
    }

    fn apply(&mut self, action: EventsAction) -> Result<StepReply, Failure> {
        let mut exit_code = None;
        let mut configure_env_ok = true;

        match action {
            EventsAction::RunBinary {
                reports,
                outcome,
                cleanup_failed,
            } => {
                let idx = self
                    .next_binary_index()
                    .ok_or_else(|| Failure::assert("run-binary", "no remaining binary to run"))?;
                let binary = &self.selection.binaries[idx];
                let mut cmd = std::process::Command::new("/bin/true");
                let mut observer = self.events.binary(binary, &self.args, idx);
                observer.configure(&mut cmd);
                let (env_ok, report_index_path) =
                    Self::verify_and_extract_env(&cmd, &self.invocation_id, &binary.binary_id);
                configure_env_ok = env_ok;
                observer.started(10_000 + idx as u32);
                Self::write_reports(report_index_path.as_ref(), idx, reports)?;
                let bin_outcome = match outcome {
                    FinishKind::Passed => BinaryOutcome::Passed,
                    FinishKind::Failed101 => BinaryOutcome::Failed { code: 101 },
                    FinishKind::CrashedSig9 => BinaryOutcome::Crashed { signal: 9 },
                };
                observer.finished(&bin_outcome);
                if cleanup_failed {
                    self.cleanup_failed = true;
                    self.stopped = true;
                }
                if !matches!(bin_outcome, BinaryOutcome::Passed) && !self.no_fail_fast {
                    self.stopped = true;
                }
                self.outcomes.push(bin_outcome);
            }
            EventsAction::RunBinaryInterrupted {
                reports,
                first_stop,
                signal_during_cleanup,
            } => {
                let idx = self.next_binary_index().ok_or_else(|| {
                    Failure::assert("run-binary-interrupted", "no remaining binary to run")
                })?;
                let first_reason = first_stop.into_reason();
                self.record_stop(first_reason);
                if signal_during_cleanup && first_reason == StopReason::Deadline {
                    self.record_stop(StopReason::Signal(15));
                }
                let final_reason = self.stop_reason.unwrap_or(first_reason);
                let stops_to_log: Vec<(StopReason, Duration)> = if self.plant_omit_deadline_stop {
                    self.stops
                        .iter()
                        .copied()
                        .filter(|(r, _)| *r != StopReason::Deadline)
                        .collect()
                } else {
                    self.stops.clone()
                };

                let binary = &self.selection.binaries[idx];
                let mut cmd = std::process::Command::new("/bin/true");
                let mut observer = self.events.binary(binary, &self.args, idx);
                observer.configure(&mut cmd);
                let (env_ok, report_index_path) =
                    Self::verify_and_extract_env(&cmd, &self.invocation_id, &binary.binary_id);
                configure_env_ok = env_ok;
                observer.started(10_000 + idx as u32);
                Self::write_reports(report_index_path.as_ref(), idx, reports)?;
                observer.stops(&stops_to_log);
                let bin_outcome: BinaryOutcome = final_reason.into();
                observer.finished(&bin_outcome);
                self.stopped = true;
                self.outcomes.push(bin_outcome);
            }
            EventsAction::StopBeforeSpawn {
                first_stop,
                signal_after_deadline,
            } => {
                let idx = self
                    .next_binary_index()
                    .ok_or_else(|| Failure::assert("stop-before-spawn", "no remaining binary"))?;
                let first_reason = first_stop.into_reason();
                self.record_stop(first_reason);
                if signal_after_deadline && first_reason == StopReason::Deadline {
                    self.record_stop(StopReason::Signal(15));
                }
                let final_reason = self.stop_reason.unwrap_or(first_reason);
                let stops_to_log: Vec<(StopReason, Duration)> = if self.plant_omit_deadline_stop {
                    self.stops
                        .iter()
                        .copied()
                        .filter(|(r, _)| *r != StopReason::Deadline)
                        .collect()
                } else {
                    self.stops.clone()
                };
                let binary = &self.selection.binaries[idx];
                let mut observer = self.events.binary(binary, &self.args, idx);
                observer.stops(&stops_to_log);
                let bin_outcome: BinaryOutcome = final_reason.into();
                observer.finished(&bin_outcome);
                self.stopped = true;
                self.outcomes.push(bin_outcome);
            }
            EventsAction::LaunchFail => {
                let idx = self.next_binary_index().ok_or_else(|| {
                    Failure::assert("launch-fail", "no remaining binary to fail launch")
                })?;
                let binary = &self.selection.binaries[idx];
                let outcome = BinaryOutcome::LaunchFailed {
                    error: "ENOENT".to_string(),
                };
                let mut observer = self.events.binary(binary, &self.args, idx);
                observer.finished(&outcome);
                if !self.no_fail_fast {
                    self.stopped = true;
                }
                self.outcomes.push(outcome);
            }
            EventsAction::LateStop { kind } => {
                self.record_stop(kind.into_reason());
                self.stopped = true;
            }
            EventsAction::FinishInvocation { cleanup_failed } => {
                if cleanup_failed {
                    self.cleanup_failed = true;
                }
                while self.outcomes.len() < self.selection.binaries.len() {
                    self.outcomes.push(BinaryOutcome::NotRun);
                }
                let result = RunResult {
                    outcomes: self.outcomes.clone(),
                    cleanup_failed: self.cleanup_failed,
                    stop_reason: self.stop_reason,
                    stops: if self.plant_omit_deadline_stop {
                        self.stops
                            .iter()
                            .copied()
                            .filter(|(r, _)| *r != StopReason::Deadline)
                            .collect()
                    } else {
                        self.stops.clone()
                    },
                };
                let code = self.events.finish(&result);
                exit_code = Some(code);
                self.finished = true;
            }
        }

        let insp = inspect(&self.log_path, Some(&self.invocation_id), None)
            .map_err(|e| Failure::assert("inspect", format!("inspect failed: {e}")))?;
        self.last_inspect_complete = insp.complete;
        self.last_inspect_issues = insp.issues.clone();

        Ok(StepReply {
            complete: insp.complete,
            outcome: insp.outcome,
            issues: insp.issues,
            exit_code,
            configure_env_ok,
        })
    }

    fn snapshot(&self) -> EventsSnapshot {
        EventsSnapshot {
            admitted: self.selection.binaries.len(),
            outcomes_recorded: self.outcomes.len(),
            stopped: self.stopped,
            finished: self.finished,
            has_deadline: self.has_deadline(),
            has_signal: self.has_signal(),
            inspect_complete: self.last_inspect_complete,
            inspect_issues: self.last_inspect_issues.clone(),
        }
    }
}

struct EventsHost;

impl Host for EventsHost {
    type App = EventsApp;
    type Action = EventsAction;
    type Reply = StepReply;
    type Snap = EventsSnapshot;

    fn open(&self, ctx: &HostCtx) -> Result<EventsApp, Failure> {
        EventsApp::open(ctx)
    }

    fn act(
        &self,
        app: &mut EventsApp,
        action: EventsAction,
        _ctx: &HostCtx,
    ) -> Result<StepReply, Failure> {
        app.apply(action)
    }

    fn observe(&self, app: &EventsApp, _ctx: &HostCtx) -> Option<EventsSnapshot> {
        Some(app.snapshot())
    }
}

pub(crate) struct CargoTestREventsTest;

impl Test for CargoTestREventsTest {
    type State = EventsModelState;
    type Action = EventsAction;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "cargo-test-r-events".to_owned(),
            description: Some(
                "Drives cargo-test-r Events writer through multi-binary lifecycles and validates every step with inspect_events::inspect"
                    .to_owned(),
            ),
            max_steps: Some(12),
            bug: Some(BUG_OMIT_DEADLINE_STOP.to_owned()),
            services: None,
            hosts: vec!["events".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("events", EventsHost)
    }

    fn state(&self) -> EventsModelState {
        EventsModelState::default()
    }

    fn choices(&self, w: &World<'_, EventsModelState>) -> Vec<Choice<EventsAction>> {
        let app = w.app::<EventsApp>("events");
        if app.finished {
            return Vec::new();
        }
        let mut choices = Vec::new();

        if !app.stopped && app.next_binary_index().is_some() {
            // Decoupled combinations of ReportPlan, FinishKind, and mid-run cleanup_failed.
            for (reports, outcome, cleanup_failed, weight) in [
                (ReportPlan::CtrfPlusNoise, FinishKind::Passed, false, 3),
                (ReportPlan::DuplicateCtrf, FinishKind::Passed, false, 2),
                (ReportPlan::Empty, FinishKind::Passed, false, 1),
                (ReportPlan::None, FinishKind::Passed, true, 1),
                (ReportPlan::CtrfPlusNoise, FinishKind::Failed101, false, 2),
                (ReportPlan::JunitOnly, FinishKind::Failed101, false, 1),
                (ReportPlan::CtrfPlusNoise, FinishKind::CrashedSig9, false, 1),
                (ReportPlan::Empty, FinishKind::CrashedSig9, true, 1),
            ] {
                choices.push(
                    Choice::exact(EventsAction::RunBinary {
                        reports,
                        outcome,
                        cleanup_failed,
                    })
                    .weight(weight),
                );
            }
            for (reports, first_stop, signal_during_cleanup, weight) in [
                (ReportPlan::CtrfPlusNoise, StopKind::Deadline, false, 2),
                (ReportPlan::None, StopKind::Deadline, true, 2),
                (ReportPlan::CtrfPlusNoise, StopKind::Signal15, false, 1),
                (ReportPlan::Empty, StopKind::Signal15, false, 1),
            ] {
                choices.push(
                    Choice::exact(EventsAction::RunBinaryInterrupted {
                        reports,
                        first_stop,
                        signal_during_cleanup,
                    })
                    .weight(weight),
                );
            }
            choices.push(
                Choice::exact(EventsAction::StopBeforeSpawn {
                    first_stop: StopKind::Deadline,
                    signal_after_deadline: false,
                })
                .weight(2),
            );
            choices.push(
                Choice::exact(EventsAction::StopBeforeSpawn {
                    first_stop: StopKind::Deadline,
                    signal_after_deadline: true,
                })
                .weight(1),
            );
            choices.push(
                Choice::exact(EventsAction::StopBeforeSpawn {
                    first_stop: StopKind::Signal15,
                    signal_after_deadline: false,
                })
                .weight(1),
            );
            choices.push(Choice::exact(EventsAction::LaunchFail).weight(1));
        } else {
            if !app.has_deadline() {
                choices.push(
                    Choice::exact(EventsAction::LateStop {
                        kind: StopKind::Deadline,
                    })
                    .weight(1),
                );
            }
            if !app.has_signal() {
                choices.push(
                    Choice::exact(EventsAction::LateStop {
                        kind: StopKind::Signal15,
                    })
                    .weight(1),
                );
            }
            choices.push(
                Choice::exact(EventsAction::FinishInvocation {
                    cleanup_failed: false,
                })
                .weight(4),
            );
            choices.push(
                Choice::exact(EventsAction::FinishInvocation {
                    cleanup_failed: true,
                })
                .weight(2),
            );
        }

        choices
    }

    fn act(
        &self,
        w: &mut World<'_, EventsModelState>,
        action: EventsAction,
    ) -> Result<(), Failure> {
        let bin_idx = w.state.outcomes.len();
        match action {
            EventsAction::RunBinary {
                reports,
                outcome,
                cleanup_failed,
            } => {
                w.state.record_reports_for_plan(bin_idx, reports);
                w.state.outcomes.push(match outcome {
                    FinishKind::Passed => RecordedOutcome::Passed,
                    FinishKind::Failed101 => RecordedOutcome::Failed(101),
                    FinishKind::CrashedSig9 => RecordedOutcome::Crashed(9),
                });
                if cleanup_failed {
                    w.state.cleanup_failed = true;
                }
            }
            EventsAction::RunBinaryInterrupted {
                reports,
                first_stop,
                signal_during_cleanup,
            } => {
                w.state.record_reports_for_plan(bin_idx, reports);
                match first_stop {
                    StopKind::Deadline => {
                        w.state.has_deadline = true;
                        if signal_during_cleanup {
                            w.state.signal = Some(15);
                            w.state.outcomes.push(RecordedOutcome::Cancelled(15));
                        } else {
                            w.state.outcomes.push(RecordedOutcome::TimedOut);
                        }
                    }
                    StopKind::Signal15 => {
                        w.state.signal = Some(15);
                        w.state.outcomes.push(RecordedOutcome::Cancelled(15));
                    }
                }
            }
            EventsAction::StopBeforeSpawn {
                first_stop,
                signal_after_deadline,
            } => match first_stop {
                StopKind::Deadline => {
                    w.state.has_deadline = true;
                    if signal_after_deadline {
                        w.state.signal = Some(15);
                        w.state.outcomes.push(RecordedOutcome::Cancelled(15));
                    } else {
                        w.state.outcomes.push(RecordedOutcome::TimedOut);
                    }
                }
                StopKind::Signal15 => {
                    w.state.signal = Some(15);
                    w.state.outcomes.push(RecordedOutcome::Cancelled(15));
                }
            },
            EventsAction::LaunchFail => {
                w.state.outcomes.push(RecordedOutcome::LaunchFailed);
            }
            EventsAction::LateStop { kind } => match kind {
                StopKind::Deadline => w.state.has_deadline = true,
                StopKind::Signal15 => w.state.signal = Some(15),
            },
            EventsAction::FinishInvocation { cleanup_failed } => {
                if cleanup_failed {
                    w.state.cleanup_failed = true;
                }
                w.state.finished = true;
            }
        }
        w.send("events", action);
        Ok(())
    }

    fn reply(
        &self,
        w: &mut World<'_, EventsModelState>,
        _sent: &Sent,
        reply: Value,
    ) -> Result<(), Failure> {
        let reply: StepReply = serde_json::from_value(reply)
            .map_err(|e| Failure::assert("decode-reply", format!("invalid reply: {e}")))?;

        if !reply.configure_env_ok {
            return Err(Failure::assert(
                "configure-env",
                "BinaryEvents::configure did not set expected TEST_R_* env vars",
            ));
        }
        if let Some(code) = reply.exit_code {
            w.state.last_exit_code = Some(code);
            let (_, want_code) = w.state.independent_verdict();
            expect_eq!("finish-exit-code", code, want_code);
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, EventsModelState>) -> Result<(), Failure> {
        let app = w.app::<EventsApp>("events");
        let insp = inspect(&app.log_path, Some(&app.invocation_id), None)
            .map_err(|e| Failure::assert("inspect-call", format!("inspect failed: {e}")))?;

        // 1. Writer output must NEVER produce a malformed or truncated event at any prefix.
        for issue in &insp.issues {
            if issue.starts_with("Malformed runner event") || issue.starts_with("Truncated") {
                return Err(Failure::assert(
                    "no-malformed-events",
                    format!("inspect rejected writer output: {issue}"),
                ));
            }
        }

        // 2. Reports collected by inspect must match independently tracked deduped set.
        let want_reports: Vec<Report> = w
            .state
            .expected_reports
            .iter()
            .map(|(path, format)| Report {
                path: path.clone(),
                format: format.clone(),
            })
            .collect();
        expect_eq!("reports-exact-match", &insp.reports, &want_reports);

        // 3. Wrong invocation-id must always be rejected.
        let wrong_id = inspect(&app.log_path, Some("wrong-invocation-id"), None)
            .map_err(|e| Failure::assert("inspect-wrong-id", format!("inspect failed: {e}")))?;
        if wrong_id.complete || wrong_id.issues.is_empty() {
            return Err(Failure::assert(
                "wrong-id-rejected",
                "inspect accepted stream with mismatched invocation-id",
            ));
        }

        // 4. Before finish, stream must be incomplete with no outcome; after finish,
        //    stream must be complete with zero issues and match our independent verdict.
        if !w.state.finished {
            if insp.complete || insp.outcome.is_some() {
                return Err(Failure::assert(
                    "incomplete-before-finish",
                    format!("expected incomplete stream before finish, got {insp:?}"),
                ));
            }
        } else {
            if !insp.issues.is_empty() || !insp.complete {
                return Err(Failure::assert(
                    "complete-after-finish",
                    format!("finished stream has issues: {:?}", insp.issues),
                ));
            }
            expect_eq!(
                "invocation-id-match",
                insp.invocation_id.as_deref(),
                Some(app.invocation_id.as_str())
            );
            let (want_outcome, _) = w.state.independent_verdict();
            expect_eq!("outcome-match", insp.outcome.as_deref(), Some(want_outcome));

            // 5. CTRF report coverage check: complete iff every admitted binary indexed CTRF.
            let ctrf_insp = inspect(&app.log_path, Some(&app.invocation_id), Some("ctrf"))
                .map_err(|e| Failure::assert("inspect-ctrf", format!("inspect failed: {e}")))?;
            let all_had_ctrf = w.state.binaries_with_ctrf.len() == app.selection.binaries.len();
            expect_eq!(
                "ctrf-coverage-completeness",
                ctrf_insp.complete,
                all_had_ctrf
            );
            if !all_had_ctrf && ctrf_insp.issues.is_empty() {
                return Err(Failure::assert(
                    "ctrf-missing-issue",
                    "expected coverage issue when not all binaries indexed CTRF",
                ));
            }
        }

        Ok(())
    }
}

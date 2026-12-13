//! Tear model-based tests (`tear-host`) driving:
//! - `test-r-core`'s `TestSuiteExecution` scheduler in both sync (`pick_next_sync`)
//!   and tokio (`pick_next`) modes, and
//! - `cargo-test-r`'s structured event writer (`Events` + `BinaryEvents`) against
//!   `inspect_events::inspect`.
//!
//! Run with:
//!   tear test test-r-tear --runs 200
//!   tear test test-r-tear --plant-bug

mod events_model;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tear_host::{
    Choice, Failure, Host, HostCtx, HostRng, Hosts, Sent, Test, TestInfo, World, expect_eq,
    serve_tests,
};
use test_r_core::args::Arguments;
use test_r_core::execution::{TestExecution, TestSuiteExecution};
use test_r_core::internal::{
    DepScope, DependencyConstructor, RegisteredDependency, RegisteredTest,
    RegisteredTestSuiteProperty, TestFunction, TestProperties,
};

const BUG_DROP_LOCK_EARLY: &str = "drop-lock-early";
const NUM_WORKERS: u8 = 3;
const MODULES: [&str; 5] = ["", "a", "a::b", "a::c", "b"];
const DEP_NAMES: [&str; 3] = ["d0", "d1", "d2"];

fn is_ancestor_or_eq(ancestor: &str, descendant: &str) -> bool {
    ancestor.is_empty()
        || ancestor == descendant
        || descendant.starts_with(&format!("{ancestor}::"))
}

fn split_parent_and_name(module_path: &str) -> (String, String) {
    match module_path.rsplit_once("::") {
        Some((parent, name)) => (parent.to_string(), name.to_string()),
        None => (String::new(), module_path.to_string()),
    }
}

/// Instrumented dependency value carrying its expected tag for shadowing verification.
struct TrackedDep {
    value_tag: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum SchedulerAction {
    Pick { worker: u8 },
    PickSpecific { worker: u8, target_idx: usize },
    Finish { worker: u8 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SchedulerReply {
    Picked {
        worker: u8,
        test_name: String,
        module_path: String,
        index: usize,
        deps_ok: bool,
        remaining: usize,
    },
    NoWork {
        worker: u8,
        remaining: usize,
    },
    Finished {
        worker: u8,
        test_name: String,
        remaining: usize,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
struct SchedulerSnapshot {
    remaining: usize,
    is_done: bool,
    in_flight: BTreeMap<u8, String>,
    construct_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
struct ModelState {
    picked_tests: BTreeSet<String>,
    next_expected_index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriverMode {
    Sync,
    Tokio,
}

struct DepTracker {
    dep_id: String,
    module_path: String,
    name: String,
    value_tag: u64,
    constructs: Arc<AtomicUsize>,
}

struct InFlightTest {
    test_name: String,
    module_path: String,
    /// Holds the real `TestExecution` (and therefore its `SequentialExecutionLockGuard`
    /// and `in_progress` counter) until the worker finishes.
    _exec: Option<TestExecution>,
}

struct SchedulerApp {
    mode: DriverMode,
    runtime: Option<tokio::runtime::Runtime>,
    execution: TestSuiteExecution,
    total_tests: usize,
    all_test_keys: Vec<(String, String, String)>,
    all_test_fqns: Vec<String>,
    sequential_modules: Vec<String>,
    dep_trackers: Vec<DepTracker>,
    in_flight: BTreeMap<u8, InFlightTest>,
    plant_drop_lock_early: bool,
}

impl SchedulerApp {
    fn open(mode: DriverMode, ctx: &HostCtx) -> Result<Self, Failure> {
        let mut rng = HostRng::new(
            ctx.seed
                ^ match mode {
                    DriverMode::Sync => 0x51a7_0001,
                    DriverMode::Tokio => 0x51a7_0002,
                },
        );

        let mut dep_trackers: Vec<DepTracker> = Vec::new();
        let mut reg_deps: Vec<RegisteredDependency> = Vec::new();
        let mut seen_mod_name: BTreeSet<(usize, usize)> = BTreeSet::new();

        // Generate 3..=6 dependencies across modules, including parent/child shadowing
        // and acyclic constructor dependencies.
        let num_deps = 3 + (rng.next_range(4) as usize);
        let mut raw_specs: Vec<(usize, usize)> = Vec::new();
        for _ in 0..num_deps {
            let mod_idx = rng.next_range(MODULES.len() as u64) as usize;
            let name_idx = rng.next_range(DEP_NAMES.len() as u64) as usize;
            if seen_mod_name.insert((mod_idx, name_idx)) {
                raw_specs.push((mod_idx, name_idx));
            }
        }
        raw_specs.sort_by_key(|&(m, n)| (MODULES[m].len(), m, n));

        for (idx, (mod_idx, name_idx)) in raw_specs.into_iter().enumerate() {
            let module_path = MODULES[mod_idx].to_string();
            let name = DEP_NAMES[name_idx].to_string();
            let value_tag = (idx as u64) + 1;
            let constructs = Arc::new(AtomicUsize::new(0));

            let mut dep_edges = Vec::new();
            for (bit, &cand) in DEP_NAMES.iter().enumerate() {
                if cand == name {
                    continue;
                }
                let defined_here = seen_mod_name.contains(&(mod_idx, bit));
                let visible = if defined_here {
                    bit < name_idx
                } else {
                    dep_trackers
                        .iter()
                        .any(|p| p.name == cand && is_ancestor_or_eq(&p.module_path, &module_path))
                };
                if visible && rng.next_range(3) == 0 {
                    dep_edges.push(cand.to_string());
                }
            }

            let scope = if rng.next_range(2) == 0 {
                DepScope::PerWorker
            } else {
                DepScope::Shared
            };

            let c_counter = constructs.clone();
            let req_edges = dep_edges.clone();
            let constructor = match mode {
                DriverMode::Sync => DependencyConstructor::Sync(Arc::new(move |view| {
                    c_counter.fetch_add(1, Ordering::SeqCst);
                    for req in &req_edges {
                        assert!(
                            view.get(req).is_some(),
                            "constructor missing required dep '{req}'"
                        );
                    }
                    Arc::new(TrackedDep { value_tag }) as Arc<dyn Any + Send + Sync>
                })),
                DriverMode::Tokio => DependencyConstructor::Async(Arc::new(move |view| {
                    let c_counter = c_counter.clone();
                    let req_edges = req_edges.clone();
                    Box::pin(async move {
                        c_counter.fetch_add(1, Ordering::SeqCst);
                        for req in &req_edges {
                            assert!(
                                view.get(req).is_some(),
                                "async constructor missing required dep '{req}'"
                            );
                        }
                        Arc::new(TrackedDep { value_tag }) as Arc<dyn Any + Send + Sync>
                    })
                })),
            };

            let reg = RegisteredDependency {
                name: name.clone(),
                crate_name: "tcrate".to_string(),
                module_path: module_path.clone(),
                constructor,
                dependencies: dep_edges,
                scope,
                worker_fn: None,
                cloneable_codec: None,
                hosted_codec: None,
                rpc_factory: None,
                companions: Vec::new(),
                labels: Vec::new(),
            };
            let dep_id = reg.qualified_id();
            reg_deps.push(reg);
            dep_trackers.push(DepTracker {
                dep_id,
                module_path,
                name,
                value_tag,
                constructs,
            });
        }

        // Generate 4..=8 tests across the modules.
        let num_tests = 4 + (rng.next_range(5) as usize);
        let mut reg_tests = Vec::with_capacity(num_tests);
        for i in 0..num_tests {
            let mod_idx = rng.next_range(MODULES.len() as u64) as usize;
            let module_path = MODULES[mod_idx].to_string();
            let mut deps = Vec::new();
            for &dname in &DEP_NAMES {
                let visible = dep_trackers
                    .iter()
                    .any(|d| d.name == dname && is_ancestor_or_eq(&d.module_path, &module_path));
                if visible && rng.next_range(2) == 0 {
                    deps.push(dname.to_string());
                }
            }
            reg_tests.push(RegisteredTest {
                name: format!("test_{i}"),
                crate_name: "tcrate".to_string(),
                module_path,
                run: TestFunction::Sync(Arc::new(|_| Box::new(()))),
                props: TestProperties::default(),
                dependencies: Some(deps),
            });
        }

        // Mark 1..=2 non-empty modules (and occasionally root) as sequential so locks
        // actually contend across workers while parallel modules remain eligible.
        let mut suite_props = Vec::new();
        let mut sequential_modules = Vec::new();
        for (idx, &m) in MODULES.iter().enumerate() {
            let mark = if idx == 0 {
                rng.next_range(6) == 0
            } else {
                rng.next_range(2) == 0
            };
            if mark {
                sequential_modules.push(m.to_string());
                let (parent_mod, suite_name) = split_parent_and_name(m);
                suite_props.push(RegisteredTestSuiteProperty::Sequential {
                    name: suite_name,
                    crate_name: "tcrate".to_string(),
                    module_path: parent_mod,
                });
            }
        }
        if sequential_modules.is_empty() {
            let fallback = "a".to_string();
            sequential_modules.push(fallback.clone());
            let (parent_mod, suite_name) = split_parent_and_name(&fallback);
            suite_props.push(RegisteredTestSuiteProperty::Sequential {
                name: suite_name,
                crate_name: "tcrate".to_string(),
                module_path: parent_mod,
            });
        }

        let args = Arguments::default();
        let (execution, filtered) =
            TestSuiteExecution::construct(&args, &reg_deps, &reg_tests, &suite_props);

        let all_test_keys: Vec<(String, String, String)> = filtered
            .iter()
            .map(|t| (t.name.clone(), t.crate_name.clone(), t.module_path.clone()))
            .collect();
        let all_test_fqns: Vec<String> =
            filtered.iter().map(|t| t.fully_qualified_name()).collect();

        let runtime = match mode {
            DriverMode::Sync => None,
            DriverMode::Tokio => Some(
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .map_err(|e| Failure::assert("tokio-rt", format!("failed to build rt: {e}")))?,
            ),
        };

        Ok(Self {
            mode,
            runtime,
            execution,
            total_tests: filtered.len(),
            all_test_keys,
            all_test_fqns,
            sequential_modules,
            dep_trackers,
            in_flight: BTreeMap::new(),
            plant_drop_lock_early: ctx.bug.as_deref() == Some(BUG_DROP_LOCK_EARLY),
        })
    }

    fn expected_dep_tag(&self, module_path: &str, dep_name: &str) -> Option<u64> {
        self.dep_trackers
            .iter()
            .filter(|d| d.name == dep_name && is_ancestor_or_eq(&d.module_path, module_path))
            .max_by_key(|d| d.module_path.len())
            .map(|d| d.value_tag)
    }

    /// Returns `true` iff `target_module` shares an enclosing `#[sequential]` ancestor
    /// with at least one currently in-flight test.
    fn is_module_blocked(&self, target_module: &str) -> bool {
        self.sequential_modules.iter().any(|seq_mod| {
            is_ancestor_or_eq(seq_mod, target_module)
                && self
                    .in_flight
                    .values()
                    .any(|active| is_ancestor_or_eq(seq_mod, &active.module_path))
        })
    }

    fn pick_next(&mut self, expected: Option<&(String, String, String)>) -> Option<TestExecution> {
        match self.mode {
            DriverMode::Sync => self.execution.pick_next_sync(expected),
            DriverMode::Tokio => {
                let rt = self.runtime.as_ref().expect("tokio runtime present");
                rt.block_on(self.execution.pick_next(expected))
            }
        }
    }

    fn apply(&mut self, action: SchedulerAction) -> Result<SchedulerReply, Failure> {
        match action {
            SchedulerAction::Pick { worker } => self.apply_pick(worker, None),
            SchedulerAction::PickSpecific { worker, target_idx } => {
                let target = self.all_test_keys.get(target_idx).cloned();
                self.apply_pick(worker, target.as_ref())
            }
            SchedulerAction::Finish { worker } => {
                let finished = self.in_flight.remove(&worker).ok_or_else(|| {
                    Failure::assert(
                        "worker-not-busy",
                        format!("worker {worker} tried to finish with no in-flight test"),
                    )
                })?;
                let test_name = finished.test_name.clone();
                drop(finished);
                Ok(SchedulerReply::Finished {
                    worker,
                    test_name,
                    remaining: self.execution.remaining(),
                })
            }
        }
    }

    fn apply_pick(
        &mut self,
        worker: u8,
        expected: Option<&(String, String, String)>,
    ) -> Result<SchedulerReply, Failure> {
        if self.in_flight.contains_key(&worker) {
            return Err(Failure::assert(
                "worker-already-busy",
                format!("worker {worker} tried to pick while already busy"),
            ));
        }
        match self.pick_next(expected) {
            Some(exec) => {
                let test_name = exec.test.fully_qualified_name();
                let module_path = exec.test.module_path.clone();
                let index = exec.index;

                let mut deps_ok = true;
                if let Some(ref declared) = exec.test.dependencies {
                    for dep_name in declared {
                        let Some(raw) = exec.deps.get(dep_name) else {
                            deps_ok = false;
                            break;
                        };
                        let Some(td) = raw.downcast_ref::<TrackedDep>() else {
                            deps_ok = false;
                            break;
                        };
                        if self.expected_dep_tag(&module_path, dep_name) != Some(td.value_tag) {
                            deps_ok = false;
                            break;
                        }
                    }
                }

                // Planted bug: drop `TestExecution` immediately, releasing the
                // sequential lock while the worker still considers the test in flight.
                let held_exec = if self.plant_drop_lock_early {
                    drop(exec);
                    None
                } else {
                    Some(exec)
                };

                self.in_flight.insert(
                    worker,
                    InFlightTest {
                        test_name: test_name.clone(),
                        module_path: module_path.clone(),
                        _exec: held_exec,
                    },
                );

                Ok(SchedulerReply::Picked {
                    worker,
                    test_name,
                    module_path,
                    index,
                    deps_ok,
                    remaining: self.execution.remaining(),
                })
            }
            None => Ok(SchedulerReply::NoWork {
                worker,
                remaining: self.execution.remaining(),
            }),
        }
    }

    fn snapshot(&self) -> SchedulerSnapshot {
        let in_flight = self
            .in_flight
            .iter()
            .map(|(&w, t)| (w, t.test_name.clone()))
            .collect();
        let construct_counts = self
            .dep_trackers
            .iter()
            .map(|d| (d.dep_id.clone(), d.constructs.load(Ordering::SeqCst)))
            .collect();
        SchedulerSnapshot {
            remaining: self.execution.remaining(),
            is_done: self.execution.is_done(),
            in_flight,
            construct_counts,
        }
    }
}

struct SchedulerHost {
    mode: DriverMode,
}

impl Host for SchedulerHost {
    type App = SchedulerApp;
    type Action = SchedulerAction;
    type Reply = SchedulerReply;
    type Snap = SchedulerSnapshot;

    fn open(&self, ctx: &HostCtx) -> Result<SchedulerApp, Failure> {
        SchedulerApp::open(self.mode, ctx)
    }

    fn act(
        &self,
        app: &mut SchedulerApp,
        action: SchedulerAction,
        _ctx: &HostCtx,
    ) -> Result<SchedulerReply, Failure> {
        app.apply(action)
    }

    fn observe(&self, app: &SchedulerApp, _ctx: &HostCtx) -> Option<SchedulerSnapshot> {
        Some(app.snapshot())
    }
}

struct SchedulerTest {
    mode: DriverMode,
}

impl SchedulerTest {
    fn id(&self) -> &'static str {
        match self.mode {
            DriverMode::Sync => "execution-scheduler-sync",
            DriverMode::Tokio => "execution-scheduler-tokio",
        }
    }
}

impl Test for SchedulerTest {
    type State = ModelState;
    type Action = SchedulerAction;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: self.id().to_owned(),
            description: Some(format!(
                "Interleaves concurrent worker Pick/PickSpecific/Finish calls against TestSuiteExecution ({:?})",
                self.mode
            )),
            max_steps: Some(24),
            bug: Some(BUG_DROP_LOCK_EARLY.to_owned()),
            services: None,
            hosts: vec!["scheduler".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("scheduler", SchedulerHost { mode: self.mode })
    }

    fn state(&self) -> ModelState {
        ModelState::default()
    }

    fn choices(&self, w: &World<'_, ModelState>) -> Vec<Choice<SchedulerAction>> {
        let app = w.app::<SchedulerApp>("scheduler");
        let mut choices = Vec::new();
        for worker in 0..NUM_WORKERS {
            if app.in_flight.contains_key(&worker) {
                choices.push(Choice::exact(SchedulerAction::Finish { worker }).weight(3));
            } else {
                let weight = if app.execution.remaining() > 0 { 3 } else { 1 };
                choices.push(Choice::exact(SchedulerAction::Pick { worker }).weight(weight));

                let mut offered_unpicked = 0;
                let mut offered_picked = false;
                for (target_idx, fqn) in app.all_test_fqns.iter().enumerate() {
                    if !w.state.picked_tests.contains(fqn) {
                        if offered_unpicked < 2 {
                            choices.push(
                                Choice::exact(SchedulerAction::PickSpecific { worker, target_idx })
                                    .weight(2),
                            );
                            offered_unpicked += 1;
                        }
                    } else if !offered_picked {
                        choices.push(
                            Choice::exact(SchedulerAction::PickSpecific { worker, target_idx })
                                .weight(1),
                        );
                        offered_picked = true;
                    }
                }
            }
        }
        choices
    }

    fn act(&self, w: &mut World<'_, ModelState>, action: SchedulerAction) -> Result<(), Failure> {
        w.send("scheduler", action);
        Ok(())
    }

    fn reply(
        &self,
        w: &mut World<'_, ModelState>,
        sent: &Sent,
        reply: Value,
    ) -> Result<(), Failure> {
        let sent_action: SchedulerAction = sent.decode()?;
        let reply: SchedulerReply = serde_json::from_value(reply)
            .map_err(|e| Failure::assert("decode-reply", format!("invalid reply: {e}")))?;

        match reply {
            SchedulerReply::Picked {
                test_name,
                index,
                deps_ok,
                ..
            } => {
                if let SchedulerAction::PickSpecific { target_idx, .. } = sent_action {
                    let app = w.app::<SchedulerApp>("scheduler");
                    let want = &app.all_test_fqns[target_idx];
                    expect_eq!("expected-test-match", &test_name, want);
                }
                if !deps_ok {
                    return Err(Failure::assert(
                        "deps-accessible-and-shadowed",
                        format!("test {test_name} did not see expected shadowed deps"),
                    ));
                }
                if !w.state.picked_tests.insert(test_name.clone()) {
                    return Err(Failure::assert(
                        "unique-test-execution",
                        format!("test {test_name} was picked more than once"),
                    ));
                }
                expect_eq!("monotonic-index", index, w.state.next_expected_index);
                w.state.next_expected_index += 1;
            }
            SchedulerReply::NoWork { .. } => {
                let app = w.app::<SchedulerApp>("scheduler");
                match sent_action {
                    SchedulerAction::Pick { .. } => {
                        // Exact eligibility invariant: `pick_next(None)` may ONLY return None
                        // when EVERY remaining unpicked test is blocked by an active sequential lock.
                        let unblocked: Vec<&str> = app
                            .all_test_fqns
                            .iter()
                            .enumerate()
                            .filter(|(_, fqn)| !w.state.picked_tests.contains(*fqn))
                            .filter(|(idx, _)| !app.is_module_blocked(&app.all_test_keys[*idx].2))
                            .map(|(_, fqn)| fqn.as_str())
                            .collect();
                        if !unblocked.is_empty() {
                            return Err(Failure::assert(
                                "no-deadlock-progress",
                                format!(
                                    "pick_next(None) returned None even though unblocked tests remained: {unblocked:?}"
                                ),
                            ));
                        }
                    }
                    SchedulerAction::PickSpecific { target_idx, .. } => {
                        let target_fqn = &app.all_test_fqns[target_idx];
                        let target_mod = &app.all_test_keys[target_idx].2;
                        let target_unpicked = !w.state.picked_tests.contains(target_fqn);
                        if target_unpicked && !app.is_module_blocked(target_mod) {
                            return Err(Failure::assert(
                                "no-deadlock-progress-specific",
                                format!(
                                    "pick_next(Some({target_fqn})) returned None even though target was unpicked and not blocked by any sequential lock"
                                ),
                            ));
                        }
                    }
                    SchedulerAction::Finish { .. } => {}
                }
            }
            SchedulerReply::Finished { .. } => {}
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, ModelState>) -> Result<(), Failure> {
        let app = w.app::<SchedulerApp>("scheduler");

        // 1. Accounting: remaining + picked == total, and is_done matches remaining == 0.
        expect_eq!(
            "remaining-accounting",
            app.execution.remaining() + w.state.picked_tests.len(),
            app.total_tests
        );
        expect_eq!(
            "is-done-matches-remaining",
            app.execution.is_done(),
            app.execution.remaining() == 0
        );

        // 2. Every dependency constructor runs at most once across the entire suite execution.
        for dep in &app.dep_trackers {
            let count = dep.constructs.load(Ordering::SeqCst);
            if count > 1 {
                return Err(Failure::assert(
                    "dep-constructed-at-most-once",
                    format!(
                        "dep {} was constructed {} times (expected <= 1)",
                        dep.dep_id, count
                    ),
                ));
            }
        }

        // 3. Sequential mutual exclusion: no two concurrently in-flight tests may belong
        //    to the same `#[sequential]` subtree (including ancestor-descendant pairs).
        let active: Vec<&InFlightTest> = app.in_flight.values().collect();
        for seq_mod in &app.sequential_modules {
            let mut inside_seq = Vec::new();
            for t in &active {
                if is_ancestor_or_eq(seq_mod, &t.module_path) {
                    inside_seq.push(t.test_name.as_str());
                }
            }
            if inside_seq.len() > 1 {
                return Err(Failure::assert(
                    "sequential-mutual-exclusion",
                    format!(
                        "sequential module '{seq_mod}' has {} tests running concurrently: {:?}",
                        inside_seq.len(),
                        inside_seq
                    ),
                ));
            }
        }

        Ok(())
    }
}

fn main() {
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = vec![
        Box::new(SchedulerTest {
            mode: DriverMode::Sync,
        }),
        Box::new(SchedulerTest {
            mode: DriverMode::Tokio,
        }),
        Box::new(events_model::CargoTestREventsTest),
    ];
    if let Err(err) = serve_tests(tests) {
        eprintln!("test-r-tear host error: {err}");
        std::process::exit(1);
    }
}

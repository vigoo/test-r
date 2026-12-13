use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tear_pbt::prelude::*;
use test_r_core::args::Arguments;
use test_r_core::desert_rust::{deserialize, serialize_to_byte_vec};
use test_r_core::execution::TestSuiteExecution;
use test_r_core::host_capture::{HostLogRecord, HostWindow, attribute_records_to_tests};
use test_r_core::internal::{
    CapturedOutput, CloneableCodec, DepScope, DependencyConstructor, FailureCause,
    HostedRpcChannel, HostedRpcDep, HostedRpcOwnerCell, RegisteredDependency, RegisteredTest,
    RegisteredTestSuiteProperty, RpcFactory, TestFunction, TestProperties, TestResult,
    WorkerReconstructor,
};
use test_r_core::ipc::{
    HostedRpcReplyBody, IpcCommand, IpcResponse, SerializableFailureKind, SerializableTestAttempt,
    SerializableTestResult, TestRetry, read_frame, read_frame_async, write_frame,
    write_frame_async,
};
use test_r_core::stats::Summary;

const MODULES: [&str; 5] = ["", "a", "a::b", "a::c", "b"];
const DEP_NAMES: [&str; 4] = ["d0", "d1", "d2", "d3"];

fn is_ancestor_or_eq(ancestor: &str, descendant: &str) -> bool {
    ancestor.is_empty()
        || ancestor == descendant
        || descendant.starts_with(&format!("{ancestor}::"))
}

struct DummyRpcOwner {
    tag: u64,
}

struct DummyRpcStub {
    channel: HostedRpcChannel,
}

impl HostedRpcDep for DummyRpcOwner {
    type Stub = DummyRpcStub;
    fn dispatch(&mut self, _method_idx: u32, _args: &[u8]) -> Result<Vec<u8>, String> {
        Ok(self.tag.to_le_bytes().to_vec())
    }
    fn build_stub(channel: HostedRpcChannel) -> Self::Stub {
        DummyRpcStub { channel }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
enum ScopeChoice {
    Shared,
    PerWorker,
    Cloneable,
    Hosted,
    HostedRpc,
}

impl ScopeChoice {
    fn to_dep_scope(self) -> DepScope {
        match self {
            ScopeChoice::Shared => DepScope::Shared,
            ScopeChoice::PerWorker => DepScope::PerWorker,
            ScopeChoice::Cloneable => DepScope::Cloneable,
            ScopeChoice::Hosted => DepScope::Hosted,
            ScopeChoice::HostedRpc => DepScope::HostedRpc,
        }
    }

    fn discovery_name(self) -> &'static str {
        match self {
            ScopeChoice::Shared => "shared",
            ScopeChoice::PerWorker => "per_worker",
            ScopeChoice::Cloneable => "cloneable",
            ScopeChoice::Hosted => "hosted",
            ScopeChoice::HostedRpc => "hosted_rpc",
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct DepSpec {
    #[arbitrary(with = gens::usize_range(0..=4))]
    mod_idx: usize,
    #[arbitrary(with = gens::usize_range(0..=3))]
    name_idx: usize,
    scope: ScopeChoice,
    /// Bitmask of candidate dep names (from DEP_NAMES) this dep may depend on.
    /// Filtered during construction so edges are strictly acyclic and in-scope.
    #[arbitrary(with = gens::u8_range(0..=15))]
    dep_mask: u8,
    has_label: bool,
}

#[derive(Clone, Debug, Arbitrary)]
struct TestSpec {
    #[arbitrary(with = gens::usize_range(0..=4))]
    mod_idx: usize,
    /// `None` models a test with unknown deps (disables pruning in its subtree).
    /// `Some(mask)` picks a subset of in-scope dep names.
    #[arbitrary(with = gens::option(gens::u8_range(0..=15)))]
    dep_mask: Option<u8>,
    is_ignored: bool,
    #[arbitrary(with = gens::usize_range(0..=2))]
    tag_idx: usize,
}

#[derive(Clone, Debug, Arbitrary)]
struct SuiteSpec {
    #[arbitrary(with = gens::vec(DepSpec::arbitrary(), 0..=7))]
    deps: Vec<DepSpec>,
    #[arbitrary(with = gens::vec(TestSpec::arbitrary(), 0..=8))]
    tests: Vec<TestSpec>,
    /// Bitmask over MODULES marking modules as `#[sequential]`.
    #[arbitrary(with = gens::u8_range(0..=31))]
    seq_mask: u8,
    #[arbitrary(with = gens::option(gens::u64_range(0..=100)))]
    shuffle_seed: Option<u64>,
    include_ignored: bool,
    #[arbitrary(with = gens::option(gens::usize_range(0..=2)))]
    filter_mode: Option<usize>,
}

struct BuiltDep {
    reg: RegisteredDependency,
    dep_id: String,
    module_path: String,
    name: String,
    scope: ScopeChoice,
    value_tag: u64,
    construct_count: Arc<AtomicUsize>,
    worker_reconstruct_count: Arc<AtomicUsize>,
}

fn extract_tag(val: &Arc<dyn Any + Send + Sync>) -> u64 {
    if let Some(v) = val.downcast_ref::<u64>() {
        *v
    } else if let Some(stub) = val.downcast_ref::<DummyRpcStub>() {
        let bytes = stub
            .channel
            .call(0, Vec::new())
            .expect("HostedRpc stub dispatch must succeed");
        let arr: [u8; 8] = bytes.as_slice().try_into().expect("8-byte u64 rpc reply");
        u64::from_le_bytes(arr)
    } else if val.downcast_ref::<HostedRpcOwnerCell>().is_some() {
        0
    } else {
        panic!("unexpected dep value type")
    }
}

/// Build a valid, acyclic set of dependencies, tests, and suite props from `SuiteSpec`.
/// Deduplicates `(module_path, name)` pairs and enforces strict topological ordering.
fn build_suite(
    spec: &SuiteSpec,
    allow_unknown_deps: bool,
    use_async_constructors: bool,
    include_hosted_rpc: bool,
) -> (
    Vec<BuiltDep>,
    Vec<RegisteredTest>,
    Vec<RegisteredTestSuiteProperty>,
    Arguments,
) {
    let mut built_deps: Vec<BuiltDep> = Vec::new();
    let mut seen_mod_name: BTreeSet<(usize, usize)> = BTreeSet::new();

    let mut sorted_specs: Vec<&DepSpec> = spec.deps.iter().collect();
    sorted_specs.sort_by_key(|d| (MODULES[d.mod_idx].len(), d.mod_idx, d.name_idx));
    let mut mod_defined_names: BTreeSet<(usize, usize)> = BTreeSet::new();
    for d in &sorted_specs {
        mod_defined_names.insert((d.mod_idx, d.name_idx));
    }

    for (idx, d) in sorted_specs.iter().enumerate() {
        if !seen_mod_name.insert((d.mod_idx, d.name_idx)) {
            continue;
        }
        let module_path = MODULES[d.mod_idx].to_string();
        let name = DEP_NAMES[d.name_idx].to_string();
        let value_tag = (idx as u64) + 1;
        let construct_count = Arc::new(AtomicUsize::new(0));
        let worker_reconstruct_count = Arc::new(AtomicUsize::new(0));

        let mut dep_edges: Vec<String> = Vec::new();
        for (bit, &target_name) in DEP_NAMES.iter().enumerate() {
            if (d.dep_mask & (1 << bit)) == 0 {
                continue;
            }
            if target_name == name {
                continue;
            }
            let defined_here = mod_defined_names.contains(&(d.mod_idx, bit));
            let visible = if defined_here {
                bit < d.name_idx
            } else {
                built_deps.iter().any(|prev| {
                    prev.name == target_name && is_ancestor_or_eq(&prev.module_path, &module_path)
                })
            };
            if visible {
                dep_edges.push(target_name.to_string());
            }
        }

        let effective_scope = if !include_hosted_rpc && d.scope == ScopeChoice::HostedRpc {
            ScopeChoice::Hosted
        } else {
            d.scope
        };
        let scope = effective_scope.to_dep_scope();

        let counter = construct_count.clone();
        let required_edges = dep_edges.clone();
        let constructor = if use_async_constructors {
            DependencyConstructor::Async(Arc::new(move |view| {
                let counter = counter.clone();
                let required_edges = required_edges.clone();
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    for req in &required_edges {
                        assert!(
                            view.get(req).is_some(),
                            "missing required async constructor dep '{req}'"
                        );
                    }
                    if scope == DepScope::HostedRpc {
                        Arc::new(HostedRpcOwnerCell::from_owner(DummyRpcOwner {
                            tag: value_tag,
                        })) as Arc<dyn Any + Send + Sync>
                    } else {
                        Arc::new(value_tag) as Arc<dyn Any + Send + Sync>
                    }
                })
            }))
        } else {
            DependencyConstructor::Sync(Arc::new(move |view| {
                counter.fetch_add(1, Ordering::SeqCst);
                for req in &required_edges {
                    assert!(
                        view.get(req).is_some(),
                        "missing required constructor dep '{req}'"
                    );
                }
                if scope == DepScope::HostedRpc {
                    Arc::new(HostedRpcOwnerCell::from_owner(DummyRpcOwner {
                        tag: value_tag,
                    })) as Arc<dyn Any + Send + Sync>
                } else {
                    Arc::new(value_tag) as Arc<dyn Any + Send + Sync>
                }
            }))
        };

        let codec = CloneableCodec {
            to_wire: Arc::new(|any: Arc<dyn Any + Send + Sync>| {
                let v = any.downcast::<u64>().expect("dep value must be u64");
                (*v).to_le_bytes().to_vec()
            }),
            from_wire_bytes: Arc::new(|bytes: &[u8]| {
                let arr: [u8; 8] = bytes.try_into().expect("8-byte u64 wire payload");
                Arc::new(u64::from_le_bytes(arr)) as Arc<dyn Any + Send + Sync>
            }),
        };

        let w_counter = worker_reconstruct_count.clone();
        let worker_fn = matches!(scope, DepScope::Cloneable | DepScope::Hosted).then(|| {
            if use_async_constructors {
                WorkerReconstructor::Async(Arc::new(move |wire_payload, _deps| {
                    let w_counter = w_counter.clone();
                    Box::pin(async move {
                        w_counter.fetch_add(1, Ordering::SeqCst);
                        wire_payload
                    })
                }))
            } else {
                WorkerReconstructor::Sync(Arc::new(move |wire_payload, _deps| {
                    w_counter.fetch_add(1, Ordering::SeqCst);
                    wire_payload
                }))
            }
        });

        let rpc_factory = (scope == DepScope::HostedRpc).then(|| RpcFactory {
            owner_into_cell: Arc::new(|any: Arc<dyn Any + Send + Sync>| {
                any.downcast::<HostedRpcOwnerCell>()
                    .expect("HostedRpc constructor must produce HostedRpcOwnerCell")
            }),
            build_stub: Arc::new(|channel: HostedRpcChannel| {
                Arc::new(DummyRpcStub { channel }) as Arc<dyn Any + Send + Sync>
            }),
        });

        let labels = if d.has_label {
            vec![("role".to_string(), format!("r{idx}"))]
        } else {
            Vec::new()
        };

        let reg = RegisteredDependency {
            name: name.clone(),
            crate_name: "tcrate".to_string(),
            module_path: module_path.clone(),
            constructor,
            dependencies: dep_edges,
            scope,
            worker_fn,
            cloneable_codec: (scope == DepScope::Cloneable).then(|| codec.clone()),
            hosted_codec: (scope == DepScope::Hosted).then_some(codec),
            rpc_factory,
            companions: Vec::new(),
            labels,
        };
        let dep_id = reg.qualified_id();
        built_deps.push(BuiltDep {
            reg,
            dep_id,
            module_path,
            name,
            scope: effective_scope,
            value_tag,
            construct_count,
            worker_reconstruct_count,
        });
    }

    let mut tests: Vec<RegisteredTest> = Vec::new();
    for (idx, t) in spec.tests.iter().enumerate() {
        let module_path = MODULES[t.mod_idx].to_string();
        let dep_list = match t.dep_mask {
            None if allow_unknown_deps => None,
            mask_opt => {
                let mask = mask_opt.unwrap_or(0);
                let mut list = Vec::new();
                for (bit, &dep_name) in DEP_NAMES.iter().enumerate() {
                    if (mask & (1 << bit)) == 0 {
                        continue;
                    }
                    let visible = built_deps.iter().any(|d| {
                        d.name == dep_name && is_ancestor_or_eq(&d.module_path, &module_path)
                    });
                    if visible {
                        list.push(dep_name.to_string());
                    }
                }
                Some(list)
            }
        };

        let mut props = TestProperties {
            is_ignored: t.is_ignored,
            ..TestProperties::default()
        };
        if t.tag_idx > 0 {
            props.tags.push(format!("tag{}", t.tag_idx));
        }

        tests.push(RegisteredTest {
            name: format!("t{idx}"),
            crate_name: "tcrate".to_string(),
            module_path,
            run: TestFunction::Sync(Arc::new(|_| Box::new(()))),
            props,
            dependencies: dep_list,
        });
    }

    let mut suite_props: Vec<RegisteredTestSuiteProperty> = Vec::new();
    for (bit, &mod_path) in MODULES.iter().enumerate() {
        if (spec.seq_mask & (1 << bit)) != 0 {
            let (parent_mod, suite_name) = match mod_path.rsplit_once("::") {
                Some((parent, name)) => (parent.to_string(), name.to_string()),
                None => (String::new(), mod_path.to_string()),
            };
            suite_props.push(RegisteredTestSuiteProperty::Sequential {
                name: suite_name,
                crate_name: "tcrate".to_string(),
                module_path: parent_mod,
            });
        }
    }

    let mut args = Arguments {
        include_ignored: spec.include_ignored,
        shuffle_seed: spec.shuffle_seed,
        ..Arguments::default()
    };
    match spec.filter_mode {
        Some(0) => args.filter.push("a::".to_string()),
        Some(1) => args.skip.push("t0".to_string()),
        Some(2) => args.filter.push(":tag:tag1".to_string()),
        _ => {}
    }

    (built_deps, tests, suite_props, args)
}

fn expected_dep<'a>(deps: &'a [BuiltDep], module_path: &str, dep_name: &str) -> &'a BuiltDep {
    deps.iter()
        .filter(|d| d.name == dep_name && is_ancestor_or_eq(&d.module_path, module_path))
        .max_by_key(|d| d.module_path.len())
        .expect("declared test dep must be in scope")
}

fn visible_dep_names(deps: &[BuiltDep], module_path: &str) -> BTreeSet<String> {
    deps.iter()
        .filter(|d| is_ancestor_or_eq(&d.module_path, module_path))
        .map(|d| d.name.clone())
        .collect()
}

/// Property 1: `TestSuiteExecution::construct` + drain invariants + sync/tokio parity
/// (including `DependencyConstructor::Async` under tokio).
#[tear_pbt::test(runs = 200)]
fn execution_tree_drain_and_sync_async_parity(cx: &mut PropCx, spec: SuiteSpec) {
    let (built_sync, tests_sync, props_sync, args_sync) = build_suite(&spec, true, false, false);
    let reg_deps_sync: Vec<RegisteredDependency> =
        built_sync.iter().map(|d| d.reg.clone()).collect();

    let (mut exec_sync, filtered_sync) =
        TestSuiteExecution::construct(&args_sync, &reg_deps_sync, &tests_sync, &props_sync);

    cx.collect(if filtered_sync.is_empty() {
        "empty-filtered"
    } else {
        "non-empty"
    });
    prop_assert_eq!(exec_sync.remaining(), filtered_sync.len());
    prop_assert_eq!(exec_sync.is_done(), filtered_sync.is_empty());

    let mut seen_sync: Vec<(String, BTreeMap<String, u64>)> = Vec::new();
    let mut expected_idx = 0usize;
    while let Some(te) = exec_sync.pick_next_sync(None) {
        prop_assert_eq!(te.index, expected_idx);
        expected_idx += 1;

        let mut observed_deps = BTreeMap::new();
        let names_to_check: Vec<String> = match &te.test.dependencies {
            Some(declared) => declared.clone(),
            None => visible_dep_names(&built_sync, &te.test.module_path)
                .into_iter()
                .collect(),
        };
        for dep_name in &names_to_check {
            let raw = te.deps.get(dep_name);
            prop_assert!(
                raw.is_some(),
                "test {} missing dep {}",
                te.test.fully_qualified_name(),
                dep_name
            );
            let val = extract_tag(raw.as_ref().unwrap());
            let want = expected_dep(&built_sync, &te.test.module_path, dep_name).value_tag;
            prop_assert_eq!(
                val,
                want,
                "shadowing mismatch for {} in {}",
                dep_name,
                te.test.fully_qualified_name()
            );
            observed_deps.insert(dep_name.clone(), val);
        }
        seen_sync.push((te.test.fully_qualified_name(), observed_deps));
    }

    prop_assert_eq!(exec_sync.remaining(), 0);
    prop_assert!(exec_sync.is_done());

    let mut got_names: Vec<String> = seen_sync.iter().map(|(n, _)| n.clone()).collect();
    let mut want_names: Vec<String> = filtered_sync
        .iter()
        .map(|t| t.fully_qualified_name())
        .collect();
    got_names.sort();
    want_names.sort();
    prop_assert_eq!(got_names, want_names);

    for d in &built_sync {
        let count = d.construct_count.load(Ordering::SeqCst);
        prop_assert!(
            count <= 1,
            "dep {} constructed {} times in sync drain",
            d.dep_id,
            count
        );
    }

    // Run identical spec through tokio with async constructors and verify full parity.
    let (built_async, tests_async, props_async, args_async) = build_suite(&spec, true, true, false);
    let reg_deps_async: Vec<RegisteredDependency> =
        built_async.iter().map(|d| d.reg.clone()).collect();
    let (mut exec_async, filtered_async) =
        TestSuiteExecution::construct(&args_async, &reg_deps_async, &tests_async, &props_async);

    prop_assert_eq!(filtered_async.len(), filtered_sync.len());

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let seen_async: Vec<(String, BTreeMap<String, u64>)> = rt.block_on(async {
        let mut out = Vec::new();
        let mut idx = 0usize;
        while let Some(te) = exec_async.pick_next(None).await {
            assert_eq!(te.index, idx);
            idx += 1;
            let mut observed = BTreeMap::new();
            let names_to_check: Vec<String> = match &te.test.dependencies {
                Some(declared) => declared.clone(),
                None => visible_dep_names(&built_async, &te.test.module_path)
                    .into_iter()
                    .collect(),
            };
            for dep_name in &names_to_check {
                let val = extract_tag(
                    &te.deps
                        .get(dep_name)
                        .expect("async test missing expected dep"),
                );
                observed.insert(dep_name.clone(), val);
            }
            out.push((te.test.fully_qualified_name(), observed));
        }
        out
    });

    prop_assert_eq!(exec_async.remaining(), 0);
    prop_assert_eq!(seen_async, seen_sync);

    let sync_counts: Vec<usize> = built_sync
        .iter()
        .map(|d| d.construct_count.load(Ordering::SeqCst))
        .collect();
    let async_counts: Vec<usize> = built_async
        .iter()
        .map(|d| d.construct_count.load(Ordering::SeqCst))
        .collect();
    prop_assert_eq!(async_counts, sync_counts);
}

/// Property 2: Parent shared dependency collection + `mark_parent_provided_leaves_and_prune`
/// across ALL scopes (`Shared`, `PerWorker`, `Cloneable`, `Hosted`, `HostedRpc`) in BOTH:
/// - real no-spawn-workers order (`sync.rs` / `tokio.rs`),
/// - real spawn-workers worker-tree reconstruction (proving constructor-only upstream
///   `Hosted`/`Cloneable` deps never run `worker_fn` / `from_descriptor`), and
/// - full sync vs tokio async parity.
#[tear_pbt::test(runs = 200)]
fn parent_shared_collection_and_no_double_construct(cx: &mut PropCx, spec: SuiteSpec) {
    // 1. No-spawn-workers path (sync) — mirrors `sync.rs` lines 155-208 verbatim.
    let (built_sync, tests_sync, props_sync, args_sync) = build_suite(&spec, true, false, true);
    let reg_deps_sync: Vec<RegisteredDependency> =
        built_sync.iter().map(|d| d.reg.clone()).collect();
    let (mut exec_sync, filtered_sync) =
        TestSuiteExecution::construct(&args_sync, &reg_deps_sync, &tests_sync, &props_sync);

    if filtered_sync.is_empty() {
        cx.collect("empty");
        return;
    }
    cx.collect("non-empty");

    let parent_sync = exec_sync.collect_parent_shared_dependencies_sync();

    for d in &built_sync {
        let count = d.construct_count.load(Ordering::SeqCst);
        prop_assert!(
            count <= 1,
            "dep {} constructed {} times during parent collection",
            d.dep_id,
            count
        );
    }

    if !exec_sync.has_cloneable_dependencies()
        && !exec_sync.has_hosted_dependencies()
        && !exec_sync.has_hosted_rpc_dependencies()
    {
        for d in &built_sync {
            prop_assert_eq!(
                d.construct_count.load(Ordering::SeqCst),
                0,
                "pure Shared/PerWorker dep {} was unexpectedly constructed in parent",
                d.dep_id
            );
        }
    }

    let wire_codecs: HashMap<String, (CloneableCodec, WorkerReconstructor)> = built_sync
        .iter()
        .filter_map(|d| {
            let codec = match d.reg.scope {
                DepScope::Cloneable => d.reg.cloneable_codec.as_ref(),
                DepScope::Hosted => d.reg.hosted_codec.as_ref(),
                _ => None,
            };
            match (codec, &d.reg.worker_fn) {
                (Some(c), Some(wf)) => Some((d.dep_id.clone(), (c.clone(), wf.clone()))),
                _ => None,
            }
        })
        .collect();
    let rpc_factories: HashMap<String, RpcFactory> = built_sync
        .iter()
        .filter_map(|d| {
            d.reg
                .rpc_factory
                .as_ref()
                .map(|f| (d.dep_id.clone(), f.clone()))
        })
        .collect();
    let rpc_cells: HashMap<String, Arc<HostedRpcOwnerCell>> =
        parent_sync.hosted_rpc_owner_cells.iter().cloned().collect();

    // Real `sync.rs` pre-prune step for no-spawn-workers mode.
    let mut leaf_ids: HashSet<String> = parent_sync
        .cloneable_wire_bytes
        .iter()
        .map(|(id, _)| id.clone())
        .chain(
            parent_sync
                .hosted_descriptor_bytes
                .iter()
                .map(|(id, _)| id.clone()),
        )
        .chain(
            rpc_cells
                .keys()
                .filter(|id| rpc_factories.contains_key(*id))
                .cloned(),
        )
        .chain(
            parent_sync
                .parent_constructed_shared_values
                .iter()
                .map(|(id, _)| id.clone()),
        )
        .collect();
    exec_sync.mark_parent_provided_leaves_and_prune(&leaf_ids);

    // Real `sync.rs` installation order: Cloneable -> Hosted -> HostedRpc -> Shared.
    for (dep_id, val) in &parent_sync.cloneable_local_values {
        if exec_sync.contains_dependency(dep_id) {
            prop_assert!(exec_sync.provide_cloneable_value(dep_id, val.clone()));
        }
    }
    for (dep_id, bytes) in &parent_sync.hosted_descriptor_bytes {
        if exec_sync.contains_dependency(dep_id) {
            let (codec, wf) = &wire_codecs[dep_id];
            let payload = (codec.from_wire_bytes)(bytes);
            let empty: Arc<dyn test_r_core::internal::DependencyView + Send + Sync> =
                Arc::new(HashMap::<String, Arc<dyn Any + Send + Sync>>::new());
            let WorkerReconstructor::Sync(f) = wf else {
                unreachable!()
            };
            let handle = f(payload, empty);
            prop_assert!(exec_sync.provide_cloneable_value(dep_id, handle));
        }
    }
    let transport: Arc<dyn test_r_core::internal::HostedRpcTransport> = Arc::new(
        test_r_core::internal::InProcessHostedRpcTransport::new(rpc_cells.clone()),
    );
    for (dep_id, factory) in &rpc_factories {
        if rpc_cells.contains_key(dep_id) && exec_sync.contains_dependency(dep_id) {
            let channel = HostedRpcChannel::new(dep_id.clone(), transport.clone());
            let stub = (factory.build_stub)(channel);
            prop_assert!(exec_sync.provide_cloneable_value(dep_id, stub));
        }
    }
    for (dep_id, val) in &parent_sync.parent_constructed_shared_values {
        if exec_sync.contains_dependency(dep_id) {
            prop_assert!(exec_sync.provide_materialized_shared_value(dep_id, val.clone()));
        }
    }

    // Any Hosted dep pruned as constructor-only must NOT have run `worker_fn` (`from_descriptor`).
    for d in &built_sync {
        if d.scope == ScopeChoice::Hosted && !exec_sync.contains_dependency(&d.dep_id) {
            prop_assert_eq!(
                d.worker_reconstruct_count.load(Ordering::SeqCst),
                0,
                "constructor-only Hosted dep {} ran from_descriptor unnecessarily",
                d.dep_id
            );
        }
    }

    while let Some(te) = exec_sync.pick_next_sync(None) {
        let names_to_check: Vec<String> = match &te.test.dependencies {
            Some(declared) => declared.clone(),
            None => visible_dep_names(&built_sync, &te.test.module_path)
                .into_iter()
                .collect(),
        };
        for dep_name in &names_to_check {
            let raw = te.deps.get(dep_name);
            prop_assert!(
                raw.is_some(),
                "test {} missing dep {} after parent pre-population",
                te.test.fully_qualified_name(),
                dep_name
            );
            let val = extract_tag(raw.as_ref().unwrap());
            let want = expected_dep(&built_sync, &te.test.module_path, dep_name).value_tag;
            prop_assert_eq!(val, want);
        }
    }

    for d in &built_sync {
        let count = d.construct_count.load(Ordering::SeqCst);
        prop_assert!(
            count <= 1,
            "dep {} ({:?}) constructed {} times across parent + no-spawn-workers drain",
            d.dep_id,
            d.scope,
            count
        );
    }

    // 2. Spawn-workers path simulation: parent filters wire bytes using leaf-only pre-prune
    //    (without `parent_constructed_shared_values`), and a fresh worker tree receives only
    //    the filtered wire bytes and installs HostedRpc stubs.
    let (built_worker, tests_worker, props_worker, args_worker) =
        build_suite(&spec, true, false, true);
    let reg_deps_worker: Vec<RegisteredDependency> =
        built_worker.iter().map(|d| d.reg.clone()).collect();
    let (mut parent_exec_for_filter, _) =
        TestSuiteExecution::construct(&args_worker, &reg_deps_worker, &tests_worker, &props_worker);
    let (mut worker_exec, _) =
        TestSuiteExecution::construct(&args_worker, &reg_deps_worker, &tests_worker, &props_worker);
    leaf_ids.clear();
    for (id, _) in &parent_sync.cloneable_wire_bytes {
        leaf_ids.insert(id.clone());
    }
    for (id, _) in &parent_sync.hosted_descriptor_bytes {
        leaf_ids.insert(id.clone());
    }
    for id in rpc_cells.keys() {
        if rpc_factories.contains_key(id) {
            leaf_ids.insert(id.clone());
        }
    }
    parent_exec_for_filter.mark_parent_provided_leaves_and_prune(&leaf_ids);

    // Worker installs HostedRpc stubs first (matching `sync.rs:410`), then receives
    // parent-filtered Cloneable and Hosted wire bytes.
    for (dep_id, factory) in &rpc_factories {
        let channel = HostedRpcChannel::new(dep_id.clone(), transport.clone());
        let stub = (factory.build_stub)(channel);
        let _ = worker_exec.provide_cloneable_value(dep_id, stub);
    }
    let worker_codecs: HashMap<String, (CloneableCodec, WorkerReconstructor)> = built_worker
        .iter()
        .filter_map(|d| {
            let codec = match d.reg.scope {
                DepScope::Cloneable => d.reg.cloneable_codec.as_ref(),
                DepScope::Hosted => d.reg.hosted_codec.as_ref(),
                _ => None,
            };
            match (codec, &d.reg.worker_fn) {
                (Some(c), Some(wf)) => Some((d.dep_id.clone(), (c.clone(), wf.clone()))),
                _ => None,
            }
        })
        .collect();
    for (dep_id, bytes) in parent_sync
        .cloneable_wire_bytes
        .iter()
        .chain(parent_sync.hosted_descriptor_bytes.iter())
        .filter(|(id, _)| parent_exec_for_filter.contains_dependency(id))
    {
        prop_assert!(
            worker_exec.contains_dependency(dep_id),
            "parent-retained wire dep {dep_id} missing from worker execution tree"
        );
        let (codec, wf) = &worker_codecs[dep_id];
        let payload = (codec.from_wire_bytes)(bytes);
        let empty: Arc<dyn test_r_core::internal::DependencyView + Send + Sync> =
            Arc::new(HashMap::<String, Arc<dyn Any + Send + Sync>>::new());
        let WorkerReconstructor::Sync(f) = wf else {
            unreachable!()
        };
        let val = f(payload, empty);
        prop_assert!(worker_exec.provide_cloneable_value(dep_id, val));
    }
    for d in &built_worker {
        if d.scope == ScopeChoice::Hosted && !worker_exec.contains_dependency(&d.dep_id) {
            prop_assert_eq!(
                d.worker_reconstruct_count.load(Ordering::SeqCst),
                0,
                "spawn-worker ran from_descriptor for pruned Hosted dep {}",
                d.dep_id
            );
        }
    }
    while let Some(te) = worker_exec.pick_next_sync(None) {
        let names_to_check: Vec<String> = match &te.test.dependencies {
            Some(declared) => declared.clone(),
            None => visible_dep_names(&built_worker, &te.test.module_path)
                .into_iter()
                .collect(),
        };
        for dep_name in &names_to_check {
            let raw = te.deps.get(dep_name);
            prop_assert!(raw.is_some(), "worker missing dep {dep_name}");
            let val = extract_tag(raw.as_ref().unwrap());
            let want = expected_dep(&built_worker, &te.test.module_path, dep_name).value_tag;
            prop_assert_eq!(val, want);
        }
    }
    // Worker must NEVER run user constructors for Cloneable/Hosted/HostedRpc deps!
    for d in &built_worker {
        if matches!(
            d.scope,
            ScopeChoice::Cloneable | ScopeChoice::Hosted | ScopeChoice::HostedRpc
        ) {
            prop_assert_eq!(
                d.construct_count.load(Ordering::SeqCst),
                0,
                "worker ran parent-only constructor for {:?} dep {}",
                d.scope,
                d.dep_id
            );
        }
    }

    // 3. Full Tokio async collection + pre-population + drain parity (with async constructors).
    let (built_async, tests_async, props_async, args_async) = build_suite(&spec, true, true, true);
    let reg_deps_async: Vec<RegisteredDependency> =
        built_async.iter().map(|d| d.reg.clone()).collect();
    let (mut exec_async, _) =
        TestSuiteExecution::construct(&args_async, &reg_deps_async, &tests_async, &props_async);

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let parent_async = rt.block_on(exec_async.collect_parent_shared_dependencies_async());

    let sync_cloneable: HashMap<_, _> = parent_sync.cloneable_wire_bytes.into_iter().collect();
    let async_cloneable: HashMap<_, _> =
        parent_async.cloneable_wire_bytes.iter().cloned().collect();
    prop_assert_eq!(async_cloneable, sync_cloneable);

    let sync_hosted: HashMap<_, _> = parent_sync.hosted_descriptor_bytes.into_iter().collect();
    let async_hosted: HashMap<_, _> = parent_async
        .hosted_descriptor_bytes
        .iter()
        .cloned()
        .collect();
    prop_assert_eq!(async_hosted, sync_hosted);

    let sync_shared_ids: BTreeSet<String> = parent_sync
        .parent_constructed_shared_values
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    let async_shared_ids: BTreeSet<String> = parent_async
        .parent_constructed_shared_values
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    prop_assert_eq!(async_shared_ids, sync_shared_ids);

    let sync_rpc_ids: BTreeSet<String> = rpc_cells.keys().cloned().collect();
    let async_rpc_ids: BTreeSet<String> = parent_async
        .hosted_rpc_owner_cells
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    prop_assert_eq!(async_rpc_ids, sync_rpc_ids);

    // Build async codec/factory maps from `built_async` (exercising `WorkerReconstructor::Async`).
    let async_wire_codecs: HashMap<String, (CloneableCodec, WorkerReconstructor)> = built_async
        .iter()
        .filter_map(|d| {
            let codec = match d.reg.scope {
                DepScope::Cloneable => d.reg.cloneable_codec.as_ref(),
                DepScope::Hosted => d.reg.hosted_codec.as_ref(),
                _ => None,
            };
            match (codec, &d.reg.worker_fn) {
                (Some(c), Some(wf)) => Some((d.dep_id.clone(), (c.clone(), wf.clone()))),
                _ => None,
            }
        })
        .collect();
    let async_rpc_factories: HashMap<String, RpcFactory> = built_async
        .iter()
        .filter_map(|d| {
            d.reg
                .rpc_factory
                .as_ref()
                .map(|f| (d.dep_id.clone(), f.clone()))
        })
        .collect();

    // Pre-populate and drain async execution tree too, checking no double-construction.
    let async_rpc_cells: HashMap<String, Arc<HostedRpcOwnerCell>> = parent_async
        .hosted_rpc_owner_cells
        .iter()
        .cloned()
        .collect();
    let async_leaf_ids: HashSet<String> = parent_async
        .cloneable_wire_bytes
        .iter()
        .map(|(id, _)| id.clone())
        .chain(
            parent_async
                .hosted_descriptor_bytes
                .iter()
                .map(|(id, _)| id.clone()),
        )
        .chain(
            async_rpc_cells
                .keys()
                .filter(|id| async_rpc_factories.contains_key(*id))
                .cloned(),
        )
        .chain(
            parent_async
                .parent_constructed_shared_values
                .iter()
                .map(|(id, _)| id.clone()),
        )
        .collect();
    exec_async.mark_parent_provided_leaves_and_prune(&async_leaf_ids);
    for (dep_id, val) in &parent_async.cloneable_local_values {
        if exec_async.contains_dependency(dep_id) {
            prop_assert!(exec_async.provide_cloneable_value(dep_id, val.clone()));
        }
    }
    rt.block_on(async {
        for (dep_id, bytes) in &parent_async.hosted_descriptor_bytes {
            if exec_async.contains_dependency(dep_id) {
                let (codec, wf) = &async_wire_codecs[dep_id];
                let payload = (codec.from_wire_bytes)(bytes);
                let empty: Arc<dyn test_r_core::internal::DependencyView + Send + Sync> =
                    Arc::new(HashMap::<String, Arc<dyn Any + Send + Sync>>::new());
                let WorkerReconstructor::Async(f) = wf else {
                    unreachable!()
                };
                assert!(exec_async.provide_cloneable_value(dep_id, f(payload, empty).await));
            }
        }
    });
    let async_transport: Arc<dyn test_r_core::internal::HostedRpcTransport> = Arc::new(
        test_r_core::internal::InProcessHostedRpcTransport::new(async_rpc_cells.clone()),
    );
    for (dep_id, factory) in &async_rpc_factories {
        if async_rpc_cells.contains_key(dep_id) && exec_async.contains_dependency(dep_id) {
            let channel = HostedRpcChannel::new(dep_id.clone(), async_transport.clone());
            prop_assert!(exec_async.provide_cloneable_value(dep_id, (factory.build_stub)(channel)));
        }
    }
    for (dep_id, val) in &parent_async.parent_constructed_shared_values {
        if exec_async.contains_dependency(dep_id) {
            prop_assert!(exec_async.provide_materialized_shared_value(dep_id, val.clone()));
        }
    }
    for d in &built_async {
        if d.scope == ScopeChoice::Hosted && !exec_async.contains_dependency(&d.dep_id) {
            prop_assert_eq!(
                d.worker_reconstruct_count.load(Ordering::SeqCst),
                0,
                "async no-spawn ran from_descriptor for pruned Hosted dep {}",
                d.dep_id
            );
        }
    }
    rt.block_on(async {
        while let Some(te) = exec_async.pick_next(None).await {
            let names_to_check: Vec<String> = match &te.test.dependencies {
                Some(declared) => declared.clone(),
                None => visible_dep_names(&built_async, &te.test.module_path)
                    .into_iter()
                    .collect(),
            };
            for dep_name in &names_to_check {
                let raw = te.deps.get(dep_name).expect("async test missing dep");
                let val = extract_tag(&raw);
                let want = expected_dep(&built_async, &te.test.module_path, dep_name).value_tag;
                assert_eq!(val, want);
            }
        }
    });
    for d in &built_async {
        let count = d.construct_count.load(Ordering::SeqCst);
        prop_assert!(
            count <= 1,
            "async dep {} constructed {} times",
            d.dep_id,
            count
        );
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum ArbCommand {
    RunTest {
        #[arbitrary(with = gens::string().max_len(24))]
        name: String,
        #[arbitrary(with = gens::string().max_len(16))]
        crate_name: String,
        #[arbitrary(with = gens::string().max_len(24))]
        module_path: String,
    },
    ProvideCloneable {
        #[arbitrary(with = gens::string().max_len(24))]
        dep_id: String,
        #[arbitrary(with = gens::bytes().max_len(64))]
        wire_bytes: Vec<u8>,
    },
    ProvideHostedDescriptor {
        #[arbitrary(with = gens::string().max_len(24))]
        dep_id: String,
        #[arbitrary(with = gens::bytes().max_len(64))]
        wire_bytes: Vec<u8>,
    },
    HostedRpcReplyOk {
        request_id: u64,
        #[arbitrary(with = gens::bytes().max_len(64))]
        result_bytes: Vec<u8>,
    },
    HostedRpcReplyErr {
        request_id: u64,
        #[arbitrary(with = gens::string().max_len(32))]
        message: String,
    },
    Shutdown,
}

impl ArbCommand {
    fn into_ipc(self) -> IpcCommand {
        match self {
            ArbCommand::RunTest {
                name,
                crate_name,
                module_path,
            } => IpcCommand::RunTest {
                name,
                crate_name,
                module_path,
            },
            ArbCommand::ProvideCloneable { dep_id, wire_bytes } => {
                IpcCommand::ProvideCloneable { dep_id, wire_bytes }
            }
            ArbCommand::ProvideHostedDescriptor { dep_id, wire_bytes } => {
                IpcCommand::ProvideHostedDescriptor { dep_id, wire_bytes }
            }
            ArbCommand::HostedRpcReplyOk {
                request_id,
                result_bytes,
            } => IpcCommand::HostedRpcReply {
                request_id,
                body: HostedRpcReplyBody::Ok { result_bytes },
            },
            ArbCommand::HostedRpcReplyErr {
                request_id,
                message,
            } => IpcCommand::HostedRpcReply {
                request_id,
                body: HostedRpcReplyBody::Err { message },
            },
            ArbCommand::Shutdown => IpcCommand::Shutdown,
        }
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum ArbFailureKind {
    Returned,
    Panic,
    Harness,
}

impl ArbFailureKind {
    fn into_ipc(self) -> SerializableFailureKind {
        match self {
            ArbFailureKind::Returned => SerializableFailureKind::Returned,
            ArbFailureKind::Panic => SerializableFailureKind::Panic,
            ArbFailureKind::Harness => SerializableFailureKind::Harness,
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbRetry {
    #[arbitrary(with = gens::usize_range(1..=5))]
    attempt: usize,
    #[arbitrary(with = gens::usize_range(1..=5))]
    max_attempts: usize,
    #[arbitrary(with = gens::string().max_len(16))]
    reason: String,
}

#[derive(Clone, Debug, Arbitrary)]
enum ArbResponse {
    Passed {
        #[arbitrary(with = gens::u64_range(0..=1_000_000))]
        exec_us: u64,
        #[arbitrary(with = gens::string().max_len(24))]
        finish_marker: String,
        #[arbitrary(with = gens::vec(ArbRetry::arbitrary(), 0..=3))]
        retries: Vec<ArbRetry>,
        worker_exhausted: bool,
    },
    Failed {
        #[arbitrary(with = gens::u64_range(0..=1_000_000))]
        exec_us: u64,
        #[arbitrary(with = gens::string().max_len(32))]
        cause: String,
        kind: ArbFailureKind,
        #[arbitrary(with = gens::string().max_len(24))]
        finish_marker: String,
        worker_exhausted: bool,
    },
    WithAttempts {
        #[arbitrary(with = gens::u64_range(0..=1_000_000))]
        exec_us: u64,
        #[arbitrary(with = gens::option(gens::string().max_len(12)))]
        attempt_marker: Option<String>,
        #[arbitrary(with = gens::string().max_len(24))]
        finish_marker: String,
        worker_exhausted: bool,
    },
    Ignored {
        #[arbitrary(with = gens::string().max_len(24))]
        finish_marker: String,
    },
    Benchmarked {
        #[arbitrary(with = gens::u64_range(0..=1_000_000))]
        exec_us: u64,
        #[arbitrary(with = gens::usize_range(0..=10_000))]
        mb_s: usize,
        #[arbitrary(with = gens::vec(gens::u32_range(1..=1000), 1..=8))]
        samples: Vec<u32>,
        #[arbitrary(with = gens::string().max_len(24))]
        finish_marker: String,
    },
    CloneableAccepted {
        #[arbitrary(with = gens::string().max_len(24))]
        dep_id: String,
    },
    HostedDescriptorAccepted {
        #[arbitrary(with = gens::string().max_len(24))]
        dep_id: String,
    },
    HostedRpcCall {
        request_id: u64,
        #[arbitrary(with = gens::string().max_len(24))]
        dep_id: String,
        method_idx: u32,
        #[arbitrary(with = gens::bytes().max_len(64))]
        args_bytes: Vec<u8>,
    },
}

impl ArbResponse {
    fn into_ipc(self) -> IpcResponse {
        match self {
            ArbResponse::Passed {
                exec_us,
                finish_marker,
                retries,
                worker_exhausted,
            } => IpcResponse::TestFinished {
                result: SerializableTestResult::Passed {
                    exec_time: Duration::from_micros(exec_us),
                },
                finish_marker,
                retries: retries
                    .into_iter()
                    .map(|r| TestRetry {
                        attempt: r.attempt,
                        max_attempts: r.max_attempts,
                        reason: r.reason,
                    })
                    .collect(),
                worker_exhausted,
            },
            ArbResponse::Failed {
                exec_us,
                cause,
                kind,
                finish_marker,
                worker_exhausted,
            } => IpcResponse::TestFinished {
                result: SerializableTestResult::Failed {
                    exec_time: Duration::from_micros(exec_us),
                    rendered_failure_cause: cause,
                    kind: kind.into_ipc(),
                },
                finish_marker,
                retries: Vec::new(),
                worker_exhausted,
            },
            ArbResponse::WithAttempts {
                exec_us,
                attempt_marker,
                finish_marker,
                worker_exhausted,
            } => IpcResponse::TestFinished {
                result: SerializableTestResult::WithAttempts {
                    result: Box::new(SerializableTestResult::Passed {
                        exec_time: Duration::from_micros(exec_us),
                    }),
                    attempts: vec![SerializableTestAttempt {
                        result: SerializableTestResult::Failed {
                            exec_time: Duration::from_micros(1),
                            rendered_failure_cause: "flaky".to_string(),
                            kind: SerializableFailureKind::Returned,
                        },
                        finish_marker: attempt_marker,
                    }],
                },
                finish_marker,
                retries: Vec::new(),
                worker_exhausted,
            },
            ArbResponse::Ignored { finish_marker } => IpcResponse::TestFinished {
                result: SerializableTestResult::Ignored,
                finish_marker,
                retries: Vec::new(),
                worker_exhausted: false,
            },
            ArbResponse::Benchmarked {
                exec_us,
                mb_s,
                samples,
                finish_marker,
            } => {
                let f64_samples: Vec<f64> = samples.into_iter().map(f64::from).collect();
                IpcResponse::TestFinished {
                    result: SerializableTestResult::Benchmarked {
                        exec_time: Duration::from_micros(exec_us),
                        ns_iter_summ: Summary::new(&f64_samples),
                        mb_s,
                    },
                    finish_marker,
                    retries: Vec::new(),
                    worker_exhausted: false,
                }
            }
            ArbResponse::CloneableAccepted { dep_id } => IpcResponse::CloneableAccepted { dep_id },
            ArbResponse::HostedDescriptorAccepted { dep_id } => {
                IpcResponse::HostedDescriptorAccepted { dep_id }
            }
            ArbResponse::HostedRpcCall {
                request_id,
                dep_id,
                method_idx,
                args_bytes,
            } => IpcResponse::HostedRpcCall {
                request_id,
                dep_id,
                method_idx,
                args_bytes,
            },
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct IpcStreamCase {
    #[arbitrary(with = gens::vec(ArbCommand::arbitrary(), 0..=8))]
    cmds: Vec<ArbCommand>,
    #[arbitrary(with = gens::vec(ArbResponse::arbitrary(), 0..=8))]
    resps: Vec<ArbResponse>,
    #[arbitrary(with = gens::usize_range(0..=32))]
    truncate_offset: usize,
}

/// Property 3: Sync & async IPC framing + `desert_rust` binary codec round-trip across
/// all `IpcCommand` & `IpcResponse` variants and sync/async truncated-frame EOF handling.
#[tear_pbt::test(runs = 200)]
fn ipc_framing_and_codec_roundtrip(cx: &mut PropCx, case: IpcStreamCase) {
    let IpcStreamCase {
        cmds,
        resps,
        truncate_offset,
    } = case;

    cx.collect(if cmds.is_empty() && resps.is_empty() {
        "empty-stream"
    } else {
        "non-empty-stream"
    });

    let ipc_cmds: Vec<IpcCommand> = cmds.into_iter().map(ArbCommand::into_ipc).collect();
    let ipc_resps: Vec<IpcResponse> = resps.into_iter().map(ArbResponse::into_ipc).collect();

    let mut sync_buf = Vec::new();
    let mut expected_debug = Vec::new();
    for cmd in &ipc_cmds {
        expected_debug.push(format!("{cmd:?}"));
        let bytes = serialize_to_byte_vec(cmd).expect("serialize IpcCommand");
        write_frame(&mut sync_buf, &bytes).expect("write_frame");
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let async_buf = rt.block_on(async {
        let mut buf = Vec::new();
        for cmd in &ipc_cmds {
            let bytes = serialize_to_byte_vec(cmd).expect("serialize IpcCommand");
            write_frame_async(&mut buf, &bytes)
                .await
                .expect("write_frame_async");
        }
        buf
    });
    prop_assert_eq!(&async_buf, &sync_buf);

    let mut cursor = Cursor::new(&sync_buf);
    for want in &expected_debug {
        let payload = read_frame(&mut cursor).expect("read_frame");
        let decoded: IpcCommand = deserialize(&payload).expect("deserialize IpcCommand");
        prop_assert_eq!(format!("{decoded:?}"), *want);
    }
    let eof = read_frame(&mut cursor).expect_err("expected EOF");
    prop_assert_eq!(eof.kind(), std::io::ErrorKind::UnexpectedEof);

    let async_decoded = rt.block_on(async {
        let mut slice: &[u8] = &async_buf;
        let mut out = Vec::new();
        for _ in 0..expected_debug.len() {
            let payload = read_frame_async(&mut slice)
                .await
                .expect("read_frame_async");
            let decoded: IpcCommand = deserialize(&payload).expect("deserialize IpcCommand");
            out.push(format!("{decoded:?}"));
        }
        let eof = read_frame_async(&mut slice)
            .await
            .expect_err("expected async EOF");
        assert_eq!(eof.kind(), std::io::ErrorKind::UnexpectedEof);
        out
    });
    prop_assert_eq!(async_decoded, expected_debug);

    // Round-trip responses on BOTH sync and async framing.
    let mut resp_sync_buf = Vec::new();
    let mut resp_debug = Vec::new();
    for resp in &ipc_resps {
        resp_debug.push(format!("{resp:?}"));
        let bytes = serialize_to_byte_vec(resp).expect("serialize IpcResponse");
        write_frame(&mut resp_sync_buf, &bytes).expect("write_frame resp");
    }
    let resp_async_buf = rt.block_on(async {
        let mut buf = Vec::new();
        for resp in &ipc_resps {
            let bytes = serialize_to_byte_vec(resp).expect("serialize IpcResponse");
            write_frame_async(&mut buf, &bytes)
                .await
                .expect("write_frame_async resp");
        }
        buf
    });
    prop_assert_eq!(&resp_async_buf, &resp_sync_buf);

    let mut rcursor = Cursor::new(&resp_sync_buf);
    for want in &resp_debug {
        let payload = read_frame(&mut rcursor).expect("read_frame resp");
        let decoded: IpcResponse = deserialize(&payload).expect("deserialize IpcResponse");
        prop_assert_eq!(format!("{decoded:?}"), *want);
    }
    let async_resp_decoded = rt.block_on(async {
        let mut slice: &[u8] = &resp_async_buf;
        let mut out = Vec::new();
        for _ in 0..resp_debug.len() {
            let payload = read_frame_async(&mut slice)
                .await
                .expect("read_frame_async resp");
            let decoded: IpcResponse = deserialize(&payload).expect("deserialize IpcResponse");
            out.push(format!("{decoded:?}"));
        }
        out
    });
    prop_assert_eq!(async_resp_decoded, resp_debug);

    // Truncating any single frame mid-stream must yield UnexpectedEof on BOTH sync and async.
    if let Some(first) = ipc_cmds.first() {
        let mut single = Vec::new();
        let bytes = serialize_to_byte_vec(first).unwrap();
        write_frame(&mut single, &bytes).unwrap();
        if single.len() > 1 {
            let cut = truncate_offset % single.len();
            let truncated = &single[..cut];
            let err = read_frame(&mut Cursor::new(truncated)).expect_err("truncated frame");
            prop_assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

            let async_err = rt.block_on(async {
                let mut slice: &[u8] = truncated;
                read_frame_async(&mut slice)
                    .await
                    .expect_err("async truncated frame")
            });
            prop_assert_eq!(async_err.kind(), std::io::ErrorKind::UnexpectedEof);
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbRecord {
    #[arbitrary(with = gens::u64_range(0..=20))]
    elapsed_ms: u64,
    #[arbitrary(with = gens::string().max_len(12))]
    line: String,
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbWindow {
    /// Deliberately allows out-of-bounds indices (tests has 0..=4 entries).
    #[arbitrary(with = gens::usize_range(0..=5))]
    test_idx: usize,
    #[arbitrary(with = gens::u64_range(0..=20))]
    start_ms: u64,
    #[arbitrary(with = gens::u64_range(0..=20))]
    end_ms: u64,
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbPreexisting {
    #[arbitrary(with = gens::u64_range(0..=20))]
    ms: u64,
    is_stderr: bool,
}

#[derive(Clone, Debug, Arbitrary)]
struct HostAttributionCase {
    #[arbitrary(with = gens::usize_range(0..=4))]
    num_tests: usize,
    #[arbitrary(with = gens::vec(ArbRecord::arbitrary(), 0..=10))]
    records: Vec<ArbRecord>,
    #[arbitrary(with = gens::vec(ArbWindow::arbitrary(), 0..=8))]
    windows: Vec<ArbWindow>,
    #[arbitrary(with = gens::vec(ArbPreexisting::arbitrary(), 0..=6))]
    preexisting: Vec<ArbPreexisting>,
}

fn result_captured(res: &TestResult) -> &Vec<CapturedOutput> {
    match res {
        TestResult::Passed { captured, .. }
        | TestResult::Failed { captured, .. }
        | TestResult::Ignored { captured, .. }
        | TestResult::Benchmarked { captured, .. } => captured,
    }
}

/// Property 4: `host_capture::attribute_records_to_tests` half-open `[start, end)`
/// attribution across Passed/Failed/Ignored results and Stdout/Stderr pre-existing captures.
#[tear_pbt::test(runs = 200)]
fn host_capture_window_attribution_contract(cx: &mut PropCx, case: HostAttributionCase) {
    let HostAttributionCase {
        num_tests,
        records,
        windows,
        preexisting,
    } = case;

    let epoch_wall = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    let host_records: Vec<HostLogRecord> = records
        .iter()
        .map(|r| HostLogRecord {
            elapsed: Duration::from_millis(r.elapsed_ms),
            stream_tag: 0,
            line: r.line.clone(),
        })
        .collect();

    let host_windows: Vec<(usize, HostWindow)> = windows
        .iter()
        .map(|w| {
            (
                w.test_idx,
                HostWindow {
                    start: Duration::from_millis(w.start_ms),
                    end: Duration::from_millis(w.end_ms),
                },
            )
        })
        .collect();

    if windows.iter().any(|w| w.start_ms == w.end_ms) {
        cx.collect("empty-window");
    } else if windows.iter().any(|w| w.start_ms > w.end_ms) {
        cx.collect("inverted-window");
    } else {
        cx.collect("normal-windows");
    }

    let mut results: Vec<(RegisteredTest, TestResult)> = (0..num_tests)
        .map(|i| {
            let test = RegisteredTest {
                name: format!("t{i}"),
                crate_name: "tcrate".to_string(),
                module_path: String::new(),
                run: TestFunction::Sync(Arc::new(|_| Box::new(()))),
                props: TestProperties::default(),
                dependencies: Some(Vec::new()),
            };
            let mut captured = Vec::new();
            for (k, pre) in preexisting.iter().enumerate() {
                if k % num_tests.max(1) == i {
                    let ts = epoch_wall + Duration::from_millis(pre.ms);
                    if pre.is_stderr {
                        captured.push(CapturedOutput::Stderr {
                            timestamp: ts,
                            line: format!("stderr-{k}"),
                        });
                    } else {
                        captured.push(CapturedOutput::Stdout {
                            timestamp: ts,
                            line: format!("stdout-{k}"),
                        });
                    }
                }
            }
            captured.sort();
            // Mix Passed, Failed, and Ignored variants across tests.
            let res = match i % 3 {
                0 => TestResult::Passed {
                    captured,
                    exec_time: Duration::from_millis(1),
                    attempts: Vec::new(),
                },
                1 => TestResult::Failed {
                    cause: FailureCause::ReturnedMessage("boom".to_string()),
                    captured,
                    exec_time: Duration::from_millis(2),
                    attempts: Vec::new(),
                },
                _ => TestResult::Ignored {
                    captured,
                    attempts: Vec::new(),
                },
            };
            (test, res)
        })
        .collect();

    let before_non_host: Vec<Vec<CapturedOutput>> = results
        .iter()
        .map(|(_, r)| result_captured(r).clone())
        .collect();

    attribute_records_to_tests(epoch_wall, &host_records, &host_windows, &mut results);

    for (test_idx, (_, res)) in results.iter().enumerate() {
        let captured = result_captured(res);

        // 1. Output remains sorted in non-decreasing timestamp order.
        for pair in captured.windows(2) {
            prop_assert!(
                pair[0].timestamp() <= pair[1].timestamp(),
                "captured output out of timestamp order for test {test_idx}"
            );
        }

        // 2. All pre-existing stdout & stderr entries are preserved verbatim.
        let got_non_host: Vec<CapturedOutput> = captured
            .iter()
            .filter(|c| !matches!(c, CapturedOutput::Host { .. }))
            .cloned()
            .collect();
        prop_assert_eq!(got_non_host, before_non_host[test_idx].clone());

        // 3. Exact multiset of attributed Host lines matches half-open [start, end).
        let mut expected_host: Vec<(SystemTime, String)> = Vec::new();
        for &(w_idx, win) in &host_windows {
            if w_idx != test_idx {
                continue;
            }
            for rec in &host_records {
                if rec.elapsed >= win.start && rec.elapsed < win.end {
                    expected_host.push((epoch_wall + rec.elapsed, rec.line.clone()));
                }
            }
        }
        expected_host.sort();

        let mut got_host: Vec<(SystemTime, String)> = captured
            .iter()
            .filter_map(|c| match c {
                CapturedOutput::Host { timestamp, line } => Some((*timestamp, line.clone())),
                _ => None,
            })
            .collect();
        got_host.sort();

        prop_assert_eq!(got_host, expected_host);
    }
}

/// Property 5: `TestSuiteExecution::discovery_document` matches exact planned selection,
/// exact retained dep set & shadowed `inputs`, scope/labels/tags/ignored metadata, and
/// never invokes any dependency constructor.
#[tear_pbt::test(runs = 200)]
fn discovery_document_matches_planned_selection(cx: &mut PropCx, spec: SuiteSpec) {
    let (built_deps, tests, props, args) = build_suite(&spec, true, false, true);
    let reg_deps: Vec<RegisteredDependency> = built_deps.iter().map(|d| d.reg.clone()).collect();
    let (exec, filtered) = TestSuiteExecution::construct(&args, &reg_deps, &tests, &props);

    let doc = exec
        .discovery_document(&args, "sync", !filtered.is_empty())
        .expect("discovery_document must succeed on valid acyclic suite");

    // Discovery must NEVER invoke any dependency constructor!
    for d in &built_deps {
        prop_assert_eq!(
            d.construct_count.load(Ordering::SeqCst),
            0,
            "discovery invoked constructor for {}",
            d.dep_id
        );
    }

    prop_assert_eq!(doc["format"].as_str(), Some("test-r-discovery"));
    prop_assert_eq!(doc["version"].as_u64(), Some(1));

    let cases = doc["cases"].as_array().expect("cases must be array");
    let retained = doc["retained"].as_array().expect("retained must be array");

    if filtered.is_empty() {
        cx.collect("empty-selection");
        prop_assert!(cases.is_empty());
        prop_assert!(retained.is_empty());
        return;
    }
    cx.collect("non-empty-selection");

    // Cases match filtered tests 1-to-1 and are sorted by name.
    let case_names: Vec<String> = cases
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    let mut want_names: Vec<String> = filtered.iter().map(|t| t.filterable_name()).collect();
    want_names.sort();
    prop_assert_eq!(&case_names, &want_names);

    let mut retained_by_id: BTreeMap<usize, (String, String)> = BTreeMap::new();
    let mut retained_ids_by_mod_name: BTreeMap<(String, String), usize> = BTreeMap::new();
    for dep in retained {
        let id = dep["id"].as_u64().unwrap() as usize;
        let module = dep["module"].as_str().unwrap().to_string();
        let name = dep["name"].as_str().unwrap().to_string();
        prop_assert!(
            retained_by_id
                .insert(id, (module.clone(), name.clone()))
                .is_none(),
            "duplicate retained dep id {id}"
        );
        retained_ids_by_mod_name.insert((module, name), id);
    }

    // Verify exact shadowed `inputs`, `scope`, and `labels` on every retained dep.
    let built_by_mod_name: HashMap<(String, String), &BuiltDep> = built_deps
        .iter()
        .map(|d| ((d.module_path.clone(), d.name.clone()), d))
        .collect();
    for dep in retained {
        let module = dep["module"].as_str().unwrap().to_string();
        let name = dep["name"].as_str().unwrap().to_string();
        let src = built_by_mod_name[&(module.clone(), name.clone())];

        prop_assert_eq!(dep["scope"].as_str(), Some(src.scope.discovery_name()));

        let got_inputs: BTreeSet<usize> = dep["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as usize)
            .collect();
        let want_inputs: BTreeSet<usize> = src
            .reg
            .dependencies
            .iter()
            .map(|inp_name| {
                let target = expected_dep(&built_deps, &src.module_path, inp_name);
                retained_ids_by_mod_name[&(target.module_path.clone(), target.name.clone())]
            })
            .collect();
        prop_assert_eq!(
            got_inputs,
            want_inputs,
            "retained dep {} inputs mismatch",
            src.dep_id
        );

        let labels_obj = dep["labels"].as_object().unwrap();
        prop_assert_eq!(labels_obj.len(), src.reg.labels.len());
        for (k, v) in &src.reg.labels {
            prop_assert_eq!(
                labels_obj.get(k).and_then(|val| val.as_str()),
                Some(v.as_str())
            );
        }
    }

    // When all selected tests have known deps (`Some`), verify `retained` has NO extraneous
    // unreferenced dependencies (exact reachable closure from selected tests).
    if filtered.iter().all(|t| t.dependencies.is_some()) {
        let mut expected_retained: BTreeSet<(String, String)> = BTreeSet::new();
        let mut queue: VecDeque<(String, String)> = VecDeque::new();
        for t in &filtered {
            for dep_name in t.dependencies.as_ref().unwrap() {
                let target = expected_dep(&built_deps, &t.module_path, dep_name);
                let key = (target.module_path.clone(), target.name.clone());
                if expected_retained.insert(key.clone()) {
                    queue.push_back(key);
                }
            }
        }
        while let Some((m, n)) = queue.pop_front() {
            let src = built_by_mod_name[&(m, n)];
            for inp_name in &src.reg.dependencies {
                let target = expected_dep(&built_deps, &src.module_path, inp_name);
                let key = (target.module_path.clone(), target.name.clone());
                if expected_retained.insert(key.clone()) {
                    queue.push_back(key);
                }
            }
        }
        let got_retained: BTreeSet<(String, String)> =
            retained_ids_by_mod_name.keys().cloned().collect();
        prop_assert_eq!(
            got_retained,
            expected_retained,
            "retained deps did not match exact reachable closure"
        );
    }

    // Verify per-case metadata (`direct`, `ignored`, `tags`).
    let test_by_name: HashMap<String, &RegisteredTest> =
        filtered.iter().map(|t| (t.filterable_name(), t)).collect();
    for case in cases {
        let cname = case["name"].as_str().unwrap();
        let reg_test = test_by_name[cname];
        prop_assert_eq!(case["ignored"].as_bool(), Some(reg_test.props.is_ignored));
        let mut want_tags = reg_test.props.tags.clone();
        want_tags.sort();
        want_tags.dedup();
        let got_tags: Vec<String> = case["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        prop_assert_eq!(got_tags, want_tags);

        match &reg_test.dependencies {
            None => prop_assert!(case["direct"].is_null()),
            Some(declared) => {
                let direct_ids: BTreeSet<usize> = case["direct"]
                    .as_array()
                    .expect("direct must be array when test deps are known")
                    .iter()
                    .map(|v| v.as_u64().unwrap() as usize)
                    .collect();
                let want_direct: BTreeSet<usize> = declared
                    .iter()
                    .map(|dep_name| {
                        let target = expected_dep(&built_deps, &reg_test.module_path, dep_name);
                        retained_ids_by_mod_name[&(target.module_path.clone(), target.name.clone())]
                    })
                    .collect();
                prop_assert_eq!(direct_ids, want_direct);
            }
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
struct ArbAttemptSpec {
    has_marker: bool,
    #[arbitrary(with = gens::vec(gens::string_of(gens::char_range('a'..='f'), 0..=6), 0..=4))]
    stdout_lines: Vec<String>,
    #[arbitrary(with = gens::vec(gens::string_of(gens::char_range('a'..='f'), 0..=6), 0..=4))]
    stderr_lines: Vec<String>,
    /// If true, concatenate the marker onto the end of the last line (partial line flush).
    partial_stdout_marker: bool,
    partial_stderr_marker: bool,
    /// If true, include a line containing the marker in the *middle* (must not be stripped).
    mid_line_marker_stdout: bool,
}

#[derive(Clone, Debug, Arbitrary)]
struct WithAttemptsCase {
    #[arbitrary(with = gens::vec(ArbAttemptSpec::arbitrary(), 1..=4))]
    attempts: Vec<ArbAttemptSpec>,
    #[arbitrary(with = gens::vec(gens::string_of(gens::char_range('a'..='f'), 0..=6), 0..=3))]
    trailing_stdout: Vec<String>,
    #[arbitrary(with = gens::vec(gens::string_of(gens::char_range('a'..='f'), 0..=6), 0..=3))]
    trailing_stderr: Vec<String>,
}

/// Property 6: `SerializableTestResult::WithAttempts::into_test_result` splits per-attempt
/// output cleanly on unique finish markers, strips marker suffixes without losing partial
/// lines or mangling mid-line occurrences, preserves exact line ordering per attempt AND
/// in the merged result, and keeps merged output sorted by timestamp.
#[tear_pbt::test(runs = 200)]
fn ipc_with_attempts_output_splitting_contract(cx: &mut PropCx, case: WithAttemptsCase) {
    let base_ts = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut tick = 0u64;
    let mut next_ts = || {
        tick += 1;
        base_ts + Duration::from_millis(tick)
    };

    let mut stdout_stream: Vec<CapturedOutput> = Vec::new();
    let mut stderr_stream: Vec<CapturedOutput> = Vec::new();
    let mut expected_per_attempt_out: Vec<Vec<String>> = Vec::new();
    let mut expected_per_attempt_err: Vec<Vec<String>> = Vec::new();
    let mut expected_merged_out: Vec<String> = Vec::new();
    let mut expected_merged_err: Vec<String> = Vec::new();
    let mut pending_unmarked_out: Vec<String> = Vec::new();
    let mut pending_unmarked_err: Vec<String> = Vec::new();
    let mut ser_attempts: Vec<SerializableTestAttempt> = Vec::new();

    for (idx, a) in case.attempts.iter().enumerate() {
        let marker = a.has_marker.then(|| format!("__MARKER_{idx}__"));
        let mut att_out = Vec::new();
        let mut att_err = Vec::new();

        if let Some(ref m) = marker {
            // Any lines emitted during preceding markerless attempts remain in the stream
            // and are consumed by this marked attempt's `take_attempt_output`.
            att_out.append(&mut pending_unmarked_out);
            att_err.append(&mut pending_unmarked_err);

            if a.mid_line_marker_stdout {
                let mid = format!("pre{m}post");
                stdout_stream.push(CapturedOutput::Stdout {
                    timestamp: next_ts(),
                    line: mid.clone(),
                });
                att_out.push(mid.clone());
                expected_merged_out.push(mid);
            }

            for (li, line) in a.stdout_lines.iter().enumerate() {
                let is_last = li + 1 == a.stdout_lines.len();
                if is_last && a.partial_stdout_marker {
                    stdout_stream.push(CapturedOutput::Stdout {
                        timestamp: next_ts(),
                        line: format!("{line}{m}"),
                    });
                    if !line.is_empty() {
                        att_out.push(line.clone());
                        expected_merged_out.push(line.clone());
                    }
                } else {
                    stdout_stream.push(CapturedOutput::Stdout {
                        timestamp: next_ts(),
                        line: line.clone(),
                    });
                    att_out.push(line.clone());
                    expected_merged_out.push(line.clone());
                }
            }
            if !(a.partial_stdout_marker && !a.stdout_lines.is_empty()) {
                stdout_stream.push(CapturedOutput::Stdout {
                    timestamp: next_ts(),
                    line: m.clone(),
                });
            }

            for (li, line) in a.stderr_lines.iter().enumerate() {
                let is_last = li + 1 == a.stderr_lines.len();
                if is_last && a.partial_stderr_marker {
                    stderr_stream.push(CapturedOutput::Stderr {
                        timestamp: next_ts(),
                        line: format!("{line}{m}"),
                    });
                    if !line.is_empty() {
                        att_err.push(line.clone());
                        expected_merged_err.push(line.clone());
                    }
                } else {
                    stderr_stream.push(CapturedOutput::Stderr {
                        timestamp: next_ts(),
                        line: line.clone(),
                    });
                    att_err.push(line.clone());
                    expected_merged_err.push(line.clone());
                }
            }
            if !(a.partial_stderr_marker && !a.stderr_lines.is_empty()) {
                stderr_stream.push(CapturedOutput::Stderr {
                    timestamp: next_ts(),
                    line: m.clone(),
                });
            }
        } else {
            // Markerless attempt consumes nothing itself (`finish_marker: None` yields empty);
            // its emitted lines stay in the stream for the next marked attempt or trailing output.
            for line in &a.stdout_lines {
                stdout_stream.push(CapturedOutput::Stdout {
                    timestamp: next_ts(),
                    line: line.clone(),
                });
                pending_unmarked_out.push(line.clone());
                expected_merged_out.push(line.clone());
            }
            for line in &a.stderr_lines {
                stderr_stream.push(CapturedOutput::Stderr {
                    timestamp: next_ts(),
                    line: line.clone(),
                });
                pending_unmarked_err.push(line.clone());
                expected_merged_err.push(line.clone());
            }
        }

        expected_per_attempt_out.push(att_out);
        expected_per_attempt_err.push(att_err);
        ser_attempts.push(SerializableTestAttempt {
            result: SerializableTestResult::Passed {
                exec_time: Duration::from_millis(1),
            },
            finish_marker: marker,
        });
    }

    for line in &case.trailing_stdout {
        stdout_stream.push(CapturedOutput::Stdout {
            timestamp: next_ts(),
            line: line.clone(),
        });
        expected_merged_out.push(line.clone());
    }
    for line in &case.trailing_stderr {
        stderr_stream.push(CapturedOutput::Stderr {
            timestamp: next_ts(),
            line: line.clone(),
        });
        expected_merged_err.push(line.clone());
    }

    let any_marker = ser_attempts.iter().any(|a| a.finish_marker.is_some());
    cx.collect(if any_marker {
        "with-markers"
    } else {
        "no-markers"
    });

    let wrapped = SerializableTestResult::WithAttempts {
        result: Box::new(SerializableTestResult::Passed {
            exec_time: Duration::from_millis(5),
        }),
        attempts: ser_attempts,
    };

    let result = wrapped.into_test_result(stdout_stream, stderr_stream);
    let (captured, attempts) = match result {
        TestResult::Passed {
            captured, attempts, ..
        } => (captured, attempts),
        _ => panic!("expected Passed result"),
    };

    // 1. Exact attempt count and exact ordered per-attempt stdout & stderr attribution.
    prop_assert_eq!(attempts.len(), case.attempts.len());
    for (i, att) in attempts.iter().enumerate() {
        let att_cap = result_captured(&att.result);
        for pair in att_cap.windows(2) {
            prop_assert!(pair[0].timestamp() <= pair[1].timestamp());
        }
        let got_att_out: Vec<String> = att_cap
            .iter()
            .filter_map(|c| match c {
                CapturedOutput::Stdout { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect();
        let got_att_err: Vec<String> = att_cap
            .iter()
            .filter_map(|c| match c {
                CapturedOutput::Stderr { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect();
        prop_assert_eq!(
            got_att_out,
            expected_per_attempt_out[i].clone(),
            "attempt {i} stdout mismatch"
        );
        prop_assert_eq!(
            got_att_err,
            expected_per_attempt_err[i].clone(),
            "attempt {i} stderr mismatch"
        );
    }

    // 2. Merged captured output is sorted by timestamp and preserves exact stream order.
    for pair in captured.windows(2) {
        prop_assert!(pair[0].timestamp() <= pair[1].timestamp());
    }
    let got_merged_out: Vec<String> = captured
        .iter()
        .filter_map(|c| match c {
            CapturedOutput::Stdout { line, .. } => Some(line.clone()),
            _ => None,
        })
        .collect();
    let got_merged_err: Vec<String> = captured
        .iter()
        .filter_map(|c| match c {
            CapturedOutput::Stderr { line, .. } => Some(line.clone()),
            _ => None,
        })
        .collect();
    prop_assert_eq!(got_merged_out, expected_merged_out);
    prop_assert_eq!(got_merged_err, expected_merged_err);
}

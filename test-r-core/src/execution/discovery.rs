//! `--discover-to`: writes the dependency graph the planner retains for a
//! selection as `test-r-discovery` JSON, without constructing dependencies
//! or running tests.

use super::TestSuiteExecution;
use crate::args::Arguments;
use crate::internal::{
    DepScope, RegisteredDependency, RegisteredTest, REGISTERED_DEPENDENCY_CONSTRUCTORS,
    REGISTERED_TESTS, REGISTERED_TESTSUITE_PROPS,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::ExitCode;

const FORMAT: &str = "test-r-discovery";
const VERSION: u64 = 1;

/// Rejects destinations that discovery cannot publish to, before any test
/// generator runs.
pub(crate) fn check_destination(destination: &Path) -> Result<(), String> {
    if !destination.is_absolute() {
        return Err(format!(
            "--discover-to needs an absolute path, got `{}`",
            destination.display()
        ));
    }
    if destination.file_name().is_none() {
        return Err(format!(
            "--discover-to needs a file path, got `{}`",
            destination.display()
        ));
    }
    if destination.symlink_metadata().is_ok() {
        return Err(already_exists(destination));
    }
    match destination.parent() {
        Some(parent) if parent.is_dir() => Ok(()),
        _ => Err(format!(
            "the parent directory of `{}` does not exist",
            destination.display()
        )),
    }
}

/// Plans the registered tests plus `generated` exactly as a run would, then
/// publishes the report to `destination`. Returns the process exit code.
pub(crate) fn discover(
    destination: &Path,
    runtime: &str,
    args: &Arguments,
    generated: Vec<RegisteredTest>,
) -> ExitCode {
    let registered_tests = REGISTERED_TESTS.lock().unwrap();
    let dependencies = REGISTERED_DEPENDENCY_CONSTRUCTORS.lock().unwrap();
    let props = REGISTERED_TESTSUITE_PROPS.lock().unwrap();
    let all_tests: Vec<RegisteredTest> =
        registered_tests.iter().cloned().chain(generated).collect();

    let (execution, selected) =
        TestSuiteExecution::construct(args, &dependencies, &all_tests, &props);
    let result = execution
        .discovery_document(args, runtime, !selected.is_empty())
        .and_then(|document| {
            let mut bytes = serde_json::to_vec_pretty(&document)
                .map_err(|error| format!("cannot serialize the discovery report: {error}"))?;
            bytes.push(b'\n');
            publish(destination, &bytes)
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&message),
    }
}

pub(crate) fn fail(message: &str) -> ExitCode {
    let _ = writeln!(
        crate::host_capture::TerminalStderr,
        "error: test-r discovery failed: {message}"
    );
    ExitCode::FAILURE
}

fn already_exists(destination: &Path) -> String {
    format!(
        "`{}` already exists; use a new path for each discovery",
        destination.display()
    )
}

/// Writes a temporary sibling and links it into place only when complete, so
/// the destination never holds a partial report and is never overwritten.
fn publish(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("`{}` has no parent directory", destination.display()))?;
    // A fixed-length name, so a long destination name cannot overflow it.
    let temporary = parent.join(format!(".test-r-discovery-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match std::fs::hard_link(&temporary, destination) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
            // File systems without hard links: rename is still atomic, but
            // only an existence check guards against replacing a file.
            Err(_) if destination.symlink_metadata().is_ok() => {
                Err(std::io::Error::from(ErrorKind::AlreadyExists))
            }
            Err(_) => std::fs::rename(&temporary, destination),
        }
    })();
    let _ = std::fs::remove_file(&temporary);
    result.map_err(|error| {
        if error.kind() == ErrorKind::AlreadyExists {
            already_exists(destination)
        } else {
            format!("cannot write `{}`: {error}", destination.display())
        }
    })
}

fn scope_name(scope: DepScope) -> &'static str {
    match scope {
        DepScope::Shared => "shared",
        DepScope::PerWorker => "per_worker",
        DepScope::Cloneable => "cloneable",
        DepScope::Hosted => "hosted",
        DepScope::HostedRpc => "hosted_rpc",
    }
}

/// The nearest definition of `name` visible from the last node of `chain`,
/// which is how the runner resolves dependency names at that node.
fn resolve<'a>(chain: &[&'a TestSuiteExecution], name: &str) -> Option<&'a RegisteredDependency> {
    chain
        .iter()
        .rev()
        .find_map(|node| node.dependencies.iter().find(|dep| dep.name == name))
}

struct Projection {
    ids: HashMap<String, usize>,
    retained: Vec<Option<Value>>,
    cases: Vec<(String, Value)>,
}

impl TestSuiteExecution {
    /// Projects this planned tree into a `test-r-discovery` document. Test
    /// inputs resolve at the test's node and constructor inputs and
    /// companions at the constructor's node, using the nearest visible
    /// definition.
    pub fn discovery_document(
        &self,
        args: &Arguments,
        runtime: &str,
        has_selected_tests: bool,
    ) -> Result<Value, String> {
        // With nothing selected the runner never materializes a node, so
        // nothing is retained even if the root still lists dependencies.
        let (cases, retained) = if has_selected_tests {
            self.project_selection()?
        } else {
            (Vec::new(), Vec::new())
        };

        let executable = std::env::current_exe()
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let kind = if args.bench {
            "bench"
        } else if args.test {
            "test"
        } else {
            "all"
        };
        Ok(json!({
            "format": FORMAT,
            "version": VERSION,
            "harness": {
                "framework": "test-r",
                "core_version": env!("CARGO_PKG_VERSION"),
                "runtime": runtime,
                "executable": executable,
            },
            "selection": {
                "filters": args.filter,
                "skip": args.skip,
                "exact": args.exact,
                "kind": kind,
                "include_ignored": args.include_ignored,
                "exclude_should_panic": args.exclude_should_panic,
            },
            "cases": cases,
            "retained": retained,
        }))
    }

    /// Returns the sorted cases and retained dependencies of a non-empty
    /// selection.
    fn project_selection(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        let mut definitions = Vec::new();
        self.collect_dependencies(&mut definitions);
        definitions.sort_by(|a, b| {
            (&a.crate_name, &a.module_path, &a.name).cmp(&(&b.crate_name, &b.module_path, &b.name))
        });
        let mut ids = HashMap::new();
        for (id, dep) in definitions.iter().enumerate() {
            if ids.insert(dep.qualified_id(), id).is_some() {
                return Err(format!(
                    "dependency `{}` is registered more than once",
                    dep.qualified_id()
                ));
            }
        }

        let mut projection = Projection {
            ids,
            retained: vec![None; definitions.len()],
            cases: Vec::new(),
        };
        self.project(&mut Vec::new(), &mut projection)?;

        projection.cases.sort_by(|a, b| a.0.cmp(&b.0));
        for pair in projection.cases.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(format!(
                    "more than one selected test is named `{}`",
                    pair[0].0
                ));
            }
        }
        Ok((
            projection.cases.into_iter().map(|(_, case)| case).collect(),
            projection.retained.into_iter().flatten().collect(),
        ))
    }

    fn collect_dependencies<'a>(&'a self, out: &mut Vec<&'a RegisteredDependency>) {
        out.extend(self.dependencies.iter());
        for inner in &self.inner {
            inner.collect_dependencies(out);
        }
    }

    fn project<'a>(
        &'a self,
        chain: &mut Vec<&'a TestSuiteExecution>,
        projection: &mut Projection,
    ) -> Result<(), String> {
        chain.push(self);
        let node = if self.crate_and_module.is_empty() {
            "the crate root"
        } else {
            &self.crate_and_module
        };
        let resolve_ids = |names: &[String], owner: &str| -> Result<Vec<usize>, String> {
            let mut ids = BTreeSet::new();
            for name in names {
                let dep = resolve(chain, name).ok_or_else(|| {
                    format!(
                        "{owner} requires dependency `{name}`, but no dependency the planner \
                         retains is visible from `{node}`"
                    )
                })?;
                ids.insert(projection.ids[&dep.qualified_id()]);
            }
            Ok(ids.into_iter().collect())
        };

        for dep in &self.dependencies {
            let owner = format!("dependency `{}`", dep.qualified_id());
            let id = projection.ids[&dep.qualified_id()];
            let inputs = resolve_ids(&dep.dependencies, &owner)?;
            let companions = resolve_ids(&dep.companions, &owner)?;
            if inputs.contains(&id) || companions.contains(&id) {
                return Err(format!("{owner} refers to itself"));
            }
            let mut sorted_labels: Vec<&(String, String)> = dep.labels.iter().collect();
            sorted_labels.sort();
            let mut labels = Map::new();
            for (key, value) in sorted_labels {
                if labels.insert(key.clone(), json!(value)).is_some() {
                    return Err(format!("{owner} has more than one label `{key}`"));
                }
            }
            projection.retained[id] = Some(json!({
                "id": id,
                "crate": dep.crate_name,
                "module": dep.module_path,
                "name": dep.name,
                "scope": scope_name(dep.scope),
                "inputs": inputs,
                "companions": companions,
                "labels": labels,
            }));
        }

        for test in &self.tests {
            let name = test.filterable_name();
            let direct = match &test.dependencies {
                // Unknown: the planner kept every dependency on this path.
                None => Value::Null,
                Some(names) => json!(resolve_ids(names, &format!("test `{name}`"))?),
            };
            let mut tags = test.props.tags.clone();
            tags.sort();
            tags.dedup();
            projection.cases.push((
                name.clone(),
                json!({
                    "name": name,
                    "kind": if test.run.is_bench() { "bench" } else { "test" },
                    "tags": tags,
                    "ignored": test.props.is_ignored,
                    "direct": direct,
                }),
            ));
        }

        for inner in &self.inner {
            inner.project(chain, projection)?;
        }
        chain.pop();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::{DependencyConstructor, TestFunction, TestProperties};
    use std::sync::Arc;

    fn dep(name: &str, module: &str, inputs: &[&str]) -> RegisteredDependency {
        RegisteredDependency::new_shared(
            name.to_string(),
            "tcrate".to_string(),
            module.to_string(),
            DependencyConstructor::Sync(Arc::new(|_| panic!("discovery must not construct"))),
            inputs.iter().map(|input| input.to_string()).collect(),
        )
    }

    fn test(name: &str, module: &str, deps: &[&str]) -> RegisteredTest {
        RegisteredTest {
            name: name.to_string(),
            crate_name: "tcrate".to_string(),
            module_path: module.to_string(),
            run: TestFunction::Sync(Arc::new(|_| panic!("discovery must not run tests"))),
            props: TestProperties::default(),
            dependencies: Some(deps.iter().map(|dep| dep.to_string()).collect()),
        }
    }

    fn project(deps: &[RegisteredDependency], tests: &[RegisteredTest]) -> Result<Value, String> {
        let args = Arguments::default();
        let (execution, selected) = TestSuiteExecution::construct(&args, deps, tests, &[]);
        execution.discovery_document(&args, "sync", !selected.is_empty())
    }

    #[test]
    fn rejects_inconsistent_registrations_with_context() {
        let error = project(&[], &[test("t", "m", &["missing"])]).unwrap_err();
        assert!(
            error.contains("test `m::t` requires dependency `missing`"),
            "{error}"
        );

        // Only a sibling module defines `b`, so it is not visible from `x`.
        let error = project(
            &[dep("a", "x", &["b"]), dep("b", "y", &[])],
            &[test("t", "x", &["a"])],
        )
        .unwrap_err();
        assert!(
            error.contains("dependency `tcrate::x::a` requires dependency `b`"),
            "{error}"
        );

        let error = project(
            &[dep("a", "", &[]), dep("a", "", &[])],
            &[test("t", "", &["a"])],
        )
        .unwrap_err();
        assert!(
            error.contains("`tcrate::a` is registered more than once"),
            "{error}"
        );

        let mut labelled = dep("a", "", &[]);
        labelled.labels = vec![("k".into(), "1".into()), ("k".into(), "2".into())];
        let error = project(&[labelled], &[test("t", "", &["a"])]).unwrap_err();
        assert!(error.contains("more than one label `k`"), "{error}");
    }
}

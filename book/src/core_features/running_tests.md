# Running tests

`test-r` replicates the command line interface of the built-in test harness, so every integration (scripts, IDE support, etc) should work just like without using `test-r`.
This includes some of the unstable flags too, `test-r` let's use them without the need to enable the unstable features in the compiler. 

## Cargo test parameters vs test-r parameters
The `cargo test` command takes some of its own options, a test name, and a list of arguments passed to the test harness itself:```

```
Usage: cargo test [OPTIONS] [TESTNAME] [-- [ARGS]...]
```

The paramters passed in `OPTIONS` select which test targets to build and run. See [the official documentation](https://doc.rust-lang.org/cargo/commands/cargo-test.html) for more details.

`TESTNAME` is an optional parameter which selects which tests to run in each selected test target. How exactly it is interpreted depends on other options passed in the `ARGS` part.

## Choose what to run

### Matching on test names
```sh
cargo test hello
```

executes all tests that have the `hello` substring in their **fully qualified name** (module path + function name).

Multiple filter strings can be passed after `--`, which will run all tests matching **any** of the filters:

```sh
cargo test -- hello world
```

This runs all tests whose name contains `hello` **or** `world`.

```sh
cargo test hello -- --exact
```

will only run the test that has the exact **fully qualified name** `hello`, which in this case means a function named `hello` in the root module.

There is a special syntax to match on **tags**, [see the tags chapter](/advanced_features/tags.md) for more details.

### Ignored tests

Tests marked with the `#[ignore]` attribute are not run by default. To run them, use the `--include-ignored` flag.
It is also possible to run **only the ignored tests** with the `--ignored` flag.

### Tests expecting panic

Tests using the `#[should_panic]` attribute are run by default, but can be skipped with the `--exclude-should-panic` flag.

### Tests vs benchmarks

The framework supports not only tests (defined with `#[test]`), but also benchmarks (defined with `#[bench]`). By default, the test runner executes both. It is possible to only run tests or benches with the `--test` and `--bench` flags.

### Skipping some tests

The `--skip` option can be used to skip tests whose names contain the given substring (just like if they were marked with `#[ignore]`). It can be used multiple times to skip multiple groups of tests. When `--exact` is also passed, `--skip` requires an exact name match instead of a substring match.

```sh
cargo test -- --skip slow
```

This skips all tests whose name contains `slow`. Tags can also be used with `--skip`:

```sh
cargo test -- --skip ':tag:expensive'
```

## Parallelism
By default, the test runner uses as many threads as there are logical cores on the machine. This can be changed with the `--test-threads` flag.

```
cargo test -- --test-threads=1
```

Note that parallelism can be also controlled on the code level **per test suite** with the `#[sequential]` attribute. See the [per-test configuration chapter](/advanced_features/per_test_configuration.md) for more details.

## Shuffle
The test runner executes tests in definition order. To shuffle the order, use the `--shuffle` flag. To have a deterministic, but shuffled order, use the `--shuffle-seed` providing a numeric seed.

## Listing tests
It is possible to just list all the available tests, without executing anything with the --list command:

```sh
cargo test -- --list
```

Listing applies the same name, tag, and skip filters as running tests. For example, to verify which tests have a tag without running them:

```sh
cargo test ':tag:expensive' -- --list
```

## Discovering dependencies
`--discover-to PATH` writes the selected tests and the dependencies the planner would keep for them to a JSON file, then exits. It does not construct dependencies or run tests, and it writes nothing to standard output, so a test generator's own output never mixes with the report:

```sh
cargo test --test integration -- --discover-to "$PWD/target/discovery.json" ':tag:backend_gc'
```

Discovery accepts the same name, tag, `--exact`, `--skip`, `--test`/`--bench`, `--include-ignored` and `--exclude-should-panic` selection as a run. It rejects `--list`, `--ignored`, `--format`, `--quiet`, `--logfile`, `--flaky-run` and `--retry-failed`. `PATH` must be absolute, because Cargo runs the test binary in the package directory, and it must not exist yet. The report is written to a temporary sibling and published only when complete, so a failed discovery never leaves a partial or stale report at `PATH`. Use a new path for each discovery.

Discovery still runs dependency registration and every test generator, including generators of tests the filters exclude. Generators may do arbitrary work, so only discover with a test binary you trust.

The report is a `test-r-discovery` document, version 1:

```json
{
  "format": "test-r-discovery",
  "version": 1,
  "harness": { "framework": "test-r", "core_version": "13.0.1", "runtime": "tokio", "executable": "/abs/path/to/test-binary" },
  "selection": { "filters": [":tag:backend_gc"], "skip": [], "exact": false, "kind": "all", "include_ignored": false, "exclude_should_panic": false },
  "cases": [
    { "name": "matrix::matrix::matrix_gc", "kind": "test", "tags": ["backend_gc"], "ignored": false, "direct": [1] }
  ],
  "retained": [
    { "id": 0, "crate": "my_tests", "module": "", "name": "base", "scope": "shared", "inputs": [], "companions": [], "labels": {} },
    { "id": 1, "crate": "my_tests", "module": "", "name": "guest_gc", "scope": "shared", "inputs": [0], "companions": [], "labels": { "example.wasm": "guest_gc" } }
  ]
}
```

- `cases` lists every selected test by the name filters and `--exact` match, sorted by name. `ignored` is the test's own `#[ignore]` state; `selection.include_ignored` says whether this invocation would run it.
- `direct` holds the ids of the dependencies a test declares, resolved to the nearest definition visible from the test's module. `[]` means the test needs none. `null` means the test does not declare its needs, which happens for dynamically generated tests registered without a dependency list; the planner then keeps every dependency of its enclosing modules.
- `retained` is the whole set of dependencies the planner keeps for the selection, sorted by crate, module and name. Ids are local to one report. It can contain more than the union of `direct`: constructor inputs and companions of the dependencies tests use, and the setup kept for a test whose needs are unknown. A captured run skips the setup of an ignored test, but `--nocapture` runs construct it, so it stays in `retained`. When nothing is selected, `retained` is empty.
- `inputs` are a dependency's constructor arguments, resolved from the module that defines it. `companions` are dependencies kept together with it without being constructor arguments, such as the two halves of a `worker = both(...)` dependency.
- `labels` are the static [dependency labels](../advanced_features/dependency_injection.md#dependency-labels). Discovery never records dependency values, constructor arguments, or the environment.

Discovery fails with a non-zero exit code and no report when a test or constructor names a dependency that no kept definition provides, or when two dependencies or two selected tests share one identity.

## Test output
There are various options controlling the **output** of the test runner. See the [test output chapter](/core_features/test_output.md) for more details.

## Debugging
Output capturing is implemented by forking one or more child processes and attaching to their standard output and error channels. This means that attaching a **debugger** to the parent process will not work as expected. When using a debugger, always pass the `--nocapture` flag to the test runner to disable output capturing, which guarantees that all the tests are executed in the single root process. 






## Running prebuilt test binaries with `cargo-test-r`
`cargo test-r run` accepts the same arguments as `cargo test`. It can also run test binaries that were already built, without invoking Cargo, with a whole-run deadline and an event log for CI. See [Running prebuilt test binaries](./prebuilt_binaries.md).

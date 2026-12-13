# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [3.0.17](https://github.com/vigoo/test-r/compare/test-r-v3.0.16...test-r-v3.0.17) - 2026-12-13

### Other

- Add --discover-to planner export and static dependency labels ([#233](https://github.com/vigoo/test-r/pull/233))

## [3.0.16](https://github.com/vigoo/test-r/compare/test-r-v3.0.15...test-r-v3.0.16) - 2026-11-20

### Other

- prebuilt runner selection, snapshots, deadlines, no-fail-fast and event log ([#222](https://github.com/vigoo/test-r/pull/222))
- Replace humantime and disable unused desert integrations ([#223](https://github.com/vigoo/test-r/pull/223))

### Changed

- [**breaking**] test-r re-exports `desert_rust` 0.2 (was 0.1) with its default features disabled. `#[hosted_rpc]` argument and return types must implement the 0.2 traits. The `bigdecimal`, `uuid`, `nonempty-collections` and `serde-json` implementations are no longer enabled implicitly, and `chrono` support is gone (use `jiff`). Enable the features you need on your own `desert_rust` dependency.

## [3.0.15](https://github.com/vigoo/test-r/compare/test-r-v3.0.14...test-r-v3.0.15) - 2026-11-17

### Other

- Add --retry-failed and cargo test-r run --binaries-metadata; support panic-only bodies on Rust 1.100 ([#213](https://github.com/vigoo/test-r/pull/213))

## [3.0.14](https://github.com/vigoo/test-r/compare/test-r-v3.0.13...test-r-v3.0.14) - 2026-11-05

### Other

- Stabilize suite timeout integration test ([#208](https://github.com/vigoo/test-r/pull/208))
- Fix captured worker hangs with sequential suites ([#207](https://github.com/vigoo/test-r/pull/207))

## [3.0.13](https://github.com/vigoo/test-r/compare/test-r-v3.0.12...test-r-v3.0.13) - 2026-10-13

### Fixed

- preserve CTRF retry attempt diagnostics ([#195](https://github.com/vigoo/test-r/pull/195))
- preserve captured worker retry reporting ([#193](https://github.com/vigoo/test-r/pull/193))

### Other

- Reject cyclic test dependencies at compile time ([#194](https://github.com/vigoo/test-r/pull/194))
- Fix --list ignoring test filters ([#191](https://github.com/vigoo/test-r/pull/191))
- Fix known-flaky retries for returned Result errors ([#192](https://github.com/vigoo/test-r/pull/192))

## [3.0.12](https://github.com/vigoo/test-r/compare/test-r-v3.0.11...test-r-v3.0.12) - 2026-08-24

### Other

- Fix IPC worker lifetime race ([#184](https://github.com/vigoo/test-r/pull/184))

## [3.0.11](https://github.com/vigoo/test-r/compare/test-r-v3.0.10...test-r-v3.0.11) - 2026-07-01

### Other

- Auto-derived case tags and matrix-suite support ([#181](https://github.com/vigoo/test-r/pull/181))

### Added

- Add auto-derived `<dimension>_<case>` tags for dependency-matrix test cases, selectable with the existing `:tag:` filter.
- Add `#[matrix_suite(<dimension>, <DepType>)]` to apply a matrix dimension to matching tests in an inline module.

## [3.0.10](https://github.com/vigoo/test-r/compare/test-r-v3.0.9...test-r-v3.0.10) - 2026-06-02

### Other

- Capturing improvements ([#177](https://github.com/vigoo/test-r/pull/177))

## [3.0.9](https://github.com/vigoo/test-r/compare/test-r-v3.0.8...test-r-v3.0.9) - 2026-05-27

### Other

- Fix dependency lifecycle management ([#175](https://github.com/vigoo/test-r/pull/175))

## [3.0.8](https://github.com/vigoo/test-r/compare/test-r-v3.0.7...test-r-v3.0.8) - 2026-05-27

### Other

- Fixes ([#172](https://github.com/vigoo/test-r/pull/172))

## [3.0.7](https://github.com/vigoo/test-r/compare/test-r-v3.0.6...test-r-v3.0.7) - 2026-05-26

### Other

- Fixes ([#170](https://github.com/vigoo/test-r/pull/170))

## [3.0.6](https://github.com/vigoo/test-r/compare/test-r-v3.0.5...test-r-v3.0.6) - 2026-05-26

### Other

- Support for async methods in hosted-rpc deps ([#168](https://github.com/vigoo/test-r/pull/168))

## [3.0.5](https://github.com/vigoo/test-r/compare/test-r-v3.0.4...test-r-v3.0.5) - 2026-05-26

### Other

- Dependency sharing modes ([#165](https://github.com/vigoo/test-r/pull/165))

## [3.0.4](https://github.com/vigoo/test-r/compare/test-r-v3.0.3...test-r-v3.0.4) - 2026-04-21

### Other

- apply suite tags to submodules ([#163](https://github.com/vigoo/test-r/pull/163))

## [3.0.3](https://github.com/vigoo/test-r/compare/test-r-v3.0.2...test-r-v3.0.3) - 2026-03-02

### Added

- still output test run summary to stderr when using the ctrf or junit reporters ([#158](https://github.com/vigoo/test-r/pull/158))

## [3.0.2](https://github.com/vigoo/test-r/compare/test-r-v3.0.1...test-r-v3.0.2) - 2026-02-28

### Added

- support multiple filter arguments ([#156](https://github.com/vigoo/test-r/pull/156))

## [3.0.1](https://github.com/vigoo/test-r/compare/test-r-v3.0.0...test-r-v3.0.1) - 2026-02-26

### Added

- initial version of cargo-test-r cargo extensions ([#154](https://github.com/vigoo/test-r/pull/154))

## [3.0.0](https://github.com/vigoo/test-r/compare/test-r-v2.3.1...test-r-v3.0.0) - 2026-02-25

### Added

- not initializing unused test dependencies ([#152](https://github.com/vigoo/test-r/pull/152))
- suite level timeout ([#140](https://github.com/vigoo/test-r/pull/140))
- progress bar support ([#146](https://github.com/vigoo/test-r/pull/146))
- tagged dependency support in test_dep inputs ([#145](https://github.com/vigoo/test-r/pull/145))

### Fixed

- stderr capturing in json output mode ([#143](https://github.com/vigoo/test-r/pull/143))
- properly handle nested sequential suites ([#150](https://github.com/vigoo/test-r/pull/150))

### Other

- Adjust error formatting & hide internal panic traces ([#135](https://github.com/vigoo/test-r/pull/135))
- migrated to desert-rust ([#142](https://github.com/vigoo/test-r/pull/142))

## [2.3.1](https://github.com/vigoo/test-r/compare/test-r-v2.3.0...test-r-v2.3.1) - 2025-10-21

### Fixed

- CTRF related fixes ([#132](https://github.com/vigoo/test-r/pull/132))

## [2.3.0](https://github.com/vigoo/test-r/compare/test-r-v2.2.2...test-r-v2.3.0) - 2025-10-21

### Added

- Support CTRF output ([#130](https://github.com/vigoo/test-r/pull/130))

## [2.2.2](https://github.com/vigoo/test-r/compare/test-r-v2.2.1...test-r-v2.2.2) - 2025-08-27

### Other

- Use :# format for converting the error to panic ([#124](https://github.com/vigoo/test-r/pull/124))

## [2.2.1](https://github.com/vigoo/test-r/compare/test-r-v2.2.0...test-r-v2.2.1) - 2025-07-29

### Other

- Adds a new command line argument to retry whole runs a number of times ([#121](https://github.com/vigoo/test-r/pull/121))

## [2.2.0](https://github.com/vigoo/test-r/compare/test-r-v2.1.0...test-r-v2.2.0) - 2025-06-03

### Added

- Support for human-readable duration strings in #[timeout] ([#116](https://github.com/vigoo/test-r/pull/116))

### Other

- More robust test modifiers ([#114](https://github.com/vigoo/test-r/pull/114))
- Updated dependencies ([#110](https://github.com/vigoo/test-r/pull/110))
- Explicitly dropping the test execution before printing the test results ([#118](https://github.com/vigoo/test-r/pull/118))
- Rust Edition 2024 ([#98](https://github.com/vigoo/test-r/pull/98))
- Splitted the macro code into submodules ([#112](https://github.com/vigoo/test-r/pull/112))

## [2.1.0](https://github.com/vigoo/test-r/compare/test-r-v2.0.1...test-r-v2.1.0) - 2025-01-30

### Added

- writing intermediate junit reports after each test (#95)

### Fixed

- name collision in macro-generated code (#94)

## [2.0.1](https://github.com/vigoo/test-r/compare/test-r-v2.0.0...test-r-v2.0.1) - 2025-01-08

### Other

- Fixes ([#89](https://github.com/vigoo/test-r/pull/89))

## [2.0.0](https://github.com/vigoo/test-r/compare/test-r-v1.2.0...test-r-v2.0.0) - 2025-01-01

### Added

- Dependency tagging and test matrix (#86)
- Support for all test properties in dynamic test generators (#82)
- Per-test report/ensure time attributes (#80)
- --show-stats option (#84)

### Other

- Updated dependencies ([#78](https://github.com/vigoo/test-r/pull/78))

## [1.2.0](https://github.com/vigoo/test-r/compare/test-r-v1.1.0...test-r-v1.2.0) - 2024-12-13

### Added

- Print flakyness-related retries (#76)

## [1.1.0](https://github.com/vigoo/test-r/compare/test-r-v1.0.5...test-r-v1.1.0) - 2024-11-28

### Added

- Ability to mark a non-inline suite as sequential ([#71](https://github.com/vigoo/test-r/pull/71))

## [1.0.5](https://github.com/vigoo/test-r/compare/test-r-v1.0.4...test-r-v1.0.5) - 2024-11-27

### Fixed

- Fix an issue with dropping and recreating dependencies in some c… ([#69](https://github.com/vigoo/test-r/pull/69))

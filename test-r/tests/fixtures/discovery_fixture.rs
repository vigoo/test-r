// Planner fixture for the `--discover-to` regression tests in `tests.rs`.
// Every constructor, test body and generator appends a marker line to the
// file named by `DISCOVERY_MARKERS`, so a test can compare a discovery report
// with what a real run constructs.
test_r::enable!();

use std::io::Write;
use test_r::{test, test_dep};

pub fn mark(event: &str) {
    if let Ok(path) = std::env::var("DISCOVERY_MARKERS") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{event}").unwrap();
    }
}

pub struct Base;
pub struct Guest(pub &'static str);
pub struct Unused;

#[test_dep(label("fixture.ctor", "base"))]
fn base() -> Base {
    mark("ctor:base");
    Base
}

#[test_dep(label("fixture.ctor", "unused"))]
fn unused() -> Unused {
    mark("ctor:unused");
    Unused
}

// Labels forwarded through declarative macros, the way a fixture macro would
// attach an artifact name it also uses to build a path.
macro_rules! guest_from_literal {
    ($ctor:ident, $tag:tt, $wasm:literal) => {
        #[test_dep(tagged_as = $tag, label("fixture.wasm", $wasm), label("fixture.ctor", $wasm), label("fixture.tag", $tag))]
        fn $ctor(_base: &Base) -> Guest {
            mark(concat!("ctor:", $wasm));
            Guest($wasm)
        }
    };
}

macro_rules! guest_from_expr {
    ($ctor:ident, $tag:tt, $wasm:expr) => {
        #[test_dep(tagged_as = $tag, label("fixture.ctor", $wasm), label("fixture.wasm", $wasm))]
        fn $ctor(_base: &Base) -> Guest {
            mark(concat!("ctor:", $wasm));
            Guest($wasm)
        }
    };
}

guest_from_literal!(guest_plain, "plain", "guest_plain");
guest_from_expr!(guest_gc, "gc", "guest_gc");

mod matrix {
    use super::{Guest, mark};
    use test_r::{define_matrix_dimension, test};

    test_r::inherit_test_dep!(
        #[tagged_as("plain")]
        Guest
    );
    test_r::inherit_test_dep!(
        #[tagged_as("gc")]
        Guest
    );
    define_matrix_dimension!(backend: Guest -> "plain", "gc");

    #[test]
    fn matrix(#[dimension(backend)] guest: &Guest) {
        let case = guest.0.trim_start_matches("guest_");
        mark(&format!("body:matrix::matrix::matrix_{case}"));
    }
}

mod plain {
    use super::{Guest, mark};
    use test_r::test;

    test_r::inherit_test_dep!(
        #[tagged_as("plain")]
        Guest
    );

    #[test]
    fn empty() {
        mark("body:plain::empty");
    }

    #[test]
    #[ignore]
    fn skipped(#[tagged_as("plain")] _guest: &Guest) {
        mark("body:plain::skipped");
    }
}

mod shadow {
    use super::{Base, mark};
    use test_r::{test, test_dep};

    pub struct Local(pub &'static str);

    test_r::inherit_test_dep!(Base);

    #[test_dep(label("fixture.ctor", "outer_local"))]
    fn local() -> Local {
        mark("ctor:outer_local");
        Local("outer")
    }

    #[test]
    fn outer_uses_local(local: &Local) {
        assert_eq!(local.0, "outer");
        mark("body:shadow::outer_uses_local");
    }

    mod inner {
        use super::super::{Base, mark};
        use super::Local;
        use test_r::{test, test_dep};

        test_r::inherit_test_dep!(Base);

        #[test_dep(label("fixture.ctor", "inner_local"))]
        fn local(_base: &Base) -> Local {
            mark("ctor:inner_local");
            Local("inner")
        }

        #[test]
        fn inner_uses_local(local: &Local) {
            assert_eq!(local.0, "inner");
            mark("body:shadow::inner::inner_uses_local");
        }

        #[test]
        fn inner_inherits_base(_base: &Base) {
            mark("body:shadow::inner::inner_inherits_base");
        }
    }
}

mod generated {
    use super::mark;
    use test_r::core::{DynamicTestRegistration, TestProperties};
    use test_r::{test_dep, test_gen};

    pub struct GenScoped;

    #[test_dep(label("fixture.ctor", "gen_scoped"))]
    fn gen_scoped() -> GenScoped {
        mark("ctor:gen_scoped");
        GenScoped
    }

    #[test_gen]
    fn dynamic(tests: &mut DynamicTestRegistration) {
        // Generators may write to stdout; the report goes to its own file.
        println!("generator output on stdout");
        mark("generator");
        // `None`: the generator does not know what this case needs.
        tests.add_sync_test("opaque", TestProperties::default(), None, |_| {
            mark("body:generated::dynamic::opaque")
        });
        tests.add_sync_test("known", TestProperties::default(), Some(vec![]), |_| {
            mark("body:generated::dynamic::known")
        });
    }
}

mod hosted {
    use super::mark;
    use test_r::{test, test_dep};

    pub struct Input;
    pub struct Owner;

    #[test_r::hosted_rpc]
    pub trait Control {
        fn value(&self) -> u64;
    }

    impl Control for Owner {
        fn value(&self) -> u64 {
            7
        }
    }

    impl test_r::core::HostedDep for Owner {
        fn descriptor(&self) -> Vec<u8> {
            vec![]
        }
        fn from_descriptor(_: &[u8]) -> Self {
            Owner
        }
    }

    impl test_r::core::HostedRpcDep for Owner {
        type Stub = ControlStub;
        fn dispatch(&mut self, method_idx: u32, args: &[u8]) -> Result<Vec<u8>, String> {
            ControlDispatch::dispatch_control(self, method_idx, args)
        }
        fn build_stub(channel: test_r::core::HostedRpcChannel) -> Self::Stub {
            ControlStub::new(channel)
        }
    }

    #[test_dep(label("fixture.ctor", "hosted_input"))]
    fn input() -> Input {
        mark("ctor:hosted_input");
        Input
    }

    #[test_dep(scope = Hosted, worker = both(Control), label("fixture.ctor", "hosted_owner"))]
    fn owner(_input: &Input) -> Owner {
        mark("ctor:hosted_owner");
        Owner
    }

    // Only the stub half is a test input; the owner half is its companion.
    #[test]
    fn uses_stub(control: &ControlStub) {
        assert_eq!(control.value(), 7);
        mark("body:hosted::uses_stub");
    }
}

#[test]
fn root_uses_base(_base: &Base) {
    mark("body:root_uses_base");
}

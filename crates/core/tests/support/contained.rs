//! The contained real-script case of a direct component test: a test that starts its own ignored twin as a child
//! of its test executable through bounded `invoke`, so a script that never ends cannot hang the suite.
//!
//! A component test file declares it with `#[macro_use] #[path = "support/contained.rs"] mod contained;` and writes
//! each case with [`case!`]. The bound belongs to the test harness, not to the code under test.

use winter_workspace_test_support::{Exit, TempTree, invoke};

/// Runs the ignored fixture `name` of this test executable as a bounded child, and asserts that it passed.
pub fn run(name: &str) {
    let tree = TempTree::new().expect("runner tree");
    let mut invocation = tree.invocation(&std::env::current_exe().expect("test executable"));
    invocation.args = ["--ignored", "--exact", name].map(Into::into).to_vec();
    invocation.env.set("WINTER_TEST_FIXTURE", name);
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("path"),
    );
    let observed = invoke(invocation).expect("bounded fixture");
    assert_eq!(observed.exit, Exit::Code(0), "{observed:?}");
}

/// A contained case: the test `$test` runs the ignored fixture `$fixture`, whose `$body` runs only in that child.
macro_rules! case {
    ($test:ident, $fixture:ident, $body:block) => {
        #[test]
        fn $test() {
            $crate::contained::run(stringify!($fixture));
        }
        #[test]
        #[ignore]
        fn $fixture() {
            if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok(stringify!($fixture)) {
                return;
            }
            $body
        }
    };
}

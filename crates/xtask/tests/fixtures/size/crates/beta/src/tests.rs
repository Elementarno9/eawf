// Counted: 0. The body of an out-of-line test module.
use super::checks;

#[test]
fn ok_is_true() {
    assert!(checks::ok());
}

// Counted: 8. A brace inside a literal does not end a test module, a
// multi-line attribute may sit between the cfg and the module, and a
// test-only function outside a module is counted.
pub fn value() -> u32 {
    let text = "}";
    text.len() as u32
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "a multi-line attribute between the cfg and the module"
)]
mod tests {
    #[test]
    fn brace_literals() {
        let brace = '{';
        assert_eq!(brace, '{');
    }
}

#[cfg(test)]
fn helper_outside_a_module() -> u32 {
    7
}

//! A crate the workspace lints accept. The test module unwraps and expects,
//! which `allow-unwrap-in-tests` and `allow-expect-in-tests` permit.

/// Adds two numbers, or returns `None` on overflow.
pub fn add(a: u32, b: u32) -> Option<u32> {
    a.checked_add(b)
}

#[cfg(test)]
mod tests {
    use super::add;

    #[test]
    fn adds_within_range() {
        assert_eq!(add(1, 2).unwrap(), 3);
        assert_eq!(add(2, 2).expect("no overflow"), 4);
    }
}

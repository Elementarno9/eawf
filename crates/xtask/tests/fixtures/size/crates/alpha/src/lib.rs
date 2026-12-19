//! Counted: 4 (the mod line and the three lines of the function).

mod inner;

/// A doc comment.
pub fn alpha() -> u32 {
    // A line comment.

    inner::value() + 1
}

#[cfg(test)]
mod tests {
    use super::alpha;

    #[test]
    fn alpha_is_two() {
        assert_eq!(alpha(), 2);
    }
}

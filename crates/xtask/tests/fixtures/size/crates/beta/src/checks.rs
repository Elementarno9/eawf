// Counted: 6. A nested test module and an empty one count nothing.
pub fn ok() -> bool {
    true
}

pub mod outer {
    pub const LIMIT: u32 = 3;

    #[cfg(test)]
    mod tests {
        #[test]
        fn limit() {
            assert_eq!(super::LIMIT, 3);
        }
    }
}

#[cfg(test)]
pub(crate) mod empty {}

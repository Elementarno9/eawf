//! One defect for each of three workspace lints, all outside a test.

/// Refused by `unwrap_used`.
pub fn first(value: Option<u32>) -> u32 {
    value.unwrap()
}

/// Refused by `todo`.
pub fn second() -> u32 {
    todo!()
}

/// Refused by `disallowed_methods` through the `clippy.toml` entry.
pub fn third() {
    std::process::exit(1)
}

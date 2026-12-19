// Counted: 4. The test module lives in tests.rs, which counts nothing.
mod checks;

fn main() {
    println!("{}", checks::ok());
}

#[cfg(test)]
mod tests;

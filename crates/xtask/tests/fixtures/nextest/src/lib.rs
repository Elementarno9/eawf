//! Tests that outlast the repository's nextest slow-test timeout.

#[cfg(test)]
mod tests {
    use std::thread::sleep;
    use std::time::Duration;

    /// Passes after the 5 s slow period, so nextest reports it slow.
    #[test]
    fn sleeps_past_the_slow_period() {
        sleep(Duration::from_secs(6));
    }

    /// Outlasts the 20 s limit, so nextest terminates it.
    #[test]
    fn sleeps_past_the_terminate_limit() {
        sleep(Duration::from_secs(25));
    }
}

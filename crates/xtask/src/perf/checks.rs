//! The hub checks that `cargo xtask perf` measures, their pinned
//! thresholds, and the row each probe result turns into.

use serde::{Deserialize, Serialize};

/// One measured check with the threshold it is held to.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    /// The check number in the hub runtime acceptance list.
    pub number: u8,
    /// The pass condition, printed verbatim in every row of the check.
    pub threshold: &'static str,
}

/// The checks of the hub runtime stage table marked as perf rows of the
/// first stage, in the order the rows are printed. Check 10 needs worker
/// Runs and is measured in a later stage, so it is absent.
pub const CHECKS: [Check; 10] = [
    Check {
        number: 1,
        threshold: "cold bind under 100 ms",
    },
    Check {
        number: 2,
        threshold: "ready under 1 s with the page cache evicted",
    },
    Check {
        number: 3,
        threshold: "ping p99 under 10 ms over 1,000 pings during a 4 s write flood",
    },
    Check {
        number: 4,
        threshold: "hook p95 under 20 ms over 100 runs",
    },
    Check {
        number: 5,
        threshold: "acknowledgement p99 under 75 ms in each of 3 runs at 1,000 writes per second for 10 s",
    },
    Check {
        number: 6,
        threshold: "idle RSS under 30 MB unloaded and under 256 MB loaded, CPU under 0.5% over 10 idle minutes",
    },
    Check {
        number: 7,
        threshold: "at most 2 Tokio workers plus 16 blocking threads and exactly 1 inotify instance",
    },
    Check {
        number: 8,
        threshold: "instance isolation holds",
    },
    Check {
        number: 9,
        threshold: "exit 6 with store_format_newer and every file under .ea/ unchanged",
    },
    Check {
        number: 11,
        threshold: "no hub_unreachable row after 100 hook events on a stopped hub",
    },
];

/// The `measured` value of a check whose probe binary is not in the
/// workspace.
const NOT_BUILT: &str = "not_built";

/// The `measured` value of a check whose probe did not print one valid row.
const PROBE_ERROR: &str = "probe_error";

/// Whether a check met its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// The measurement met the threshold.
    Pass,
    /// The measurement missed the threshold, or no measurement exists.
    Fail,
}

impl Outcome {
    /// The process exit status of a run whose combined outcome is `self`.
    ///
    /// # Returns
    ///
    /// 0 for [`Outcome::Pass`], 1 for [`Outcome::Fail`]; 2 is left to
    /// usage errors.
    pub fn exit_status(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::Fail => 1,
        }
    }
}

/// One printed line of `cargo xtask perf`, and the one line a probe prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    /// The check number.
    pub check: u8,
    /// The pinned threshold of the check.
    pub threshold: String,
    /// What the probe measured, or `not_built` or `probe_error` when no
    /// measurement exists.
    pub measured: String,
    /// Whether the measurement met the threshold.
    pub outcome: Outcome,
}

/// What a probe gave for one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutput {
    /// The workspace has no probe binary for the check.
    NotBuilt,
    /// The probe ran and printed this standard output.
    Printed(String),
    /// The probe could not be built or started.
    Failed,
}

impl Check {
    /// Turns a probe result into the row printed for this check.
    ///
    /// A printed row is copied through only when it is one JSON row naming
    /// this check and its pinned threshold, so a probe cannot weaken the
    /// threshold it is judged by. The probe's exit status is not read: the
    /// row carries the outcome.
    ///
    /// # Arguments
    ///
    /// * `output` - what the probe gave for this check.
    ///
    /// # Returns
    ///
    /// The probe's row, or a failing row with measured `not_built` when no
    /// probe exists and `probe_error` when the probe failed or printed
    /// anything but one valid row.
    pub fn row(&self, output: ProbeOutput) -> Row {
        let measured = match output {
            ProbeOutput::NotBuilt => NOT_BUILT,
            ProbeOutput::Failed => PROBE_ERROR,
            ProbeOutput::Printed(stdout) => match serde_json::from_str::<Row>(stdout.trim()) {
                Ok(row) if row.check == self.number && row.threshold == self.threshold => {
                    return row;
                }
                Ok(_) | Err(_) => PROBE_ERROR,
            },
        };
        Row {
            check: self.number,
            threshold: self.threshold.to_owned(),
            measured: measured.to_owned(),
            outcome: Outcome::Fail,
        }
    }
}

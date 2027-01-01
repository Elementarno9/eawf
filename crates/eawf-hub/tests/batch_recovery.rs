//! A Batch whose hub stops after each step of one of its Tasks, while the
//! other Task is at another step, is finished by the next hub: with one commit
//! and one landing of each Task, one audit, and no turn of a worker that had
//! reported.
//!
//! Gates run on Linux only, and so do these tests.
#![cfg(target_os = "linux")]

#[path = "common/batch_hub.rs"]
#[expect(dead_code, reason = "the other tests of a restart use the rest")]
mod batch_hub;

use batch_hub::{CLAUDE, Fixture, TestResult};

#[test]
fn batch_recovery_after_dispatched() -> TestResult {
    // The first worker has a session to resume and the second has none.
    let hold = ["idle-abc-0001", "worker-abc-0002"];
    let mut fixture = Fixture::new(CLAUDE, 2, &hold)?;
    fixture.says(1, &[1, 2])?;
    fixture.steps_to(1, "dispatched")?;
    fixture.at("worker-abc-0002")?;

    fixture.stop()?;
    for held in hold {
        fixture.release(held)?;
    }
    fixture.restart()?;

    fixture.is_done_once(2)?;
    let resumed = fixture.steps(1, "dispatched")?;
    assert_eq!(resumed.len(), 1, "the Run goes on: {resumed:?}");
    // Three workers' Runs, the second Task's first one among them, and an
    // auditor's.
    assert_eq!(fixture.runs()?.len(), 4, "{:?}", fixture.runs()?);
    Ok(())
}

#[test]
fn batch_recovery_after_reported() -> TestResult {
    let hold = ["hook-abc-0001", "idle-abc-0002"];
    let mut fixture = Fixture::new(CLAUDE, 2, &hold)?;
    fixture.says(1, &[1, 2])?;
    fixture.at("hook-abc-0001")?;
    fixture.steps_to(2, "dispatched")?;

    fixture.stop()?;
    for held in hold {
        fixture.release(held)?;
    }
    fixture.restart()?;

    fixture.is_done_once(2)?;
    assert_eq!(
        fixture.told(1)?.len(),
        1,
        "its report is not asked for again"
    );
    assert_eq!(fixture.steps(1, "reported")?.len(), 1);
    assert_eq!(fixture.runs()?.len(), 3);
    Ok(())
}

#[test]
fn batch_recovery_after_committed() -> TestResult {
    let hold = ["gate-abc-0001", "hook-abc-0002"];
    let mut fixture = Fixture::new(CLAUDE, 2, &hold)?;
    fixture.says(1, &[1, 2])?;
    fixture.at("gate-abc-0001")?;
    fixture.at("hook-abc-0002")?;

    fixture.stop()?;
    for held in hold {
        fixture.release(held)?;
    }
    fixture.restart()?;

    fixture.is_done_once(2)?;
    for number in [1, 2] {
        assert_eq!(fixture.told(number)?.len(), 1, "ABC-000{number}");
    }
    assert_eq!(fixture.runs()?.len(), 3);
    Ok(())
}

#[test]
fn batch_recovery_after_gated() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 2, &["worker-abc-0001", "gate-abc-0002"])?;
    fixture.says(1, &[1, 2])?;
    // The operator's own file is where the work of the first Task is to land.
    let own = fixture.main.join("src/abc-0001");
    std::fs::write(&own, "mine\n")?;
    fixture.release("worker-abc-0001")?;
    fixture.reaches("ABC-0001", "READY_TO_INTEGRATE")?;
    fixture.at("gate-abc-0002")?;

    fixture.stop()?;
    std::fs::remove_file(own)?;
    fixture.release("gate-abc-0002")?;
    fixture.restart()?;

    fixture.is_done_once(2)?;
    assert_eq!(fixture.gated(1)?.len(), 1, "its gates passed already");
    assert_eq!(fixture.runs()?.len(), 3);
    Ok(())
}

#[test]
fn batch_recovery_after_landed() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 2, &["gate-abc-0002"])?;
    fixture.says(1, &[1, 2])?;
    fixture.reaches("ABC-0001", "COMPLETED")?;
    fixture.at("gate-abc-0002")?;

    fixture.stop()?;
    fixture.release("gate-abc-0002")?;
    fixture.restart()?;

    fixture.is_done_once(2)?;
    assert_eq!(fixture.runs()?.len(), 3);
    Ok(())
}

#[test]
fn batch_recovery_of_a_live_audit_starts_it_anew() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 2, &["worker-audit-bat-0001"])?;
    fixture.says(1, &[1, 2])?;
    fixture.at("worker-audit-bat-0001")?;

    fixture.stop()?;
    fixture.release("worker-audit-bat-0001")?;
    fixture.restart()?;

    fixture.is_done_once(2)?;
    assert_eq!(fixture.runs()?.len(), 4, "a second auditor");
    let ended: Vec<_> = fixture
        .records("run.status")?
        .into_iter()
        .filter(|moved| moved["run"] == "RUN-00000003" && moved["status"] == "RUNNING")
        .collect();
    assert_eq!(ended.len(), 1, "the first one is not resumed");
    Ok(())
}

#[test]
fn batch_recovery_after_audited() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 2, &[])?;
    fixture.says(1, &[1, 2])?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    fixture.stop()?;
    fixture.lose("entity.status", |moved| {
        let moved = moved["entity"].to_string();
        moved.contains("BAT-0001") && moved.contains("\"to\":\"COMPLETED\"")
    })?;

    fixture.restart()?;

    fixture.is_done_once(2)?;
    assert_eq!(fixture.runs()?.len(), 3, "it is not audited again");
    Ok(())
}

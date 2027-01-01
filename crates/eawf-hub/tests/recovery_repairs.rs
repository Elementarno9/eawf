//! What a hub did without getting to record it, and what it recorded without
//! getting to act on it, is completed by the next hub, also when that one is
//! stopped as well.
//!
//! Most tests have a hub do the work and then cut its log back to the record
//! it is to have lost, so git is ahead of the log as after a kill between the
//! two. Gates run on Linux only, and so do these tests.
#![cfg(target_os = "linux")]

#[path = "common/batch_hub.rs"]
#[expect(dead_code, reason = "the tests of the fix loop use the rest")]
mod batch_hub;

use std::fs;

use batch_hub::{CLAUDE, Fixture, TestResult, git, task};
use eawf_store::record::Body;
use serde_json::{Value, json};

/// What the user layer gets so that the hub starts no worker by itself.
const SESSION: &str = "[dispatch]\ndriver = \"session\"\n";

/// A Batch of two Tasks whose second worker names its session and waits, so
/// that the Batch is not audited before [`finish`]. `hold` is held too.
fn beside_another(hold: &[&str]) -> Result<Fixture, Box<dyn std::error::Error>> {
    let hold: Vec<&str> = hold.iter().copied().chain(["idle-abc-0002"]).collect();
    let fixture = Fixture::new(CLAUDE, 2, &hold)?;
    fixture.says(1, &[1, 2])?;
    Ok(fixture)
}

/// Starts the next hub, which is to finish the Batch with no second turn of
/// the first worker.
fn finish(fixture: &mut Fixture) -> TestResult {
    fixture.release("idle-abc-0002")?;
    fixture.restart()?;
    fixture.is_done_once(2)?;
    assert_eq!(fixture.told(1)?.len(), 1, "a turn is repeated");
    Ok(())
}

/// Whether `moved` ends the Run of the first Task.
fn ends_the_first(moved: &Value) -> bool {
    moved["run"] == "RUN-00000001" && moved["status"] == "COMPLETED"
}

#[test]
fn recovery_repairs_a_report_without_its_step() -> TestResult {
    let mut fixture = beside_another(&["hook-abc-0001"])?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    fixture.release("hook-abc-0001")?;
    fixture.lose_step(1, "reported")?;

    finish(&mut fixture)?;

    assert_eq!(fixture.steps(1, "reported")?.len(), 1);
    Ok(())
}

#[test]
fn recovery_repairs_a_report_without_any_step() -> TestResult {
    let mut fixture = beside_another(&["hook-abc-0001"])?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    fixture.release("hook-abc-0001")?;
    fixture.lose_step(1, "dispatched")?;

    finish(&mut fixture)?;

    let steps = fixture.steps(1, "dispatched")?;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].get("had_changes"), None, "no Run was before it");
    Ok(())
}

/// Nobody can tell then what the first Run had left.
#[test]
fn recovery_repairs_a_later_report_as_of_a_run_that_found_work() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001", "hook-abc-0001"])?;
    fixture.script(1, 1, "exec \"$worker\" fail")?;
    fixture.release("worker-abc-0001")?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    fixture.release("hook-abc-0001")?;
    fixture.lose("batch.step", |step| {
        step["step"] == "dispatched" && step["run"] == "RUN-00000002"
    })?;

    fixture.restart()?;

    fixture.reaches(&task(1), "COMPLETED")?;
    let steps = fixture.steps(1, "dispatched")?;
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[1]["had_changes"], true);
    Ok(())
}

#[test]
fn recovery_repairs_a_commit_without_its_record() -> TestResult {
    let mut fixture = beside_another(&["gate-abc-0001"])?;
    fixture.at("gate-abc-0001")?;
    fixture.stop()?;
    fixture.release("gate-abc-0001")?;
    fixture.lose("commit.done", |done| done["task"] == task(1).as_str())?;

    finish(&mut fixture)?;

    assert_eq!(fixture.records("commit.done")?.len(), 2);
    Ok(())
}

#[test]
fn recovery_repairs_a_commit_without_its_step() -> TestResult {
    let mut fixture = beside_another(&["gate-abc-0001"])?;
    fixture.at("gate-abc-0001")?;
    fixture.stop()?;
    fixture.release("gate-abc-0001")?;
    fixture.lose_step(1, "committed")?;

    finish(&mut fixture)
}

/// Has the first Task pass its gates and wait for the operator's own file to
/// go, then stops the hub and removes that file.
fn stopped_when_gated() -> Result<Fixture, Box<dyn std::error::Error>> {
    let mut fixture = beside_another(&["worker-abc-0001"])?;
    let own = fixture.main.join("src/abc-0001");
    fs::write(&own, "mine\n")?;
    fixture.release("worker-abc-0001")?;
    fixture.steps_to(1, "gated")?;
    fixture.notice("landing_waits")?;
    fixture.stop()?;
    fs::remove_file(own)?;
    Ok(fixture)
}

#[test]
fn recovery_repairs_gates_without_the_end_of_their_run() -> TestResult {
    let mut fixture = stopped_when_gated()?;
    fixture.lose_move(1, "READY_TO_INTEGRATE")?;
    fixture.lose("run.status", ends_the_first)?;

    finish(&mut fixture)?;

    assert_eq!(fixture.gated(1)?.len(), 1, "its gates passed already");
    Ok(())
}

/// The Run is over, and nothing else would ever move its Task.
#[test]
fn recovery_repairs_the_status_of_a_task_whose_run_is_completed() -> TestResult {
    let mut fixture = stopped_when_gated()?;
    fixture.lose_move(1, "READY_TO_INTEGRATE")?;

    finish(&mut fixture)?;

    assert_eq!(fixture.gated(1)?.len(), 1, "its gates passed already");
    Ok(())
}

#[test]
fn recovery_repairs_the_status_of_a_task_whose_gate_failed() -> TestResult {
    let mut fixture = beside_another(&["gate-abc-0001"])?;
    fixture.at("gate-abc-0001")?;
    // The gate looks for it once it goes on.
    fs::remove_file(fixture.tree(1).join("src/abc-0001"))?;
    // What the fix loop starts waits before it is told anything.
    fixture.hold("worker-abc-0001")?;
    fixture.release("gate-abc-0001")?;
    let has_failed = || Ok(fixture.moves(1)?.iter().any(|status| status == "FAILED"));
    fixture.until("it failed", has_failed)?;
    fixture.stop()?;
    fixture.lose_move(1, "FAILED")?;

    fixture.restart()?;

    fixture.until("it failed again", || {
        Ok(fixture.moves(1)?.iter().any(|status| status == "FAILED"))
    })?;
    assert_eq!(fixture.gated(1)?.len(), 1, "its gates failed already");
    assert_eq!(fixture.told(1)?.len(), 1);
    Ok(())
}

#[test]
fn recovery_repairs_a_landing_without_its_step() -> TestResult {
    let mut fixture = beside_another(&[])?;
    fixture.reaches(&task(1), "COMPLETED")?;
    let landed = fixture.steps(1, "landed")?;
    fixture.stop()?;
    fixture.lose_step(1, "landed")?;
    fixture.lose_move(1, "COMPLETED")?;

    finish(&mut fixture)?;

    let again = fixture.steps(1, "landed")?;
    assert_eq!(again[0]["sha"], landed[0]["sha"], "it lands as it did");
    Ok(())
}

/// The hub stopped within the landing, once the branch had moved: its
/// reference, its record and its lock of the index still stand.
#[test]
fn recovery_repairs_a_landing_that_stopped_within() -> TestResult {
    let mut fixture = beside_another(&[])?;
    fixture.reaches(&task(1), "COMPLETED")?;
    let landed = fixture.steps(1, "landed")?;
    fixture.stop()?;
    fixture.lose_step(1, "landed")?;
    fixture.lose_move(1, "COMPLETED")?;
    let of = |name: &str| landed[0][name].as_str().unwrap_or_default();
    let git_dir = fixture.main.join(".git");
    let lock = git_dir.join("index.lock");
    fs::write(&lock, format!("eawf land {}\n", task(1)))?;
    let work = git_dir.join("eawf-land");
    fs::create_dir_all(work.join("info"))?;
    fs::write(work.join("HEAD"), of("sha"))?;
    fs::write(
        work.join("commondir"),
        git_dir.as_os_str().as_encoded_bytes(),
    )?;
    fs::copy(git_dir.join("index"), work.join("index"))?;
    fs::write(
        work.join("record"),
        format!("abc-0001 {} {} {}\n", of("source"), of("onto"), of("sha")),
    )?;
    let reference = "refs/eawf/land/abc-0001";
    git(&fixture.main, &["update-ref", reference, of("sha")])?;

    finish(&mut fixture)?;

    assert_eq!(fixture.steps(1, "landed")?, landed, "it lands as it did");
    assert!(!lock.exists());
    assert_eq!(git(&fixture.main, &["for-each-ref", "refs/eawf"])?, "");
    Ok(())
}

#[test]
fn recovery_repairs_the_status_of_a_landed_task() -> TestResult {
    let mut fixture = beside_another(&[])?;
    fixture.reaches(&task(1), "COMPLETED")?;
    fixture.stop()?;
    fixture.lose_move(1, "COMPLETED")?;

    finish(&mut fixture)
}

/// The hub that recovers is stopped as well, after each of its records.
#[test]
fn recovery_repairs_what_a_stopped_recovery_left() -> TestResult {
    let mut fixture = beside_another(&["hook-abc-0001"])?;
    let own = fixture.main.join("src/abc-0001");
    fs::write(&own, "mine\n")?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    // This one stops with the hook at work.
    fixture.restart()?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    fixture.release("hook-abc-0001")?;
    // The Run ended before all of these, so each is a record of a recovery.
    let losses: [&dyn Fn(&Fixture) -> TestResult; 4] = [
        &|_| Ok(()),
        &|fixture| fixture.lose_step(1, "gated"),
        &|fixture| fixture.lose_step(1, "committed"),
        &|fixture| fixture.lose("commit.done", |_| true),
    ];
    for (number, loses) in losses.iter().enumerate() {
        loses(&fixture)?;
        if number > 0 {
            fixture.lose_move(1, "READY_TO_INTEGRATE")?;
        }
        fixture.restart()?;
        fixture.reaches(&task(1), "READY_TO_INTEGRATE")?;
        fixture.stop()?;
    }
    fs::remove_file(own)?;

    finish(&mut fixture)
}

/// Writes that the Task `number` went through `statuses`.
fn moves(fixture: &Fixture, number: u32, statuses: &[&str]) -> TestResult {
    for status in statuses {
        let moved = json!({"task": task(number), "status": status, "request": null});
        fixture.write(Body::TaskStatus(serde_json::from_value(moved)?))?;
    }
    Ok(())
}

#[test]
fn recovery_repairs_a_claim_without_a_run() -> TestResult {
    let mut fixture = Fixture::new(&format!("{CLAUDE}{SESSION}"), 2, &[])?;
    moves(&fixture, 1, &["CLAIMED"])?;
    fixture.stop()?;

    fixture.restart()?;

    fixture.reaches(&task(1), "PLANNED")?;
    assert!(fixture.runs()?.is_empty());
    Ok(())
}

#[test]
fn recovery_repairs_no_task_whose_earlier_step_is_missing() -> TestResult {
    let mut fixture = Fixture::new(&format!("{CLAUDE}{SESSION}"), 2, &[])?;
    let proved = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
    moves(&fixture, 1, &proved)?;
    moves(&fixture, 2, &proved)?;
    moves(&fixture, 2, &["COMPLETED"])?;
    let both = |fixture: &Fixture| {
        fixture.until("each is told", || {
            let told = fixture.notices()?;
            let of = |step: &str| told.iter().any(|(_, text)| text.contains(step));
            Ok(of("gated is missing") && of("landed is missing"))
        })
    };
    both(&fixture)?;
    let told = fixture.records("notice")?;
    for _ in 0..2 {
        fixture.stop()?;
        fixture.restart()?;
        both(&fixture)?;
    }

    let texts: Vec<String> = fixture
        .notices()?
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    for (number, step) in [(1, "gated"), (2, "landed")] {
        let said = texts
            .iter()
            .filter(|text| text.contains(&format!("{} is", task(number))))
            .collect::<Vec<_>>();
        assert_eq!(said.len(), 1, "{texts:?}");
        assert!(said[0].contains(&format!("its step {step} is missing")));
    }
    assert_eq!(fixture.records("notice")?, told, "no start tells it again");
    fixture.reaches(&task(1), "READY_TO_INTEGRATE")?;
    fixture.reaches(&task(2), "COMPLETED")
}

#[test]
fn recovery_repairs_each_task_beside_one_whose_branch_moved() -> TestResult {
    let hold = ["gate-abc-0001", "gate-abc-0002"];
    let mut fixture = Fixture::new(CLAUDE, 2, &hold)?;
    for held in hold {
        fixture.at(held)?;
    }
    fixture.stop()?;
    for held in hold {
        fixture.release(held)?;
    }
    git(
        &fixture.tree(1),
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-verify",
            "-m",
            "x",
        ],
    )?;
    let own = git(&fixture.tree(1), &["rev-parse", "HEAD"])?;

    fixture.restart()?;

    fixture.reaches(&task(1), "FAILED")?;
    fixture.reaches(&task(2), "COMPLETED")?;
    let branch = git(&fixture.tree(1), &["rev-parse", "HEAD"])?;
    assert_eq!(branch, own, "the operator's commit stays on the branch");
    let errors = fixture.records("run.error")?;
    assert!(
        errors
            .iter()
            .any(|error| error["run"] == "RUN-00000001" && error["code"] == "head_moved"),
        "{errors:?}"
    );
    assert_eq!(fixture.runs()?.len(), 2);
    Ok(())
}

/// The work has a file that its report does not name.
#[test]
fn recovery_repairs_a_task_whose_commit_is_refused_and_leaves_no_run_home() -> TestResult {
    let mut fixture = beside_another(&["hook-abc-0001"])?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    fs::write(fixture.tree(1).join("src/other"), "not listed\n")?;
    fixture.release("hook-abc-0001")?;
    fixture.release("idle-abc-0002")?;

    fixture.restart()?;

    fixture.reaches(&task(1), "FAILED")?;
    fixture.reaches(&task(2), "COMPLETED")?;
    fixture.until("no Run home is left", || Ok(fixture.homes()? == 0))
}

#[test]
fn recovery_repairs_with_the_hub_answering_while_a_gate_runs() -> TestResult {
    let mut fixture = beside_another(&["gate-abc-0001"])?;
    fixture.at("gate-abc-0001")?;
    fixture.stop()?;
    // The boot is over, and the gate runs for as long as it is held.
    fixture.restart()?;
    fixture.at("gate-abc-0001")?;

    let status = fixture
        .call("daemon.status", json!({}))
        .map_err(|error| error.to_string())?;
    assert_eq!(status["native"]["batch"]["key"], "BAT-0001", "{status}");
    fixture.reaches(&task(1), "RUNNING")?;
    let again = json!({"task": task(1), "idempotency_key": "again"});
    let answer = fixture
        .call("runtime.task.dispatch", again)
        .map_err(|error| error.to_string())?;
    assert_eq!(answer["errors"][0]["code"], "transition_guard_failed");
    assert_eq!(answer["errors"][0]["guard"], "recovering", "{answer}");

    fixture.stop()?;
    fixture.release("gate-abc-0001")?;
    finish(&mut fixture)?;
    assert_eq!(fixture.homes()?, 0, "the stopped gate left its Run home");
    Ok(())
}

/// A worker that named no session cannot go on, so another one starts.
#[test]
fn recovery_repairs_lost_work_with_its_patch_in_the_next_packet() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.tree(1).join("src/draft"), "half\n")?;
    fixture.stop()?;
    fixture.release("worker-abc-0001")?;

    fixture.restart()?;

    fixture.is_done_once(1)?;
    let told = fixture.told(1)?;
    assert_eq!(told.len(), 1, "the lost worker was told nothing yet");
    let copy = fixture
        .main
        .join(".git/worktrees/abc-0001/eawf-saved.patch");
    assert!(told[0].contains(&*copy.to_string_lossy()), "{told:?}");
    let moves: Vec<Value> = fixture
        .records("task.status")?
        .into_iter()
        .map(|moved| moved["status"].clone())
        .collect();
    assert_eq!(
        moves,
        [
            "CLAIMED",
            "RUNNING",
            "PLANNED",
            "CLAIMED",
            "RUNNING",
            "READY_TO_INTEGRATE",
            "COMPLETED"
        ]
    );
    Ok(())
}

/// The second worker is lost before it did anything.
#[test]
fn recovery_repairs_lost_work_after_a_second_restart() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.tree(1).join("src/draft"), "half\n")?;
    let copy = fixture
        .main
        .join(".git/worktrees/abc-0001/eawf-saved.patch");
    for restart in 1..=3 {
        fixture.stop()?;
        fixture.restart()?;
        fixture.at("worker-abc-0001")?;
        let given = fs::read_to_string(&copy)?;
        assert!(given.contains("+half"), "restart {restart}: {given}");
    }
    Ok(())
}

/// The gate of an audit changed a file when its hub stopped.
#[test]
fn recovery_repairs_the_worktree_of_a_stopped_audit() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["spoilt-audit-bat-0001"])?;
    fixture.says(1, &[1])?;
    fixture.at("spoilt-audit-bat-0001")?;
    fixture.stop()?;
    fixture.release("spoilt-audit-bat-0001")?;

    fixture.restart()?;

    fixture.is_done_once(1)
}

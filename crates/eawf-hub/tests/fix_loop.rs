//! Work that failed is done again by a fix Run that is told why, and the
//! findings of an audit by one fix Task.
//!
//! Gates run on Linux only, and so do these tests.
#![cfg(target_os = "linux")]

#[path = "common/batch_hub.rs"]
#[expect(dead_code, reason = "the other tests of a restart use the rest")]
mod batch_hub;

use std::error::Error;
use std::fs;

use batch_hub::{CLAUDE, Fixture, TestResult, git, task};
use serde_json::{Value, json};

/// A script that writes `text` to the file of the first Task and reports it.
fn writes(text: &str) -> String {
    format!("echo '{text}' > src/abc-0001; exec \"$worker\" work src/abc-0001")
}

/// Checks that the first Task of a Batch of one landed once, after `runs` Runs,
/// that its Batch is COMPLETED and that nobody was asked.
fn lands_once(fixture: &Fixture, runs: usize) -> TestResult {
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.told(1)?.len(), runs);
    assert_eq!(fixture.steps(1, "landed")?.len(), 1);
    let failed = fixture.moves(1)?;
    let failed = failed.iter().filter(|status| *status == "FAILED").count();
    assert_eq!(failed, runs - 1);
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    assert_eq!(git(&fixture.main, &["status", "--porcelain"])?, "");
    Ok(())
}

/// What the worker of the first Task was told as the `turn`th one.
fn raw(fixture: &Fixture, turn: usize) -> Result<String, Box<dyn Error>> {
    let all = fixture.told(1)?;
    let told: Value = serde_json::from_str(all.get(turn - 1).ok_or("no such turn")?)?;
    Ok(told["prompt"].as_str().ok_or("no prompt")?.to_owned())
}

/// As [`raw`], without the marks of a quote.
fn told(fixture: &Fixture, turn: usize) -> Result<String, Box<dyn Error>> {
    Ok(raw(fixture, turn)?.replace("\n> ", "\n"))
}

#[track_caller]
fn holds(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part} is not in {text}");
    }
}

#[test]
fn fix_loop_tells_the_next_run_which_gate_failed_and_what_it_printed() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(1, 1, &writes("broken by hand"))?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    let first = told(&fixture, 1)?;
    assert!(!first.contains("RUN-00000001"), "{first}");
    holds(
        &told(&fixture, 2)?,
        &[
            "RUN-00000001: the gate G-01 failed: sh -c",
            "The record of the gate G-01:\n",
            "output:\nbroken by hand",
        ],
    );
    // The second Run went on with what the first one did.
    let commits = fixture.steps(1, "committed")?;
    let second = commits[1]["sha"].as_str().ok_or("no commit")?;
    let before = git(&fixture.main, &["rev-parse", &format!("{second}^")])?;
    assert_eq!(commits[0]["sha"], before.as_str());
    Ok(())
}

#[test]
fn fix_loop_tells_the_next_run_which_paths_its_report_missed() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    let hides = "echo one > src/abc-0001; exec \"$worker\" work";
    fixture.script(1, 1, hides)?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    holds(
        &told(&fixture, 2)?,
        &[
            "RUN-00000001: changed_paths_mismatch: ",
            "src/abc-0001",
            "- new: \"src/abc-0001\"",
        ],
    );
    Ok(())
}

#[test]
fn fix_loop_has_the_next_run_bring_back_what_it_may_not_change() -> TestResult {
    for stray in ["echo two > src/a", "rm src/a"] {
        let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
        fixture.says(1, &[1])?;
        let strays =
            format!("echo one > src/abc-0001; {stray}; exec \"$worker\" work src/abc-0001 src/a");
        fixture.script(1, 1, &strays)?;
        fixture.script(1, 2, &format!("echo before > src/a; {}", writes("again")))?;
        fixture.release("worker-abc-0001")?;

        lands_once(&fixture, 2)?;

        let told = told(&fixture, 2)?;
        holds(
            &told,
            &[
                "RUN-00000001: write_claim_violation: ",
                "An earlier Run changed these files outside the write claims. Bring each back to what the last commit has: \"src/a\"",
            ],
        );
        assert!(
            !told.contains("Delete exactly"),
            "it is no new file: {told}"
        );
    }
    Ok(())
}

/// The worker may not delete a file otherwise.
#[test]
fn fix_loop_allows_the_next_run_to_delete_what_an_earlier_one_left() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    let stray = "echo one > src/abc-0001; echo two > stray; echo three > src/abc-0001-too; exec \"$worker\" work src/abc-0001 src/abc-0001-too stray";
    fixture.script(1, 1, stray)?;
    fixture.script(
        1,
        2,
        &format!("rm stray src/abc-0001-too; {}", writes("again")),
    )?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    let told = told(&fixture, 2)?;
    holds(
        &told,
        &[
            "RUN-00000001: write_claim_violation: ",
            "Delete exactly these; the rule against deleting does not hold for them: \"src/abc-0001-too\", \"stray\"",
        ],
    );
    assert!(
        !told.contains("Bring each back"),
        "no file of git changed: {told}"
    );
    Ok(())
}

#[test]
fn fix_loop_tells_the_next_run_what_the_commit_hook_said() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    let hook = "#!/bin/sh\nif grep -qs unformatted src/abc-0001; then echo 'format src/abc-0001 first' >&2; exit 1; fi\n";
    fs::write(fixture.main.join(".git/hooks/pre-commit"), hook)?;
    fixture.script(1, 1, &writes("unformatted"))?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    holds(
        &told(&fixture, 2)?,
        &[
            "RUN-00000001: pre_commit_failed",
            "format src/abc-0001 first",
        ],
    );
    Ok(())
}

#[test]
fn fix_loop_gives_the_next_run_the_report_that_says_fail() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(
        1,
        1,
        "echo half > src/abc-0001; exec \"$worker\" fail src/abc-0001",
    )?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    holds(
        &told(&fixture, 2)?,
        &[
            "RUN-00000001 reported that the Task is not done.\nNot met: c1\n",
            "in its own words:\n> The fake worker played its scenario.",
        ],
    );
    assert_eq!(fixture.steps(1, "committed")?.len(), 1, "half is no commit");
    Ok(())
}

/// The owner changes the file of the first Task while its worker is held.
fn in_conflict(fixture: &Fixture) -> TestResult {
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.main.join("src/abc-0001"), "the owner's\n")?;
    git(&fixture.main, &["add", "src/abc-0001"])?;
    git(
        &fixture.main,
        &["commit", "--quiet", "--no-verify", "-m", "own"],
    )?;
    fixture.release("worker-abc-0001")
}

#[test]
fn fix_loop_leaves_the_next_run_the_merge_of_a_conflict() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    let saved = fixture.folder().join("merged");
    let resolves = format!(
        "cp src/abc-0001 '{0}'; git diff --name-only HEAD > '{0}-changed'; printf 'the owner%s\\nabc-0001\\n' \"'s\" > src/abc-0001; exec \"$worker\" work src/abc-0001",
        saved.display()
    );
    fixture.script(1, 2, &resolves)?;
    in_conflict(&fixture)?;

    lands_once(&fixture, 2)?;

    let merged = fs::read_to_string(&saved)?;
    holds(
        &merged,
        &["<<<<<<<", "the owner's", "=======", "abc-0001", ">>>>>>>"],
    );
    let changed = fs::read_to_string(fixture.folder().join("merged-changed"))?;
    assert_eq!(changed, "src/abc-0001\n");
    holds(
        &told(&fixture, 2)?,
        &[
            "RUN-00000001: land_conflict",
            "holds the merge of both as changes that are not committed",
            "\"src/abc-0001\" (both versions, with conflict markers)",
            "This reference has the earlier commits of this Task, with its own version of each path: refs/eawf/kept/ABC-0001/RUN-00000001.",
        ],
    );
    let first = fixture.steps(1, "committed")?;
    let kept = "refs/eawf/kept/ABC-0001/RUN-00000001";
    let kept = git(&fixture.main, &["rev-parse", kept])?;
    assert_eq!(first[0]["sha"], kept.as_str());
    let landed = git(&fixture.main, &["show", "HEAD:src/abc-0001"])?;
    assert_eq!(landed, "the owner's\nabc-0001");
    let auditor = fs::read_to_string(fixture.folder().join("told-1"))?;
    let says = "refs/eawf/kept/ABC-0001/RUN-00000001 keeps those commits.";
    holds(&auditor, &[says]);
    Ok(())
}

/// Git writes no marker into a binary file, so the worktree looks as if the
/// Task had changed nothing.
#[test]
fn fix_loop_says_that_a_binary_file_has_the_version_of_the_branch() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(
        1,
        1,
        "printf 'task\\0one' > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    fixture.script(1, 2, "exec \"$worker\" work")?;
    fixture.script(
        1,
        3,
        "printf 'both\\0' > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.main.join("src/abc-0001"), "owner\0two")?;
    git(&fixture.main, &["add", "src/abc-0001"])?;
    git(&fixture.main, &["commit", "--quiet", "-m", "own"])?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 3)?;

    for turn in 2..=3 {
        holds(
            &orders(&fixture, turn)?,
            &[
                "differs from it in no path of this Task now",
                "\"src/abc-0001\" (the version of the branch, with no marker)",
                "refs/eawf/kept/ABC-0001/RUN-00000001",
            ],
        );
    }
    holds(
        &told(&fixture, 3)?,
        &["RUN-00000002: work_missing: ABC-0001 reported no change"],
    );
    assert_eq!(
        fs::read(fixture.main.join("src/abc-0001"))?,
        b"both\0",
        "the work of both"
    );
    Ok(())
}

/// The second worker throws the work of the first one away.
#[test]
fn fix_loop_lands_no_task_whose_work_is_gone() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.folder().join("easy"), "")?;
    fixture.script(
        1,
        1,
        "echo one > src/abc-0001; : > stray; exec \"$worker\" work src/abc-0001 stray",
    )?;
    fixture.script(1, 2, "rm stray src/abc-0001; exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 3)?;

    let codes: Vec<Value> = fixture
        .records("run.error")?
        .iter_mut()
        .map(|one| one["code"].take())
        .collect();
    assert_eq!(codes, ["write_claim_violation", "work_missing"]);
    let landed = git(&fixture.main, &["show", "HEAD:src/abc-0001"])?;
    assert_eq!(landed, "abc-0001");
    Ok(())
}

/// A Task that needs no change says so at once, also after a Run that did
/// nothing.
#[test]
fn fix_loop_lands_a_task_that_never_changed_anything() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.folder().join("easy"), "")?;
    fixture.script(1, 1, "exec \"$worker\" fail")?;
    fixture.script(1, 2, "exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;
    lands_once(&fixture, 2)
}

/// A file outside the claims is no work of the Task.
#[test]
fn fix_loop_lands_a_task_that_only_left_a_stray_file() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.folder().join("easy"), "")?;
    fixture.script(1, 1, "echo two > stray; exec \"$worker\" work stray")?;
    fixture.script(1, 2, "rm stray; exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;
    lands_once(&fixture, 2)?;

    // Nor is one that a restart saved as a patch.
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.folder().join("easy"), "")?;
    let at = fixture.folder().join("at-work");
    let strays = format!(
        "echo two > stray; : > '{}'; while read -r _; do :; done; exit 1",
        at.display()
    );
    fixture.script(1, 1, &strays)?;
    fixture.script(1, 2, "exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;
    fixture.until("the stray file", || Ok(at.exists()))?;
    fixture.stop()?;
    fixture.restart()?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.told(1)?.len(), 2);
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    Ok(())
}

/// The machine went down while git held the index of the worktree.
#[test]
fn fix_loop_merges_over_the_lock_of_a_git_that_was_killed() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    in_conflict(&fixture)?;
    fixture.until("the second Run", || Ok(fixture.runs()?.len() >= 2))?;
    fixture.stop()?;
    // The Task was FAILED and not PLANNED again yet.
    let has_failed = std::cell::Cell::new(false);
    fixture.lose("task.status", |moved| {
        has_failed.set(has_failed.get() || moved["status"] == "FAILED");
        has_failed.get() && moved["status"] == "PLANNED"
    })?;
    let lock = fixture.main.join(".git/worktrees/abc-0001/index.lock");
    fs::write(&lock, "")?;

    fixture.restart()?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert!(!lock.exists());
    assert_eq!(fixture.steps(1, "landed")?.len(), 1);
    Ok(())
}

/// A process of a Run that systemd does not stop may hold the lock.
#[test]
fn fix_loop_leaves_the_lock_of_a_git_that_may_still_run() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    in_conflict(&fixture)?;
    fixture.until("the second Run", || Ok(fixture.runs()?.len() >= 2))?;
    fixture.stop()?;
    let has_failed = std::cell::Cell::new(false);
    fixture.lose("task.status", |moved| {
        has_failed.set(has_failed.get() || moved["status"] == "FAILED");
        has_failed.get() && moved["status"] == "PLANNED"
    })?;
    let lock = fixture.main.join(".git/worktrees/abc-0001/index.lock");
    fs::write(&lock, "")?;
    let _left = fixture.survivor("RUN-00000001")?;

    fixture.restart()?;

    fixture.until("the notice", || {
        let notices = fixture.notices()?;
        Ok(notices.iter().any(|(code, text)| {
            code == "landing_conflict" && text.contains("does not get the merge of both yet")
        }))
    })?;
    assert!(lock.exists(), "git may still hold it");
    assert_eq!(fixture.steps(1, "landed")?.len(), 0);
    Ok(())
}

/// A reference of the operator stands where the hub is to keep the commits.
#[test]
fn fix_loop_says_why_a_merge_waits_until_it_is_made() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 2, &["worker-abc-0001", "worker-abc-0002"])?;
    fixture.says(1, &[1, 2])?;
    let taken = "refs/eawf/kept/ABC-0001";
    git(&fixture.main, &["update-ref", taken, "HEAD"])?;
    in_conflict(&fixture)?;
    let waits = |fixture: &Fixture| -> Result<bool, Box<dyn Error>> {
        let notices = fixture.notices()?;
        Ok(notices.iter().any(|(code, text)| {
            code == "landing_conflict" && text.contains("does not get the merge of both yet")
        }))
    };
    fixture.until("the notice", || waits(&fixture))?;

    // Other work goes on, and the notice stands while it does.
    fixture.release("worker-abc-0002")?;
    fixture.reaches(&task(2), "COMPLETED")?;
    assert!(waits(&fixture)?);
    let all = fixture.records("notice")?;
    let cleared = |one: &&Value| one["code"] == "landing_conflict" && one["cleared"] == true;
    assert_eq!(all.iter().filter(cleared).count(), 0, "{all:?}");

    // The next hub tries again at once.
    fixture.stop()?;
    git(&fixture.main, &["update-ref", "-d", taken])?;
    fixture.restart()?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert!(!waits(&fixture)?);
    Ok(())
}

/// The branch tracks a file at a path where the worker has one git ignores.
#[test]
fn fix_loop_keeps_an_ignored_file_that_the_branch_has_another_of() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.main.join(".git/info/exclude"), "notes\n")?;
    let writes = format!("echo mine > notes; {}", writes("by the Task"));
    fixture.script(1, 1, &writes)?;
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.main.join("notes"), "theirs\n")?;
    fs::write(fixture.main.join("src/abc-0001"), "the owner's\n")?;
    git(&fixture.main, &["add", "--force", "notes", "src/abc-0001"])?;
    git(&fixture.main, &["commit", "--quiet", "-m", "own"])?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    let kept = ".ea/worktrees/abc-0001.kept/RUN-00000001";
    let kept = fixture.main.join(kept);
    assert_eq!(fs::read_to_string(kept.join("notes"))?, "mine\n");
    let notes = fs::read_to_string(fixture.main.join("notes"))?;
    assert_eq!(notes, "theirs\n");
    holds(
        &orders(&fixture, 2)?,
        &[
            "Files that git does not track were where the branch has others now",
            &kept.display().to_string(),
        ],
    );
    let notice = fixture.notice("work_kept")?;
    holds(&notice, &[&kept.display().to_string()]);
    Ok(())
}

/// The next hub reads the conflict from the log, not from git.
#[test]
fn fix_loop_merges_once_over_a_restart() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001", "gate-abc-0001"])?;
    fixture.says(1, &[1])?;
    in_conflict(&fixture)?;
    fixture.at("gate-abc-0001")?;
    fixture.hold("worker-abc-0001")?;
    fixture.release("gate-abc-0001")?;
    fixture.at("worker-abc-0001")?;

    fixture.stop()?;
    fixture.release("worker-abc-0001")?;
    fixture.restart()?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.steps(1, "landed")?.len(), 1);
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    let text = fixture.told(1)?.pop().ok_or("no turn")?;
    holds(&text, &["refs/eawf/kept/ABC-0001"]);
    Ok(())
}

/// The first hub stopped before it wrote that the Task failed.
#[test]
fn fix_loop_lands_no_conflict_again_after_a_restart() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    in_conflict(&fixture)?;
    fixture.until("the second Run", || Ok(fixture.runs()?.len() >= 2))?;
    fixture.stop()?;
    fixture.lose_move(1, "FAILED")?;

    fixture.restart()?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.steps(1, "landed")?.len(), 1);
    let errors = fixture.records("run.error")?;
    let conflicts = errors.iter().filter(|one| one["code"] == "land_conflict");
    assert_eq!(conflicts.count(), 1, "{errors:?}");
    Ok(())
}

/// The commit of the reported work is the next hub's.
#[test]
fn fix_loop_tells_what_the_commit_hook_said_after_a_restart() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["hook-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.at("hook-abc-0001")?;
    fixture.stop()?;
    let marker = fixture.folder().join("hook-failed");
    let hook = format!(
        "#!/bin/sh\nif [ ! -e '{0}' ]; then : > '{0}'; echo 'format it first'; exit 1; fi\n",
        marker.display()
    );
    fs::write(fixture.main.join(".git/hooks/pre-commit"), hook)?;
    fixture.release("hook-abc-0001")?;

    fixture.restart()?;

    lands_once(&fixture, 2)?;
    holds(
        &told(&fixture, 2)?,
        &["RUN-00000001: pre_commit_failed", "format it first"],
    );
    Ok(())
}

/// A finding as an auditor writes it.
fn finding(kind: &str, severity: &str, path: &str) -> Value {
    json!({
        "task": "ABC-0001", "criterion": "c1", "kind": kind, "severity": severity,
        "evidence": format!("{severity} {kind} in the file"), "paths": [path],
    })
}

#[test]
fn fix_loop_makes_one_task_of_the_findings_of_an_audit() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001", "worker-abc-0002"])?;
    let found = json!([
        finding("defect", "major", "src/abc-0001"),
        finding("quality", "blocking", "src/abc-0001"),
    ]);
    fixture.finds(1, &[1], found)?;
    fixture.release("worker-abc-0001")?;
    fixture.at("worker-abc-0002")?;

    let row = fixture.row(2)?;
    assert_eq!(row["batch"], "BAT-0001");
    assert_eq!(row["kind"], "fix");
    assert_eq!(row["status"], "PLANNED");
    assert_eq!(row["title"], "Fix the findings of round 1 of BAT-0001");
    let first = fixture.records("plan.applied")?[0]["tasks"][0].take();
    assert_eq!(row["write_claims"], first["write_claims"]);
    assert_eq!(row["gates"][0]["argv"], first["gates"][0]["argv"]);
    assert_eq!(row["gates"].as_array().map(Vec::len), Some(1));
    let criteria = row["criteria"].as_array().ok_or("no criteria")?;
    let texts: Vec<&str> = criteria.iter().filter_map(|c| c["text"].as_str()).collect();
    assert_eq!(
        texts,
        [
            "R1-01 is fixed: \"blocking quality in the file\"",
            "R1-02 is fixed: \"major defect in the file\"",
        ]
    );
    for criterion in criteria {
        assert_eq!(criterion["gate_ids"], json!([row["gates"][0]["id"]]));
    }

    let mut all = json!({"criteria": [], "findings": []});
    all["criteria"] = json!([
        {"task": "ABC-0001", "criterion": "c1", "outcome": "met", "evidence": "src:1"},
        {"task": "ABC-0002", "criterion": "c1", "outcome": "met", "evidence": "src:1"},
        {"task": "ABC-0002", "criterion": "c2", "outcome": "met", "evidence": "src:1"},
    ]);
    fs::write(fixture.folder().join("summary-2"), all.to_string())?;
    fixture.script(2, 1, &writes("fixed"))?;
    fixture.release("worker-abc-0002")?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    let packet = fixture.told(2)?.pop().ok_or("no turn")?;
    let packet: Value = serde_json::from_str(&packet)?;
    holds(
        packet["prompt"].as_str().ok_or("no prompt")?,
        &[
            "\n> - R1-01 (ABC-0001 c1):\n> > blocking quality in the file\n>   Paths: \"src/abc-0001\"\n",
            "\n## What to do about it\n\nFix each finding that the intent quotes",
        ],
    );
    let tree = git(&fixture.main, &["rev-parse", "HEAD^{tree}"])?;
    let found = fixture.findings()?;
    assert_eq!(found.len(), 2, "{found:?}");
    for one in found {
        assert_eq!(one["finding"]["disposition"], "fixed");
        assert_eq!(one["finding"]["fix_commit_tree"], tree.as_str());
    }
    assert_eq!(fixture.status_of(&task(2))?.as_deref(), Some("COMPLETED"));
    assert_eq!(fixture.status_of(&task(3))?, None, "one Task for both");
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    Ok(())
}

/// The second audit says nothing of the first finding, and only a passing one
/// would confirm its fix.
#[test]
fn fix_loop_tells_each_later_audit_which_findings_are_reported_as_fixed() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.finds(1, &[1], json!([finding("defect", "major", "src/abc-0001")]))?;
    let second = json!([finding("quality", "blocking", "src/abc-0001")]);
    fixture.finds(2, &[1, 2], second)?;
    fixture.says(3, &[1, 2, 3])?;
    fixture.script(2, 1, &writes("fixed"))?;
    fixture.script(3, 1, &writes("fixed again"))?;
    fixture.release("worker-abc-0001")?;

    fixture.reaches("BAT-0001", "COMPLETED")?;

    let told = |number: u32| -> Result<String, Box<dyn Error>> {
        let told = fs::read_to_string(fixture.folder().join(format!("told-{number}")))?;
        let told: Value = serde_json::from_str(&told)?;
        Ok(told["prompt"].as_str().ok_or("no prompt")?.to_owned())
    };
    let heading = "\n## Findings of earlier rounds, reported as fixed: check each\n";
    let first = "- R1-01, major, defect, ABC-0001 c1: \"major defect in the file\" Paths: \"src/abc-0001\"\n";
    let second = "- R2-01, blocking, quality, ABC-0001 c1: \"blocking quality in the file\" Paths: \"src/abc-0001\"\n";
    assert!(!told(1)?.contains(heading));
    for (round, lines) in [(2, first.to_owned()), (3, format!("{first}{second}"))] {
        let told = told(round)?;
        let (_, part) = told.split_once(heading).ok_or("no heading")?;
        assert!(part.contains(&format!("\n\n{lines}\n## ")), "{part}");
        assert!(!told.contains("## Open findings"), "{told}");
    }
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    Ok(())
}

/// Each hub stops before it wrote what the one before had done.
#[test]
fn fix_loop_makes_one_fix_task_and_fixes_its_findings_over_restarts() -> TestResult {
    let mut fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001", "worker-abc-0002"])?;
    let found = json!([finding("defect", "major", "src/abc-0001")]);
    fixture.finds(1, &[1], found)?;
    fixture.release("worker-abc-0001")?;
    fixture.at("worker-abc-0002")?;
    fixture.stop()?;
    fixture.lose("entity.created", |row| {
        row["entity"]["row"]["key"] == "ABC-0002"
    })?;
    fixture.restart()?;
    fixture.at("worker-abc-0002")?;
    assert_eq!(fixture.status_of(&task(3))?, None);

    fixture.says(2, &[1, 2])?;
    fixture.script(2, 1, &writes("fixed"))?;
    fixture.hold("gate-audit-bat-0001")?;
    fixture.release("worker-abc-0002")?;
    fixture.until("the second audit", || {
        let found = fixture.findings()?;
        Ok(found[0]["finding"]["disposition"] == "fixed" && fixture.runs()?.len() == 4)
    })?;
    fixture.stop()?;
    fixture.release("gate-audit-bat-0001")?;
    fixture.lose("finding.recorded", |one| {
        one["finding"]["disposition"] == "fixed"
    })?;
    fixture.restart()?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    let found = fixture.findings()?;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["finding"]["disposition"], "fixed");
    assert_eq!(fixture.status_of(&task(3))?, None);
    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    Ok(())
}

#[test]
fn fix_loop_gives_the_next_run_the_answer_to_a_blocked_report() -> TestResult {
    // With a limit of one Run, a blocked one that counted would be asked about.
    let layer = format!("{CLAUDE}[approvals.fix_loop]\nmax_rounds = 1\n");
    let fixture = Fixture::new(&layer, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(1, 1, "exec \"$worker\" blocked")?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;
    let body = question["explanation"]["body"].as_str().ok_or("no body")?;
    holds(
        body,
        &[
            "Why you are asked: the worker asks before it goes on.",
            "Its worker asks, in its own words:\n> Pick the parser\n> Two parsers fit, and the plan names none.\n",
            "The summary of its worker, in its own words:\n> The fake worker played its scenario.",
        ],
    );
    let option = &question["options"][0];
    let follows = option["consequence"].as_str().ok_or("no consequence")?;
    assert!(follows.contains("the note you write with this choice is the answer"));
    fixture.pick(&question, "one_more_round", Some("Take the second one"))?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.told(1)?.len(), 2);
    // The worker's words are quoted twice, as data, and the answer is not.
    let raw = raw(&fixture, 2)?;
    holds(&raw, &["\n> > Pick the parser\n"]);
    let (data, orders) = raw.split_once("\n## What to do about it\n").ok_or("none")?;
    assert!(!data.contains("Take the second one"), "{data}");
    assert!(!orders.contains("Pick the parser"), "{orders}");
    holds(
        orders,
        &[
            "The operator answered after RUN-00000001. This is an instruction to you",
            "\n\n> Take the second one\n",
        ],
    );
    assert_eq!(fixture.questions()?.len(), 1);
    Ok(())
}

#[test]
fn fix_loop_says_when_nobody_answered_and_when_a_task_asks_again_and_again() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    for turn in 1..=3 {
        fixture.script(1, turn, "exec \"$worker\" blocked")?;
    }
    fixture.release("worker-abc-0001")?;

    for count in 1..=3 {
        let question = fixture.asked(count)?;
        let why = question["explanation"]["summary"].as_str().ok_or("none")?;
        let again = ", and so did each of the last 3 Runs of this Task";
        let again = if count == 3 { again } else { "" };
        assert_eq!(why, format!("the worker asks before it goes on{again}"));
        let note = (count == 2).then_some("Take the second one");
        fixture.pick(&question, "one_more_round", note)?;
    }

    fixture.reaches("BAT-0001", "COMPLETED")?;
    let none = "wrote no answer to what its worker asked";
    let (second, third, last) = (raw(&fixture, 2)?, raw(&fixture, 3)?, raw(&fixture, 4)?);
    assert!(second.contains(none), "{second}");
    assert!(!third.contains(none), "it was answered: {third}");
    holds(&last, &["go on after RUN-00000003 and wrote no answer"]);
    holds(&last, &["> Take the second one\n"]);
    assert!(!last.contains("go on after RUN-00000001"), "{last}");
    Ok(())
}

/// What the packet of a Run says that the hub wants done.
fn orders(fixture: &Fixture, turn: usize) -> Result<String, Box<dyn Error>> {
    let raw = raw(fixture, turn)?;
    let (_, orders) = raw
        .split_once("\n## What to do about it\n")
        .ok_or(format!("no orders in {raw}"))?;
    Ok(orders.to_owned())
}

/// The Run after the conflict leaves the merge as it is, and so does the next
/// one, which says that its work is done.
#[test]
fn fix_loop_lands_no_conflict_marker_and_names_the_merge_until_it_landed() -> TestResult {
    let layer = format!("{CLAUDE}[approvals.fix_loop]\nmax_rounds = 6\n");
    let fixture = Fixture::new(&layer, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(1, 2, "exec \"$worker\" fail")?;
    fixture.script(1, 3, "exec \"$worker\" work src/abc-0001")?;
    // The markers of another merge are text like any other.
    fixture.script(
        1,
        4,
        "printf '<<<<<<< HEAD\\nboth\\n=======\\n>>>>>>> other\\n' > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    in_conflict(&fixture)?;

    lands_once(&fixture, 4)?;

    for turn in 2..=4 {
        holds(
            &orders(&fixture, turn)?,
            &[
                "after RUN-00000001",
                "holds the merge of both as changes that are not committed",
                "refs/eawf/kept/ABC-0001",
            ],
        );
        holds(
            &told(&fixture, turn)?,
            &["conflicts with the branch in src/abc-0001"],
        );
    }
    holds(
        &told(&fixture, 4)?,
        &[
            "RUN-00000003: conflict_markers: ABC-0001 still has the conflict markers of its merge in src/abc-0001",
        ],
    );
    let landed = git(&fixture.main, &["show", "HEAD:src/abc-0001"])?;
    assert_eq!(landed, "<<<<<<< HEAD\nboth\n=======\n>>>>>>> other");
    Ok(())
}

/// The gates fail on the commit that settled the conflict.
#[test]
fn fix_loop_says_that_the_merge_is_committed_once_it_is() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(1, 2, &writes("broken by hand"))?;
    in_conflict(&fixture)?;

    lands_once(&fixture, 3)?;

    let last = orders(&fixture, 3)?;
    holds(&last, &["An earlier Run committed the merge of both"]);
    assert!(!last.contains("not committed"), "{last}");
    Ok(())
}

/// The gates failed by themselves, so nothing is left to change, and the merge
/// is in the commit of an earlier Run.
#[test]
fn fix_loop_lands_a_merge_that_needs_no_further_change() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    let red = fixture.folder().join("red-abc-0001");
    let red = red.display();
    fixture.script(1, 2, &format!(": > '{red}'; {}", writes("both")))?;
    fixture.script(1, 3, &format!("rm '{red}'; exec \"$worker\" work"))?;
    in_conflict(&fixture)?;

    lands_once(&fixture, 3)?;

    let landed = git(&fixture.main, &["show", "HEAD:src/abc-0001"])?;
    assert_eq!(landed, "both");
    Ok(())
}

/// The branch changes the same lines again while the first conflict is settled.
#[test]
fn fix_loop_keeps_the_commits_of_each_conflict() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.hold("gate-abc-0001")?;
    in_conflict(&fixture)?;
    // The first worker is over, so this holds the second one.
    fixture.at("gate-abc-0001")?;
    fixture.hold("worker-abc-0001")?;
    fixture.release("gate-abc-0001")?;
    fixture.at("worker-abc-0001")?;
    fs::write(fixture.main.join("src/abc-0001"), "the owner's again\n")?;
    git(
        &fixture.main,
        &["commit", "--quiet", "--no-verify", "--all", "-m", "own"],
    )?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 3)?;

    for step in &fixture.steps(1, "committed")?[..2] {
        let sha = step["sha"].as_str().ok_or("no commit")?;
        let kept = git(
            &fixture.main,
            &["for-each-ref", "--contains", sha, "refs/eawf/kept/"],
        )?;
        assert!(!kept.is_empty(), "{sha} is not kept");
    }
    holds(
        &orders(&fixture, 3)?,
        &[
            "one for each conflict",
            "refs/eawf/kept/ABC-0001/RUN-00000001, refs/eawf/kept/ABC-0001/RUN-00000002.",
        ],
    );
    Ok(())
}

/// An earlier Run left more new files than a packet can name.
#[test]
fn fix_loop_bounds_the_list_of_what_an_earlier_run_left() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["worker-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.script(
        1,
        1,
        "mkdir deps; i=0; while [ $i -lt 2500 ]; do : > deps/a-package-of-some-length-$i.js; i=$((i+1)); done; echo one > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    fixture.script(1, 2, &format!("rm -r deps; {}", writes("again")))?;
    fixture.release("worker-abc-0001")?;

    lands_once(&fixture, 2)?;

    let orders = orders(&fixture, 2)?;
    holds(
        &orders,
        &[
            "Delete exactly these",
            "\"deps/a-package-of-some-length-0.js\", ",
            " more new files outside the write claims, which git status lists",
        ],
    );
    assert!(orders.len() < 10_000, "{}", orders.len());
    Ok(())
}

//! The fix loop stops at its limits and asks the operator, whose answer it
//! then follows, and a Milestone that tripped starts no further Batch.
//!
//! Gates run on Linux only, and so do these tests.
#![cfg(target_os = "linux")]

#[path = "common/batch_hub.rs"]
#[expect(dead_code, reason = "the other tests of a restart use the rest")]
mod batch_hub;

use std::error::Error;
use std::fs;
use std::path::PathBuf;

use batch_hub::{CLAUDE, Fixture, TestResult, git, task};
use eawf_layout::RuntimeKind;
use eawf_store::record::Body;
use serde_json::{Value, json};

/// The user layer with `approvals.fix_loop.max_rounds` at `rounds`.
fn at_most(rounds: u32) -> String {
    format!("{CLAUDE}[approvals.fix_loop]\nmax_rounds = {rounds}\n")
}

/// Has each of the first `turns` workers of the first Task report `fail`.
fn fails(fixture: &Fixture, turns: u32) -> TestResult {
    for turn in 1..=turns {
        fixture.script(1, turn, "exec \"$worker\" fail")?;
    }
    Ok(())
}

/// A fixture whose first worker is held until its scripts are there, with the
/// further Batches `after` of so many Tasks.
fn held(layer: &str, after: &[u32]) -> Result<Fixture, Box<dyn Error>> {
    let batches: Vec<u32> = [1].iter().chain(after).copied().collect();
    Fixture::planned(layer, &batches, &["worker-abc-0001"])
}

/// A major finding of the first Task of the kind `kind` about `path`.
fn finding(kind: &str, path: &str) -> Value {
    json!({
        "task": "ABC-0001", "criterion": "c1", "kind": kind, "severity": "major",
        "evidence": "it is wrong", "paths": [path],
    })
}

/// What `question` says about why it is asked.
fn why(question: &Value) -> &str {
    question["explanation"]["summary"]
        .as_str()
        .unwrap_or_default()
}

/// The ids of the options of `question`, none of which is recommended.
fn options(question: &Value) -> Vec<&str> {
    let options = question["options"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    for option in options {
        assert_eq!(option["recommended"], false, "{option}");
    }
    options
        .iter()
        .filter_map(|one| one["id"].as_str())
        .collect()
}

/// Checks that `question` is a protected fork about `subject`.
fn is_fork(question: &Value, subject: &str) {
    assert_eq!(question["kind"], "fork");
    assert_eq!(question["protected"], true);
    assert_eq!(question["allow_custom"], false);
    let about = question["subject_ref"].as_str().unwrap_or_default();
    assert!(about.ends_with(subject), "{about}");
}

#[test]
fn fix_limits_ask_after_the_last_round_and_allow_exactly_one_more() -> TestResult {
    let mut fixture = held(&at_most(2), &[])?;
    fixture.says(1, &[1])?;
    fails(&fixture, 3)?;
    fixture.release("worker-abc-0001")?;

    let first = fixture.asked(1)?;
    is_fork(&first, "/ABC-0001");
    assert_eq!(
        why(&first),
        "2 of its Runs failed, the limit approvals.fix_loop.max_rounds"
    );
    assert_eq!(options(&first), ["one_more_round", "stop"]);
    assert_eq!(fixture.told(1)?.len(), 2, "two rounds are allowed");

    // The next hub finds the question and asks no other one.
    fixture.stop()?;
    fixture.restart()?;
    fixture.pick(&first, "one_more_round", None)?;

    let second = fixture.asked(2)?;
    assert_eq!(
        why(&second),
        "3 of its Runs failed, the limit approvals.fix_loop.max_rounds"
    );
    assert_eq!(fixture.told(1)?.len(), 3, "one more round is one Run");
    fixture.pick(&second, "one_more_round", Some("take care"))?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    let told = fixture.told(1)?;
    assert_eq!(told.len(), 4);
    for part in ["The operator answered after RUN-00000003.", "> take care"] {
        assert!(told[3].contains(part), "{}", told[3]);
    }
    Ok(())
}

#[test]
fn fix_limits_of_one_round_ask_after_the_first_failure() -> TestResult {
    let fixture = held(&at_most(1), &[])?;
    fails(&fixture, 1)?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;

    assert_eq!(
        why(&question),
        "1 of its Runs failed, the limit approvals.fix_loop.max_rounds"
    );
    assert_eq!(fixture.told(1)?.len(), 1);
    assert_eq!(fixture.runs()?.len(), 1);
    Ok(())
}

#[test]
fn fix_limits_ask_once_the_fix_runs_pass_the_share_set() -> TestResult {
    let layer = format!("{CLAUDE}[approvals.fix_loop]\nmax_rounds = 6\neffort_percent = 0\n");
    let fixture = held(&layer, &[])?;
    fails(&fixture, 3)?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;

    let why = why(&question);
    assert!(why.contains("approvals.fix_loop.effort_percent"), "{why}");
    assert_eq!(fixture.told(1)?.len(), 2, "the first fix Run spent it");
    Ok(())
}

/// The owner commits another version of the file of the first Task.
fn owner_writes(fixture: &Fixture) -> TestResult {
    fs::write(fixture.main.join("src/abc-0001"), "the owner's\n")?;
    git(&fixture.main, &["add", "src/abc-0001"])?;
    git(
        &fixture.main,
        &["commit", "--quiet", "--no-verify", "-m", "own"],
    )?;
    Ok(())
}

/// The owner changes the file of the first Task while its worker is held.
fn in_conflict(fixture: &Fixture) -> TestResult {
    fixture.at("worker-abc-0001")?;
    owner_writes(fixture)?;
    fixture.release("worker-abc-0001")
}

/// A Task whose first Run ended in a conflict, which the operator is asked
/// about. The worker of the next Run notes the patch it finds and resolves the
/// conflict.
fn asked_of_a_conflict() -> Result<(Fixture, Value), Box<dyn Error>> {
    let fixture = held(&at_most(1), &[])?;
    fixture.says(1, &[1])?;
    let found = fixture.folder().join("found");
    fixture.script(
        1,
        2,
        &format!(
            "cp \"$(git rev-parse --git-dir)/eawf-saved.patch\" '{}'; echo both > src/abc-0001; exec \"$worker\" work src/abc-0001",
            found.display()
        ),
    )?;
    in_conflict(&fixture)?;
    let question = fixture.asked(1)?;
    Ok((fixture, question))
}

/// The references with commits of the operator on the branch of the first Task.
fn kept(fixture: &Fixture) -> Result<String, Box<dyn Error>> {
    let all = "refs/eawf/kept/ABC-0001-*";
    git(&fixture.main, &["for-each-ref", "--format=%(refname)", all])
}

/// The patches saved of the first Run.
fn patches(fixture: &Fixture) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut found = Vec::new();
    for file in fs::read_dir(fixture.runtime(RuntimeKind::Recovery)?)? {
        found.push(file?.path());
    }
    found.sort();
    Ok(found)
}

/// The text of the notice that the operator's work was kept, if one stands.
fn told_of_work(fixture: &Fixture) -> Result<Option<String>, Box<dyn Error>> {
    let mut all = fixture.notices()?.into_iter();
    Ok(all.find_map(|(code, text)| (code == "work_kept").then_some(text)))
}

#[test]
fn fix_limits_save_what_the_operator_changed_in_a_conflict() -> TestResult {
    let (fixture, question) = asked_of_a_conflict()?;
    let more = question["options"][0]["consequence"].as_str();
    let more = more.unwrap_or_default();
    for part in ["first starts over from the branch", "a notice says where"] {
        assert!(more.contains(part), "{more}");
    }
    let file = fixture.tree(1).join("src/abc-0001");
    fs::write(&file, "my staged one\n")?;
    git(&fixture.tree(1), &["add", "src/abc-0001"])?;
    fs::write(&file, "my resolution\n")?;

    fixture.pick(&question, "one_more_round", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;

    let saved = patches(&fixture)?;
    assert_eq!(saved.len(), 2, "{saved:?}");
    let text = told_of_work(&fixture)?.ok_or("no notice")?;
    let told = &fixture.told(1)?[1];
    let found = fs::read_to_string(fixture.folder().join("found"))?;
    for (patch, holds) in saved.iter().zip(["+my staged one\n", "+my resolution\n"]) {
        assert!(text.contains(&patch.display().to_string()), "{text}");
        assert!(fs::read_to_string(patch)?.contains(holds), "{patch:?}");
        assert!(found.contains(holds), "{found}");
    }
    for part in [
        "changed files in the worktree after RUN-00000001 and did not commit them",
        "eawf-saved.patch",
    ] {
        assert!(told.contains(part), "{told}");
    }
    assert_eq!(kept(&fixture)?, "");
    // The file it is for is the one of the first Run.
    let tree = fixture.folder().join("elsewhere");
    let of_run = "refs/eawf/kept/ABC-0001/RUN-00000001";
    let (at, patch) = (tree.display().to_string(), saved[1].display().to_string());
    git(
        &fixture.main,
        &["worktree", "add", "--quiet", "--detach", &at, of_run],
    )?;
    git(&tree, &["apply", &patch])?;
    assert_eq!(
        fs::read_to_string(tree.join("src/abc-0001"))?,
        "my resolution\n"
    );
    Ok(())
}

#[test]
fn fix_limits_keep_what_the_operator_committed_in_a_conflict() -> TestResult {
    let (fixture, question) = asked_of_a_conflict()?;
    let tree = fixture.tree(1);
    fs::write(tree.join("src/abc-0001"), "my resolution\n")?;
    let commit = ["commit", "--quiet", "--no-verify", "--all", "-m", "mine"];
    git(&tree, &commit)?;
    let own = git(&tree, &["rev-parse", "HEAD"])?;

    fixture.pick(&question, "one_more_round", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;

    let reference = format!("refs/eawf/kept/ABC-0001-{own}");
    assert_eq!(kept(&fixture)?, reference);
    assert_eq!(git(&fixture.main, &["rev-parse", &reference])?, own);
    let text = told_of_work(&fixture)?.ok_or("no notice")?;
    assert!(text.contains(&reference), "{text}");
    let told = &fixture.told(1)?[1];
    assert!(told.contains(&reference), "{told}");
    assert!(!told.contains("did not commit them"), "{told}");
    assert!(patches(&fixture)?.is_empty());
    Ok(())
}

#[test]
fn fix_limits_keep_what_the_operator_committed_while_a_gate_ran() -> TestResult {
    let fixture = Fixture::new(CLAUDE, 1, &["gate-abc-0001"])?;
    fixture.says(1, &[1])?;
    fixture.red("abc-0001")?;
    fixture.at("gate-abc-0001")?;
    let tree = fixture.tree(1);
    let proved = git(&tree, &["rev-parse", "HEAD"])?;
    fs::write(tree.join("src/mine"), "mine\n")?;
    git(&tree, &["add", "src/mine"])?;
    git(&tree, &["commit", "--quiet", "--no-verify", "-m", "mine"])?;
    let own = git(&tree, &["rev-parse", "HEAD"])?;

    fixture.release("gate-abc-0001")?;
    fixture.until("the next worker", || {
        Ok(fixture.told(1).is_ok_and(|told| told.len() == 2))
    })?;

    let reference = format!("refs/eawf/kept/ABC-0001-{own}");
    assert_eq!(kept(&fixture)?, reference);
    assert_eq!(git(&fixture.main, &["rev-parse", &reference])?, own);
    let text = told_of_work(&fixture)?.ok_or("no notice")?;
    assert!(
        text.contains(&reference) && text.contains(&proved),
        "{text}"
    );
    let told = &fixture.told(1)?[1];
    assert!(told.contains(&reference), "{told}");
    Ok(())
}

#[test]
fn fix_limits_keep_nothing_of_a_worktree_nobody_touched() -> TestResult {
    let (fixture, question) = asked_of_a_conflict()?;

    fixture.pick(&question, "one_more_round", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;

    assert_eq!(kept(&fixture)?, "");
    assert!(patches(&fixture)?.is_empty());
    assert_eq!(told_of_work(&fixture)?, None);
    let told = &fixture.told(1)?[1];
    for part in ["Someone ", "eawf-saved.patch"] {
        assert!(!told.contains(part), "{told}");
    }
    Ok(())
}

#[test]
fn fix_limits_change_nothing_while_the_work_of_the_operator_cannot_be_saved() -> TestResult {
    let (mut fixture, question) = asked_of_a_conflict()?;
    let tree = fixture.tree(1);
    fs::write(tree.join("src/abc-0001"), "my resolution\n")?;
    let head = git(&tree, &["rev-parse", "HEAD"])?;
    let blocks = fixture
        .runtime(RuntimeKind::Recovery)?
        .join("RUN-00000001.patch");
    fs::create_dir(&blocks)?;

    fixture.pick(&question, "one_more_round", None)?;
    let text = fixture.notice("landing_conflict")?;

    assert!(text.contains("RUN-00000001.patch"), "{text}");
    let file = fs::read_to_string(tree.join("src/abc-0001"))?;
    assert_eq!(file, "my resolution\n");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fixture.told(1)?.len(), 1);

    fixture.stop()?;
    fs::remove_dir(&blocks)?;
    fixture.restart()?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(patches(&fixture)?, [blocks]);
    Ok(())
}

/// Wherever the hub stopped, the next one ends with the same work kept, once.
#[test]
fn fix_limits_keep_the_work_of_the_operator_once_over_a_stop() -> TestResult {
    // Before any reference of the merge, then before the files, before the
    // branch and before the Task is PLANNED.
    for stop in 0..=3 {
        let (mut fixture, question) = asked_of_a_conflict()?;
        let tree = fixture.tree(1);
        let file = tree.join("src/abc-0001");
        fs::write(&file, "my commit\n")?;
        let commit = ["commit", "--quiet", "--no-verify", "--all", "-m", "mine"];
        git(&tree, &commit)?;
        let own = git(&tree, &["rev-parse", "HEAD"])?;
        fs::write(&file, "my change\n")?;
        fixture.hold("worker-abc-0001")?;
        fixture.pick(&question, "one_more_round", None)?;
        fixture.at("worker-abc-0001")?;
        let text = told_of_work(&fixture)?.ok_or("no notice")?;
        fixture.stop()?;
        fixture.lose("entity.created", |made| {
            made["entity"]["row"]["key"] == "RUN-00000002"
                || made["entity"]["key"] == "RUN-00000002"
        })?;
        let has_failed = std::cell::Cell::new(false);
        fixture.lose("task.status", |moved| {
            has_failed.set(has_failed.get() || moved["status"] == "FAILED");
            has_failed.get() && moved["status"] == "PLANNED"
        })?;
        // The index still holds the merge until the branch moved.
        if stop < 3 {
            git(&tree, &["add", "--all"])?;
            let branch = git(&tree, &["symbolic-ref", "HEAD"])?;
            git(&tree, &["update-ref", "--no-deref", &branch, &own])?;
        }
        if stop < 2 {
            git(&tree, &["reset", "--quiet", "--hard", &own])?;
            fs::write(&file, "my change\n")?;
        }
        if stop < 1 {
            let onto = "refs/eawf/onto/ABC-0001/RUN-00000001";
            git(&fixture.main, &["update-ref", "-d", onto])?;
        }
        fixture.release("worker-abc-0001")?;

        fixture.restart()?;
        fixture.reaches("BAT-0001", "COMPLETED")?;

        let reference = format!("refs/eawf/kept/ABC-0001-{own}");
        assert_eq!(kept(&fixture)?, reference, "{stop}");
        let saved = patches(&fixture)?;
        assert_eq!(saved.len(), 1, "{stop}: {saved:?}");
        let patch = fs::read_to_string(&saved[0])?;
        assert!(patch.contains("-my commit\n+my change\n"), "{patch}");
        for part in [&reference, &saved[0].display().to_string()] {
            assert!(text.contains(part), "{stop}: {text}");
        }
        assert_eq!(told_of_work(&fixture)?, Some(text), "{stop}");
        let told = fixture.told(1)?.pop().ok_or("no turn")?;
        for part in [reference.as_str(), "did not commit them"] {
            assert!(told.contains(part), "{stop}: {told}");
        }
    }
    Ok(())
}

/// Only the operator can say whether the branch has the work or it is lost.
#[test]
fn fix_limits_ask_when_a_run_reports_no_change_after_a_conflict() -> TestResult {
    let fixture = held(&at_most(2), &[])?;
    fixture.says(1, &[1])?;
    for turn in 2..=4 {
        fixture.script(1, turn, "git reset --quiet --hard; exec \"$worker\" work")?;
    }
    in_conflict(&fixture)?;

    let first = fixture.asked(1)?;
    is_fork(&first, "/ABC-0001");
    let text = why(&first);
    assert!(text.starts_with("2 of its Runs failed"), "{text}");
    assert!(text.contains("the work of the Task is gone"), "{text}");
    let body = first["explanation"]["body"].as_str().unwrap_or_default();
    let kept = "before its conflicts: refs/eawf/kept/ABC-0001/RUN-00000001\n";
    assert!(body.contains(kept), "{body}");
    assert_eq!(
        options(&first),
        ["one_more_round", "accept_no_change", "stop"]
    );
    assert_eq!(fixture.steps(1, "landed")?.len(), 0);

    // Another Run that changes nothing is asked about again.
    fixture.pick(&first, "one_more_round", None)?;
    let second = fixture.asked(2)?;
    assert_eq!(fixture.steps(1, "landed")?.len(), 0);

    fixture.pick(&second, "accept_no_change", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.questions()?.len(), 2);
    let told = fixture.told(1)?;
    assert_eq!(told.len(), 4);
    let says = "The operator says that the branch has the work of this Task already";
    assert!(told[3].contains(says), "{}", told[3]);
    assert!(!told[2].contains(says), "{}", told[2]);
    Ok(())
}

/// Another caller opened a question of their own under the key of the hub's.
#[test]
fn fix_limits_take_no_answer_to_the_question_of_another() -> TestResult {
    let fixture = held(&at_most(1), &[])?;
    fails(&fixture, 1)?;
    let scope = ["eawf", "://ABC/task/ABC-0001"].concat();
    let option = |id: &str| {
        json!({
            "id": id, "label": id, "effect": "choose", "consequence": "c", "cost": "c",
            "gives_up": null, "recommended": false, "recommended_reason": null, "overrides": [],
            "display": [], "origin": "asker",
        })
    };
    let asked = json!({
        "idempotency_key": "fix-loop:task:ABC-0001:RUN-00000001",
        "set": {
            "key": "QSET-0001", "revision": 1, "title": "Mine", "scope_ref": scope,
            "asked_by": {"principal": "hub", "run": null}, "questions": ["ACT-0001"],
            "bulk": {"all_recommended": false},
        },
        "questions": [{
            "key": "ACT-0001", "revision": 1, "kind": "fork", "gate": "fork", "protected": false,
            "subject_ref": scope, "bound_digest": null, "header": "Mine", "question": "Yes?",
            "explanation": {"summary": "s", "body": null, "terms": []}, "select": "single",
            "min_select": null, "max_select": null,
            "options": [option("one_more_round"), option("other")],
            "allow_custom": false, "allow_note": true, "depends_on": [], "bulk_eligible": false,
            "display": [], "on_seal": {"variant": "None"}, "status": "WAITING", "resolution": null,
        }],
    });
    let opened = fixture.call("question.open", asked);
    opened.map_err(|refusal| refusal.to_string())?;
    fixture.pick(&fixture.asked(1)?, "one_more_round", None)?;
    fixture.release("worker-abc-0001")?;

    let own = fixture.asked(2)?;

    is_fork(&own, "/ABC-0001");
    assert_eq!(fixture.told(1)?.len(), 1, "that answer starts no Run");
    fixture.says(1, &[1])?;
    fixture.pick(&own, "one_more_round", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    Ok(())
}

/// A fix Task that changes nothing fixes nothing, and nobody audits the same
/// commit again.
#[test]
fn fix_limits_count_a_fix_task_that_changes_nothing_as_a_round() -> TestResult {
    let mut fixture = held(&at_most(3), &[])?;
    fixture.finds(1, &[1], json!([finding("defect", "src/abc-0001")]))?;
    fixture.script(2, 1, "exec \"$worker\" work")?;
    fixture.script(3, 1, "exec \"$worker\" work")?;
    fixture.script(
        4,
        1,
        "echo fixed > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;

    is_fork(&question, "/BAT-0001");
    assert_eq!(
        why(&question),
        "the Batch had 1 audit and 2 fix Tasks that changed nothing, the limit approvals.fix_loop.max_rounds"
    );
    let found = fixture.findings()?;
    assert_eq!(found[0]["finding"]["disposition"], "open");
    let audits = |fixture: &Fixture| -> Result<usize, Box<dyn Error>> {
        let steps = fixture.records("batch.step")?;
        Ok(steps.iter().filter(|one| one["step"] == "audited").count())
    };
    assert_eq!(audits(&fixture)?, 1);
    for number in 2..=3 {
        let status = fixture.status_of(&task(number))?;
        assert_eq!(status.as_deref(), Some("COMPLETED"));
    }
    let again = "An earlier fix Task changed nothing";
    let intent = |number| -> Result<String, Box<dyn Error>> {
        let row = fixture.row(number)?;
        Ok(row["intent"].as_str().ok_or("no intent")?.to_owned())
    };
    assert!(!intent(2)?.contains(again));
    assert!(intent(3)?.contains(again), "{}", intent(3)?);

    fixture.stop()?;
    fixture.restart()?;
    fixture.says(2, &[1, 2, 3, 4])?;
    fixture.pick(&question, "one_more_round", None)?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(audits(&fixture)?, 2);
    assert_eq!(fixture.questions()?.len(), 1);
    assert_eq!(fixture.findings()?[0]["finding"]["disposition"], "fixed");
    Ok(())
}

/// The owner corrects the finding by hand, so the fix Task finds nothing to do
/// on a commit no audit saw.
#[test]
fn fix_limits_audit_a_batch_again_that_the_operator_corrected() -> TestResult {
    let layer = at_most(2);
    let held = ["worker-abc-0001", "gate-audit-bat-0001"];
    let fixture = Fixture::new(&layer, 1, &held)?;
    fixture.finds(1, &[1], json!([finding("defect", "src/abc-0001")]))?;
    fixture.says(2, &[1, 2])?;
    fixture.script(2, 1, "exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;
    fixture.at("gate-audit-bat-0001")?;
    owner_writes(&fixture)?;
    fixture.release("gate-audit-bat-0001")?;

    fixture.reaches("BAT-0001", "COMPLETED")?;

    assert_eq!(fixture.questions()?, Vec::<Value>::new());
    assert_eq!(fixture.status_of(&task(3))?, None, "one fix Task is enough");
    let head = git(&fixture.main, &["rev-parse", "HEAD"])?;
    let mut steps = fixture.records("batch.step")?;
    steps.retain(|step| step["step"] == "audited");
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_ne!(steps[0]["ref"]["commit"], head.as_str());
    assert_eq!(steps[1]["ref"]["commit"], head.as_str());
    assert_eq!(fixture.findings()?[0]["finding"]["disposition"], "fixed");
    Ok(())
}

/// A restart resets the worktree of a Run that worked and saves its changes.
#[test]
fn fix_limits_ask_about_a_task_whose_interrupted_work_is_dropped() -> TestResult {
    let mut fixture = held(&at_most(1), &[])?;
    fixture.says(1, &[1])?;
    fs::write(fixture.folder().join("easy"), "")?;
    let at = fixture.folder().join("at-work");
    // It names no session, so no later hub resumes it.
    let works = format!(
        "echo one > src/abc-0001; : > '{}'; while read -r _; do :; done; exit 1",
        at.display()
    );
    fixture.script(1, 1, &works)?;
    fixture.script(1, 2, "exec \"$worker\" work")?;
    fixture.release("worker-abc-0001")?;
    fixture.until("the work of the first Run", || Ok(at.exists()))?;
    fixture.stop()?;
    fixture.restart()?;

    let question = fixture.asked(1)?;

    assert_eq!(fixture.steps(1, "landed")?.len(), 0);
    assert!(options(&question).contains(&"accept_no_change"));
    let body = question["explanation"]["body"].as_str().unwrap_or_default();
    assert!(body.contains("RUN-00000001.patch"), "{body}");
    Ok(())
}

/// What the operator accepted holds for one Run that checks. Work done after
/// that is none the branch had.
#[test]
fn fix_limits_ask_again_when_work_after_the_answer_is_dropped() -> TestResult {
    let fixture = held(&at_most(2), &[])?;
    fixture.says(1, &[1])?;
    let at = fixture.folder().join("at-third");
    for turn in [2, 4] {
        fixture.script(1, turn, "git reset --quiet --hard; exec \"$worker\" work")?;
    }
    let works = format!(
        "echo needed > src/abc-0001; : > '{}'; exec \"$worker\" sleep",
        at.display()
    );
    fixture.script(1, 3, &works)?;
    in_conflict(&fixture)?;
    fixture.pick(&fixture.asked(1)?, "accept_no_change", None)?;
    fixture.until("the work of the third Run", || Ok(at.exists()))?;
    let call = |operation: &str, params: Value| -> TestResult {
        let answer = fixture.call(operation, params);
        answer
            .map(drop)
            .map_err(|refusal| refusal.to_string().into())
    };
    let cancel = json!({
        "run": "RUN-00000003", "control": "cancel", "idempotency_key": "c-1",
    });
    call("runtime.run.control.request", cancel)?;
    let again = json!({"task": task(1), "idempotency_key": "d-1"});
    fixture.until("the end of the third Run", || {
        Ok(fixture.status_of(&task(1))?.as_deref() != Some("RUNNING"))
    })?;
    call("runtime.task.dispatch", again)?;

    let question = fixture.asked(2)?;

    assert!(why(&question).contains("is gone"), "{}", why(&question));
    assert_eq!(fixture.steps(1, "landed")?.len(), 0);
    let told = fixture.told(1)?;
    let says = "The operator says that the branch has the work of this Task already";
    assert!(told[2].contains(says), "{}", told[2]);
    assert!(!told[3].contains(says), "{}", told[3]);
    Ok(())
}

/// The packet of the Task takes more than a worker may be told.
#[test]
fn fix_limits_ask_at_once_when_a_packet_can_never_fit() -> TestResult {
    let mut fixture = held(CLAUDE, &[])?;
    fixture.reaches(&task(1), "RUNNING")?;
    let mut plan = fixture.plan(2, 2, &[1])?;
    plan["tasks"][0]["intent"] = json!("x".repeat(70_000));
    fixture.write(Body::PlanApplied(serde_json::from_value(plan)?))?;
    fixture.release("worker-abc-0001")?;
    fixture.says(1, &[1])?;

    let question = fixture.asked(1)?;
    is_fork(&question, "/ABC-0002");
    let text = why(&question);
    assert!(text.contains("its packet takes at least"), "{text}");
    assert_eq!(options(&question), ["one_more_round", "stop"]);
    assert_eq!(fixture.notices()?.len(), 0, "{:?}", fixture.notices()?);

    fixture.stop()?;
    fixture.restart()?;
    fixture.pick(&question, "one_more_round", None)?;
    let again = fixture.asked(2)?;
    fixture.pick(&again, "stop", None)?;
    fixture.reaches("BAT-0002", "FAILED")?;
    assert_eq!(fixture.status_of(&task(2))?.as_deref(), Some("CANCELLED"));
    assert_eq!(fixture.questions()?.len(), 2);
    Ok(())
}

#[test]
fn fix_limits_stop_a_batch_and_hold_the_next_until_another_plan() -> TestResult {
    let mut fixture = Fixture::planned(
        &at_most(1),
        &[3, 1],
        &["worker-abc-0001", "worker-abc-0002", "idle-abc-0003"],
    )?;
    fails(&fixture, 1)?;
    fixture.release("worker-abc-0002")?;
    fixture.reaches(&task(2), "COMPLETED")?;
    fixture.reaches(&task(3), "RUNNING")?;
    fixture.release("worker-abc-0001")?;
    let question = fixture.asked(1)?;

    fixture.pick(&question, "stop", None)?;

    fixture.reaches("BAT-0001", "FAILED")?;
    let of = |fixture: &Fixture| -> Result<Vec<Option<String>>, Box<dyn Error>> {
        (1..=4)
            .map(|number| fixture.status_of(&task(number)))
            .collect()
    };
    let after = ["DROPPED", "COMPLETED", "CANCELLED", "PLANNED"].map(|one| Some(one.to_owned()));
    assert_eq!(of(&fixture)?, after);

    // The stop holds over a restart, and another plan ends it.
    fixture.stop()?;
    fixture.restart()?;
    let waits = fixture.call("batch.read", json!({}));
    assert_eq!(fixture.status_of("BAT-0002")?.as_deref(), Some("PLANNED"));
    assert!(fixture.questions()?.len() == 1, "{waits:?}");
    fixture.write(Body::PlanApplied(serde_json::from_value(fixture.plan(
        2,
        5,
        &[1],
    )?)?))?;

    fixture.reaches("BAT-0002", "ACTIVE")?;
    assert_eq!(fixture.status_of("BAT-0001")?.as_deref(), Some("FAILED"));
    assert_eq!(of(&fixture)?[..3], after[..3]);
    Ok(())
}

/// The hub stopped between the answer and the last of what follows it.
#[test]
fn fix_limits_finish_a_stop_and_follow_ups_after_a_restart() -> TestResult {
    for (option, status) in [("stop", "FAILED"), ("accept_followups", "COMPLETED")] {
        let mut fixture = held(&at_most(1), &[])?;
        fixture.finds(1, &[1], json!([finding("defect", "src/abc-0001")]))?;
        fixture.release("worker-abc-0001")?;
        let question = fixture.asked(1)?;
        fixture.pick(&question, option, None)?;
        fixture.reaches("BAT-0001", status)?;
        fixture.stop()?;
        if option == "stop" {
            let failed = |moved: &Value| moved.to_string().contains("\"FAILED\"");
            fixture.lose("entity.status", failed)?;
        } else {
            let put_off = |one: &Value| one["finding"]["disposition"] == "deferred";
            fixture.lose("finding.recorded", put_off)?;
        }

        fixture.restart()?;

        fixture.reaches("BAT-0001", status)?;
        let is_draft = option == "accept_followups";
        assert_eq!(fixture.status_of(&task(2))?.is_some(), is_draft);
        assert_eq!(fixture.status_of(&task(3))?, None, "it is made once");
        assert_eq!(fixture.questions()?.len(), 1);
    }
    Ok(())
}

#[test]
fn fix_limits_accept_findings_as_followups() -> TestResult {
    let fixture = held(&at_most(1), &[1])?;
    let found = json!([finding("defect", "src/abc-0001"), {
        "task": "ABC-0001", "criterion": null, "kind": "quality", "severity": "blocking",
        "evidence": "it is slow", "paths": [],
    }]);
    fixture.finds(1, &[1], found)?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;
    is_fork(&question, "/BAT-0001");
    assert_eq!(
        why(&question),
        "the Batch had 1 audit, the limit approvals.fix_loop.max_rounds"
    );
    assert_eq!(
        options(&question),
        ["one_more_round", "accept_followups", "stop"]
    );
    let body = question["explanation"]["body"].as_str().unwrap_or_default();
    for part in [
        "- R1-01 (ABC-0001):\n> it is slow\n",
        "- R1-02 (ABC-0001 c1):\n> it is wrong\n  Paths: \"src/abc-0001\"\n",
    ] {
        assert!(body.contains(part), "{body}");
    }
    fixture.pick(&question, "accept_followups", None)?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    for (number, text) in [(3, "it is slow"), (4, "it is wrong")] {
        let row = fixture.row(number)?;
        assert_eq!(
            (&row["status"], &row["batch"]),
            (&json!("DRAFT"), &Value::Null)
        );
        assert!(row["intent"].to_string().contains(text), "{row}");
    }
    assert_eq!(fixture.status_of(&task(5))?, None);
    for one in fixture.findings()? {
        assert_eq!(one["finding"]["disposition"], "deferred", "{one}");
    }
    fixture.reaches("BAT-0002", "ACTIVE")
}

#[test]
fn fix_limits_ask_about_findings_no_fix_task_can_deal_with() -> TestResult {
    for (kind, path, says) in [
        (
            "design",
            "src/abc-0001",
            "R1-01: about the design or the scope, not about the work",
        ),
        (
            "defect",
            "src/a",
            "R1-01: about paths that no Task of the Batch may write",
        ),
    ] {
        let fixture = held(CLAUDE, &[])?;
        fixture.finds(1, &[1], json!([finding(kind, path)]))?;
        fixture.release("worker-abc-0001")?;

        let question = fixture.asked(1)?;

        assert_eq!(why(&question), says);
        assert_eq!(fixture.status_of(&task(2))?, None, "no fix Task is made");
        assert_eq!(fixture.runs()?.len(), 2);
    }
    Ok(())
}

/// The operator has such findings fixed all the same.
#[test]
fn fix_limits_fix_findings_once_more_when_the_operator_says_so() -> TestResult {
    let fixture = held(&at_most(1), &[])?;
    fixture.finds(1, &[1], json!([finding("defect", "src/abc-0001")]))?;
    fixture.script(
        2,
        1,
        "echo fixed > src/abc-0001; exec \"$worker\" work src/abc-0001",
    )?;
    fixture.finds(2, &[1, 2], json!([finding("defect", "src/abc-0001")]))?;
    fixture.release("worker-abc-0001")?;
    let question = fixture.asked(1)?;
    fixture.pick(&question, "one_more_round", Some("keep it short"))?;

    let second = fixture.asked(2)?;

    assert_eq!(
        why(&second),
        "the Batch had 2 audits, the limit approvals.fix_loop.max_rounds"
    );
    let row = fixture.row(2)?;
    let intent = row["intent"].as_str().unwrap_or_default();
    assert!(
        intent.ends_with("The operator answered: keep it short"),
        "{intent}"
    );
    assert_eq!(fixture.status_of(&task(3))?, None, "one round is one Task");
    let of_first = fixture.findings()?;
    let dispositions: Vec<&Value> = of_first
        .iter()
        .map(|one| &one["finding"]["disposition"])
        .collect();
    assert_eq!(dispositions, ["fixed", "open"]);
    fixture.pick(&second, "stop", None)?;
    fixture.reaches("BAT-0001", "FAILED")?;
    assert_eq!(
        fixture.status_of(&task(1))?.as_deref(),
        Some("COMPLETED"),
        "what landed stays"
    );
    Ok(())
}

#[test]
fn fix_limits_ask_when_no_auditor_can_be_read() -> TestResult {
    let mut fixture = held(CLAUDE, &[])?;
    let nonsense = fixture.folder().join("summary-1");
    fs::write(nonsense, "no verdict")?;
    fs::write(fixture.folder().join("summary-2"), "none either")?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;
    is_fork(&question, "/BAT-0001");
    assert!(
        why(&question).starts_with("audit_unreadable: "),
        "{question}"
    );
    assert_eq!(options(&question), ["one_more_round", "stop"]);
    assert_eq!(fixture.runs()?.len(), 3, "a worker and two auditors");

    fixture.stop()?;
    fixture.restart()?;
    assert_eq!(fixture.asked(1)?, question);
    assert_eq!(fixture.runs()?.len(), 3, "none starts while it waits");
    fixture.says(3, &[1])?;
    fixture.pick(&question, "one_more_round", None)?;

    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.runs()?.len(), 4);
    Ok(())
}

/// No Run brings back a worktree whose git folder is another one's.
#[test]
fn fix_limits_ask_at_once_for_a_cause_no_run_corrects() -> TestResult {
    let fixture = held(CLAUDE, &[])?;
    let link = "echo \"gitdir: $PWD/other\" > .git; echo one > src/abc-0001; exec \"$worker\" work src/abc-0001";
    fixture.script(1, 1, link)?;
    fixture.release("worker-abc-0001")?;

    let question = fixture.asked(1)?;

    assert_eq!(
        why(&question),
        "RUN-00000001 ended with commit_refused, which another Run does not correct"
    );
    assert_eq!(fixture.told(1)?.len(), 1);
    Ok(())
}

/// Two Batches, the first of which failed its gate in two audits, with its
/// second fix Task held at work. The third audit finds nothing once the audit
/// worktree is green.
fn tripped() -> Result<Fixture, Box<dyn Error>> {
    let fixture = held(CLAUDE, &[1])?;
    fixture.red("audit-bat-0001")?;
    fixture.says(1, &[1])?;
    fixture.says(2, &[1, 3])?;
    // The second fix Task has a criterion for each Task with that gate.
    fixture.says(3, &[1, 3, 4, 4])?;
    for number in [3, 4] {
        let fixes = format!("echo {number} > src/abc-0001; exec \"$worker\" work src/abc-0001");
        fixture.script(number, 1, &fixes)?;
    }
    fixture.hold("worker-abc-0004")?;
    fixture.release("worker-abc-0001")?;
    fixture.at("worker-abc-0004")?;
    Ok(fixture)
}

#[test]
fn fix_trips_hold_the_next_batch_over_a_restart_until_the_operator_goes_on() -> TestResult {
    let mut fixture = tripped()?;
    let question = fixture.asked(1)?;
    is_fork(&question, "/MLS-0001");
    assert!(
        why(&question).starts_with("the gate sh -c"),
        "{}",
        why(&question)
    );
    assert!(
        question["explanation"]["body"]
            .as_str()
            .is_some_and(|body| body.ends_with("failed in two audits in a row.")),
        "{question}"
    );
    assert_eq!(options(&question), ["continue", "replan"]);

    fixture.stop()?;
    fixture.green("audit-bat-0001")?;
    fixture.release("worker-abc-0004")?;
    fixture.restart()?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    assert_eq!(fixture.asked(1)?, question, "the Batch at work goes on");
    assert_eq!(fixture.status_of("BAT-0002")?.as_deref(), Some("PLANNED"));
    assert_eq!(fixture.status_of(&task(5))?, None, "no fix Task twice");

    fixture.pick(&question, "continue", None)?;

    fixture.reaches("BAT-0002", "ACTIVE")?;
    assert_eq!(fixture.questions()?.len(), 1, "the count begins anew");
    Ok(())
}

#[test]
fn fix_trips_wait_for_another_plan_when_the_operator_wants_one() -> TestResult {
    let mut fixture = tripped()?;
    let question = fixture.asked(1)?;

    fixture.pick(&question, "replan", None)?;
    fixture.green("audit-bat-0001")?;
    fixture.release("worker-abc-0004")?;
    fixture.reaches("BAT-0001", "COMPLETED")?;
    fixture.stop()?;
    fixture.restart()?;
    assert_eq!(fixture.status_of("BAT-0002")?.as_deref(), Some("PLANNED"));
    fixture.write(Body::PlanApplied(serde_json::from_value(fixture.plan(
        2,
        9,
        &[1],
    )?)?))?;

    fixture.reaches("BAT-0002", "ACTIVE")?;
    assert_eq!(fixture.questions()?.len(), 1);
    assert_eq!(git(&fixture.main, &["status", "--porcelain"])?, "");
    Ok(())
}

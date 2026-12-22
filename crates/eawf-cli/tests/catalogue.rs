//! The verb catalogue, usage errors, help text and payload examples of the
//! built `eawf` binary, checked against the verb table in `data/`.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::process::{Command, Output};

use eawf_model::operations::OPERATIONS;
use eawf_model::plan::{self, SubmitPlanParams};
use eawf_model::question::QuestionSet;
use serde_json::Value;

const VERBS_TSV: &str = include_str!("../data/verbs.tsv");
const OPERATIONS_TSV: &str = include_str!("../data/operations.tsv");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The nine keys of a catalogue record.
const RECORD_KEYS: [&str; 9] = [
    "args",
    "example",
    "flags",
    "group",
    "mutating",
    "operation",
    "payload",
    "summary",
    "verb",
];

/// Runs `eawf` with `args` in an empty folder, so no repository, hub or
/// file is near.
#[expect(
    clippy::unwrap_used,
    reason = "a binary that cannot start fails the test"
)]
fn eawf_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_eawf"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "a folder that cannot be made fails the test"
)]
fn eawf(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    eawf_in(dir.path(), args)
}

#[expect(
    clippy::unwrap_used,
    reason = "output that is not UTF-8 fails the test"
)]
fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "output that is not UTF-8 fails the test"
)]
fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "output that is not one JSON document fails the test"
)]
fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

/// One row of the verb table, every column by its header name.
#[expect(
    clippy::unwrap_used,
    reason = "a verb table without a header fails the test"
)]
fn table() -> Vec<HashMap<&'static str, &'static str>> {
    let mut lines = VERBS_TSV.lines();
    let header: Vec<&str> = lines.next().unwrap().split('\t').collect();
    lines
        .map(|line| header.iter().copied().zip(line.split('\t')).collect())
        .collect()
}

fn current_rows() -> Vec<HashMap<&'static str, &'static str>> {
    table()
        .into_iter()
        .filter(|row| row["family"] == "current")
        .collect()
}

/// The operation names of `data/operations.tsv`.
#[expect(clippy::unwrap_used, reason = "an empty operation row fails the test")]
fn operations() -> BTreeSet<&'static str> {
    OPERATIONS_TSV
        .lines()
        .skip(1)
        .map(|line| line.split('\t').next().unwrap())
        .collect()
}

/// The records of `eawf verbs --json`.
#[expect(
    clippy::unwrap_used,
    reason = "a catalogue without a record list fails the test"
)]
fn records() -> Vec<Value> {
    let output = eawf(&["verbs", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["operation"], "verbs");
    document["result"].as_array().unwrap().clone()
}

#[expect(clippy::unwrap_used, reason = "a record without a verb fails the test")]
fn by_verb(records: &[Value]) -> HashMap<String, Value> {
    records
        .iter()
        .map(|record| (record["verb"].as_str().unwrap().to_owned(), record.clone()))
        .collect()
}

#[expect(
    clippy::unwrap_used,
    reason = "a record without flag names fails the test"
)]
fn flag_names(record: &Value) -> BTreeSet<String> {
    record["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The global flags, which every verb takes.
const GLOBAL_FLAGS: [&str; 6] = [
    "--json",
    "--plain",
    "--no-input",
    "--workspace",
    "--instance",
    "--quiet",
];

/// Returns every `--flag` word of `text` that is neither one of `known`
/// nor a global flag.
fn unknown_flags(text: &str, known: &BTreeSet<String>) -> Vec<String> {
    let mut unknown = Vec::new();
    for (at, _) in text.match_indices("--") {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '-') {
            continue;
        }
        let name: String = text[at + 2..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if name.is_empty() {
            continue;
        }
        let flag = format!("--{name}");
        if !known.contains(&flag) && !GLOBAL_FLAGS.contains(&flag.as_str()) {
            unknown.push(flag);
        }
    }
    unknown
}

/// One encoded item of the table's `args` or `flags` column: the name,
/// the value after `=` and the required mark.
fn item(encoded: &str) -> (String, String, bool) {
    let required = encoded.ends_with('!');
    let body = &encoded[..encoded.len() - 1];
    let (name, value) = body.split_once('=').unwrap_or((body, ""));
    (
        name.trim_end_matches("...").to_owned(),
        value.to_owned(),
        required,
    )
}

fn items(column: &str) -> impl Iterator<Item = (String, String, bool)> + '_ {
    column
        .split(';')
        .filter(|encoded| !encoded.is_empty())
        .map(item)
}

#[test]
fn verb_catalogue_holds_exactly_the_149_verbs_of_the_table() {
    let records = records();
    let listed: Vec<&str> = records
        .iter()
        .map(|r| r["verb"].as_str().unwrap())
        .collect();
    let unique: BTreeSet<&str> = listed.iter().copied().collect();
    assert_eq!(listed.len(), 149);
    assert_eq!(unique.len(), 149, "a verb is listed twice");
    let table: BTreeSet<&str> = current_rows().iter().map(|row| row["verb"]).collect();
    assert_eq!(table.len(), 149);
    assert_eq!(unique, table);
}

#[test]
fn verb_catalogue_records_have_the_nine_keys() {
    for record in records() {
        let keys: Vec<&str> = record
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, RECORD_KEYS, "{record}");
        let verb = record["verb"].as_str().unwrap();
        assert_eq!(record["group"], verb.split(' ').next().unwrap(), "{verb}");
        assert!(!record["summary"].as_str().unwrap().is_empty(), "{verb}");
        for arg in record["args"].as_array().unwrap() {
            let keys: Vec<&str> = arg
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, ["name", "required"], "{verb}");
        }
        for flag in record["flags"].as_array().unwrap() {
            let keys: Vec<&str> = flag
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                ["default", "name", "required", "type", "values"],
                "{verb}"
            );
            assert!(["bool", "path", "string"].contains(&flag["type"].as_str().unwrap()));
        }
        assert!(record["mutating"].is_boolean(), "{verb}");
        let payload = &record["payload"];
        assert!(
            payload.is_null() || payload["flag"] == "--from-spec",
            "{verb}: {payload}"
        );
    }
}

#[test]
fn verb_catalogue_operations_are_local_or_indexed_and_equal_the_table() {
    let operations = operations();
    let index: BTreeSet<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
    assert_eq!(
        operations, index,
        "data/operations.tsv differs from the operation index"
    );
    let records = by_verb(&records());
    for row in current_rows() {
        let record = &records[row["verb"]];
        let operation = record["operation"].as_str().unwrap();
        assert!(
            operation == "local" || operations.contains(operation),
            "{}: {operation}",
            row["verb"]
        );
        assert_eq!(operation, row["operation"], "{}", row["verb"]);
        assert_eq!(
            record["mutating"],
            row["mutating"] == "yes",
            "{}",
            row["verb"]
        );
        let payload = if row["payload"].is_empty() {
            Value::Null
        } else {
            serde_json::json!({"flag": "--from-spec", "type": row["payload"]})
        };
        assert_eq!(record["payload"], payload, "{}", row["verb"]);
    }
    assert_eq!(records["task show"]["operation"], "entity.show");
    assert_eq!(records["release list"]["operation"], "entity.list");
    assert_eq!(records["run list"]["operation"], "projection.read");
    assert_eq!(records["question show"]["operation"], "question.read");
    assert_eq!(records["status"]["operation"], "daemon.status");
}

#[test]
fn verb_catalogue_holds_the_arguments_and_flags_of_the_table() {
    let records = by_verb(&records());
    for row in current_rows() {
        let verb = row["verb"];
        let record = &records[verb];
        let args = record["args"].as_array().unwrap();
        for (name, _, required) in items(row["args"]) {
            let arg = args.iter().find(|arg| arg["name"] == name.as_str());
            assert!(arg.is_some(), "{verb}: no argument {name}");
            assert_eq!(arg.unwrap()["required"], required, "{verb} {name}");
        }
        let flags = record["flags"].as_array().unwrap();
        for (name, value, required) in items(row["flags"]) {
            let flag = flags.iter().find(|flag| flag["name"] == name.as_str());
            assert!(flag.is_some(), "{verb}: no flag {name}");
            let flag = flag.unwrap();
            assert_eq!(flag["required"], required, "{verb} {name}");
            if value.is_empty() {
                assert_eq!(flag["type"], "bool", "{verb} {name}");
            } else if value.contains('<') {
                assert_ne!(flag["type"], "bool", "{verb} {name}");
                assert!(flag["values"].is_null(), "{verb} {name}");
            } else {
                let values: Vec<&str> = value.split('|').collect();
                assert_eq!(flag["values"], serde_json::json!(values), "{verb} {name}");
            }
        }
    }
}

#[test]
fn verb_catalogue_examples_name_their_verb_and_only_its_flags() {
    for record in records() {
        let verb = record["verb"].as_str().unwrap();
        let example = record["example"].as_str().unwrap();
        assert!(
            example == format!("eawf {verb}") || example.starts_with(&format!("eawf {verb} ")),
            "{verb}: {example}"
        );
        assert_eq!(
            unknown_flags(example, &flag_names(&record)),
            Vec::<String>::new(),
            "{verb}"
        );
        if !record["payload"].is_null() {
            assert!(example.contains(" --from-spec "), "{verb}: {example}");
        }
    }
}

#[test]
fn verb_catalogue_filters_by_group_and_verb() {
    let output = eawf(&["verbs", "task", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let verbs: Vec<String> = json(&output)["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["verb"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        verbs,
        [
            "task create",
            "task show",
            "task list",
            "task edit",
            "task prove"
        ]
    );

    let output = eawf(&["verbs", "workspace", "member", "add", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(json(&output)["result"]["verb"], "workspace member add");

    let output = eawf(&["verbs", "doctor", "--json"]);
    let verbs = json(&output)["result"].as_array().unwrap().len();
    assert_eq!(verbs, 2, "doctor and doctor hooks");
}

#[test]
fn verb_catalogue_refuses_an_unknown_group_or_verb_with_valid_values() {
    for args in [
        ["verbs", "nope", "--json"].as_slice(),
        &["verbs", "task", "nope", "--json"],
    ] {
        let output = eawf(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let error = &json(&output)["errors"][0];
        assert_eq!(error["code"], "usage_error");
        assert!(
            error["remediation"]
                .as_str()
                .unwrap()
                .starts_with("valid values: "),
            "{error}"
        );
    }
}

#[test]
fn verb_catalogue_text_prints_one_usage_line_and_summary_per_verb() {
    let output = eawf(&["verbs"]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    let usage: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("eawf "))
        .collect();
    assert_eq!(usage.len(), 149);
    assert_eq!(text.lines().count(), 298);
    assert!(usage.contains(&"eawf batch edit <BAT> --to <STATUS> [--idempotency-key <key>]"));
}

#[test]
fn usage_errors_replaced_verb_hints_its_replacement() {
    let output = eawf(&["milestone", "open-review"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let text = stderr(&output);
    assert!(
        text.lines()
            .any(|line| line == "hint: replaced by eawf ship open"),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line == "exit_code: 1 (USER_ERROR)"),
        "{text}"
    );

    let output = eawf(&["milestone", "open-review", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "");
    let document = json(&output);
    assert_eq!(document["status"], "refused");
    assert_eq!(document["exit_name"], "USER_ERROR");
    let errors = document["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["code"], "usage_error");
    assert_eq!(errors[0]["entity_ref"], "open-review");
}

#[test]
fn usage_errors_every_merged_renamed_replaced_or_dropped_verb_prints_its_remediation() {
    let current: BTreeSet<&str> = current_rows().iter().map(|row| row["verb"]).collect();
    let refused: Vec<_> = table()
        .into_iter()
        .filter(|row| row["family"] == "legacy" && !current.contains(row["verb"]))
        .collect();
    // 50 merged, 130 dropped and 6 renamed rows, less the two dropped
    // memory paths a current verb serves.
    assert_eq!(refused.len(), 184);
    for row in refused {
        let mut args: Vec<&str> = row["verb"].split(' ').collect();
        args.push("--json");
        let output = eawf(&args);
        assert_eq!(output.status.code(), Some(1), "{}", row["verb"]);
        let error = &json(&output)["errors"][0];
        assert_eq!(error["code"], "usage_error", "{}", row["verb"]);
        assert_eq!(error["remediation"], row["remediation"], "{}", row["verb"]);
        assert!(!row["remediation"].is_empty());
    }
}

#[test]
fn usage_errors_take_the_longest_legacy_path_before_a_positional_argument() {
    let output = eawf(&["cc", "statusline", "prewarm", "--json"]);
    let error = &json(&output)["errors"][0];
    assert_eq!(error["message"], "unknown command: cc statusline prewarm");
    assert!(
        error["remediation"]
            .as_str()
            .unwrap()
            .starts_with("dropped in 0.1.0: ")
    );

    let output = eawf(&["release", "preflight", "--json"]);
    assert_eq!(
        json(&output)["errors"][0]["remediation"],
        "replaced by eawf release"
    );

    let output = eawf(&["release", "0.1.0", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let error = &json(&output)["errors"][0];
    assert_eq!(
        error["remediation"],
        format!("not built in {VERSION}; planned for 0.1.0-dev.6")
    );
}

#[test]
fn usage_errors_unknown_flag_hints_the_near_flag() {
    let output = eawf(&["task", "list", "--jsno"]);
    assert_eq!(output.status.code(), Some(1));
    let text = stderr(&output);
    let hint = text
        .lines()
        .find(|line| line.starts_with("hint: "))
        .unwrap();
    assert!(hint.contains("--json"), "{text}");

    let output = eawf(&["task", "list", "--jsno", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let error = &json(&output)["errors"][0];
    assert_eq!(error["code"], "usage_error");
    assert_eq!(error["entity_ref"], "--jsno");
}

#[test]
fn usage_errors_value_outside_a_closed_set_lists_valid_values() {
    let output = eawf(&["question", "show", "QSET-0007", "--render", "nope"]);
    assert_eq!(output.status.code(), Some(1));
    let text = stderr(&output);
    let hint = text
        .lines()
        .find(|line| line.starts_with("hint: "))
        .unwrap();
    assert!(hint.starts_with("hint: valid values:"), "{text}");
    assert!(hint.contains("claude-ask"), "{text}");
}

#[test]
fn usage_errors_task_without_actor() {
    let output = eawf(&[
        "runtime",
        "certify",
        "claude-code",
        "--task",
        "ABC-0042",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let error = &json(&output)["errors"][0];
    assert_eq!(error["code"], "usage_error");
    assert_eq!(error["entity_ref"], "--actor");

    // With both flags the command line parses and reaches the verb.
    let output = eawf(&[
        "runtime",
        "certify",
        "claude-code",
        "--task",
        "ABC-0042",
        "--actor",
        "OP-0001",
        "--json",
    ]);
    let error = &json(&output)["errors"][0];
    assert!(
        error["remediation"]
            .as_str()
            .unwrap()
            .starts_with("not built in ")
    );
}

#[test]
fn usage_errors_unbuilt_verb_names_its_planned_release() {
    let output = eawf(&["memory", "list", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let document = json(&output);
    assert_eq!(document["operation"], "memory list");
    let error = &document["errors"][0];
    assert_eq!(error["code"], "usage_error");
    assert_eq!(
        error["remediation"],
        format!("not built in {VERSION}; planned for 0.1.0-dev.5")
    );
}

const DEV4: &str = "0.1.0-dev.4";
const DEV5: &str = "0.1.0-dev.5";
const DEV6: &str = "0.1.0-dev.6";

/// A command line reaching the refusal of every verb, flag and argument
/// this build parses but does not run, with the release it names.
const UNBUILT: [(&[&str], &str); 83] = [
    (&["run", "report"], DEV4),
    (&["run", "cancel"], DEV4),
    (&["run", "dispatch"], DEV4),
    (&["runtime", "certify", "claude-code"], DEV4),
    (&["setup"], DEV4),
    (&["milestone", "purge", "MLS-0001"], DEV5),
    (&["batch", "create"], DEV5),
    (&["batch", "squash"], DEV5),
    (&["batch", "rebind"], DEV5),
    (&["batch", "rebind-rewritten"], DEV5),
    (&["batch", "integrate"], DEV5),
    (&["batch", "close-landed"], DEV5),
    (&["task", "prove"], DEV5),
    (&["task", "list", "--status", "PLANNED"], DEV5),
    (&["question", "reply", "QSET-0001"], DEV5),
    (&["repository", "create"], DEV5),
    (&["hook", "dispatch"], DEV5),
    (&["plugin", "install"], DEV5),
    (&["plugin", "doctor"], DEV5),
    (&["plugin", "package"], DEV5),
    (&["plugin", "sync"], DEV5),
    (&["skill", "list"], DEV5),
    (&["skill", "check-report"], DEV5),
    (&["session", "bind"], DEV5),
    (&["doctor", "hooks"], DEV5),
    (&["sync"], DEV5),
    (&["research", "check"], DEV5),
    (&["local", "gc"], DEV5),
    (&["local", "tidy"], DEV5),
    (&["paths", "local"], DEV5),
    (&["worktree", "gc"], DEV5),
    (&["worktree", "create"], DEV5),
    (&["worktree", "list"], DEV5),
    (&["worktree", "land", "ABC-0001"], DEV5),
    (&["worktree", "adopt", "p"], DEV5),
    (&["worktree", "resolve", "n"], DEV5),
    (&["git", "commit"], DEV5),
    (&["git", "cherry-pick"], DEV5),
    (&["git", "push"], DEV5),
    (&["rules", "list"], DEV5),
    (&["rules", "show", "r"], DEV5),
    (&["rules", "add"], DEV5),
    (&["rules", "edit", "r"], DEV5),
    (&["rules", "disable", "r"], DEV5),
    (&["rules", "remove", "r"], DEV5),
    (&["rules", "check"], DEV5),
    (&["rules", "diff"], DEV5),
    (&["rules", "enable", "r"], DEV5),
    (&["memory", "list"], DEV5),
    (&["memory", "show", "N"], DEV5),
    (&["memory", "add"], DEV5),
    (&["memory", "edit", "N"], DEV5),
    (&["memory", "retire", "N"], DEV5),
    (&["memory", "review"], DEV5),
    (&["memory", "import"], DEV5),
    (&["ask"], DEV5),
    (&["dispatch", "next"], DEV5),
    (&["mcp"], DEV5),
    (&["wait"], DEV5),
    (&["store", "redact-content"], DEV5),
    (&["hub", "logs", "--tail", "5"], DEV5),
    (&["validate", "state.json"], DEV5),
    (&["schema", "dump", "--schema-only"], DEV5),
    (&["help", "exit-codes"], DEV5),
    (&["config", "check", "--composed"], DEV5),
    (&["lint", "--accept-new"], DEV5),
    (&["track", "edit", "TRK-0001", "--policy", "p"], DEV5),
    (&["run", "show", "RUN-00000001", "--transcript"], DEV6),
    (&["release", "0.1.0"], DEV6),
    (&["ui"], DEV6),
    (&["reflect", "run"], DEV6),
    (&["reflect", "show"], DEV6),
    (&["reflect", "export"], DEV6),
    (&["reflect", "prune"], DEV6),
    (&["reflect", "prices", "check"], DEV6),
    (&["reflect", "prices", "refresh"], DEV6),
    (&["statusline", "doctor"], DEV6),
    (&["statusline", "legend"], DEV6),
    (&["ship", "accept"], DEV6),
    (&["ship", "open", "MLS-0001"], DEV6),
    (&["ship", "check"], DEV6),
    (&["export", "--out", "f"], DEV6),
    (&["import", "--bundle", "b.tar"], DEV6),
];

/// The verbs this build runs, wholly or but for a flag or argument that
/// [`UNBUILT`] lists.
const BUILT: [&str; 76] = [
    "action list",
    "action show",
    "batch edit",
    "batch list",
    "batch show",
    "cc statusline",
    "config check",
    "config edit",
    "config explain",
    "config get",
    "config list",
    "config schema",
    "config set",
    "config unset",
    "decision list",
    "decision show",
    "doctor",
    "help",
    "hook health ack",
    "hook run",
    "hub install",
    "hub logs",
    "hub ping",
    "hub restart",
    "hub run",
    "hub status",
    "hub stop",
    "import",
    "init",
    "lint",
    "milestone create",
    "milestone edit",
    "milestone list",
    "milestone show",
    "plan apply",
    "plan approve",
    "plan list",
    "plan show",
    "plan submit",
    "question list",
    "question show",
    "record append",
    "record evidence",
    "release list",
    "release show",
    "repo add",
    "repo handover",
    "repo list",
    "repo move",
    "repo prune",
    "repo remove",
    "run create",
    "run edit",
    "run list",
    "run show",
    "schema dump",
    "status",
    "statusline install",
    "store upgrade",
    "task create",
    "task edit",
    "task list",
    "task show",
    "track create",
    "track edit",
    "track list",
    "track show",
    "validate",
    "verbs",
    "version",
    "workspace add",
    "workspace list",
    "workspace member add",
    "workspace member remove",
    "workspace show",
    "workspace status",
];

#[test]
fn usage_errors_unbuilt_verbs_name_their_release_and_only_worker_setup_and_runtime_verbs_dev4() {
    let mut unbuilt_verbs = BTreeSet::new();
    let mut dev4 = BTreeSet::new();
    for (args, planned) in UNBUILT {
        let mut argv = vec!["--json"];
        argv.extend_from_slice(args);
        let output = eawf(&argv);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let error = &json(&output)["errors"][0];
        assert_eq!(error["code"], "usage_error", "{args:?}");
        assert_eq!(
            error["remediation"],
            format!("not built in {VERSION}; planned for {planned}"),
            "{args:?}"
        );
        // A verb refused whole names itself; a flag or argument names
        // the word.
        let refused = error["entity_ref"].as_str().unwrap().to_owned();
        if !refused.starts_with('-') && !refused.starts_with('<') {
            unbuilt_verbs.insert(refused.clone());
        }
        if planned == DEV4 {
            dev4.insert(refused);
        }
    }
    assert_eq!(
        dev4,
        BTreeSet::from(
            [
                "run cancel",
                "run dispatch",
                "run report",
                "runtime certify",
                "setup"
            ]
            .map(String::from)
        )
    );
    let built: BTreeSet<String> = BUILT.map(String::from).into();
    assert!(
        built.is_disjoint(&unbuilt_verbs),
        "{:?}",
        built.intersection(&unbuilt_verbs).collect::<Vec<_>>()
    );
    let current: BTreeSet<String> = current_rows()
        .iter()
        .map(|row| row["verb"].to_owned())
        .collect();
    assert_eq!(&built | &unbuilt_verbs, current);
}

#[test]
fn usage_errors_never_print_clap_text_and_always_hint() {
    let cases: [&[&str]; 9] = [
        &[],
        &["nope"],
        &["task"],
        &["task", "nope"],
        &["task", "show"],
        &["task", "edit", "ABC-0042"],
        &["status", "extra"],
        &["export", "--out"],
        &["doctor", "--check", "seals", "hooks"],
    ];
    for args in cases {
        let output = eawf(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let text = stderr(&output);
        assert!(
            !text.contains("Usage:") && !text.contains("For more information"),
            "{text}"
        );
        assert!(text.starts_with("error: "), "{args:?}: {text}");
        let hint = text
            .lines()
            .find(|line| line.starts_with("hint: "))
            .unwrap();
        assert!(hint.len() > "hint: ".len(), "{args:?}");
    }
}

#[test]
fn help_contract_plan_submit_has_one_example_and_the_payload_line() {
    let output = eawf(&["plan", "submit", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(
        !text.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c)),
        "{text}"
    );
    let examples = text
        .lines()
        .filter(|line| line.starts_with("example:"))
        .count();
    assert_eq!(examples, 1, "{text}");
    assert!(
        text.lines().any(|line| {
            line == "payload: SubmitPlanParams; print one with --example, test a file with --check"
        }),
        "{text}"
    );
}

#[test]
fn help_contract_every_named_flag_exists() {
    for record in records() {
        let verb = record["verb"].as_str().unwrap();
        let mut args: Vec<&str> = verb.split(' ').collect();
        args.push("--help");
        let output = eawf(&args);
        assert_eq!(output.status.code(), Some(0), "{verb}");
        let text = stdout(&output);
        assert_eq!(
            unknown_flags(&text, &flag_names(&record)),
            Vec::<String>::new(),
            "{verb}"
        );
        let examples: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("example:"))
            .collect();
        assert_eq!(
            examples,
            [format!("example: {}", record["example"].as_str().unwrap())]
        );
        assert_eq!(
            text.lines().any(|line| line.starts_with("payload: ")),
            !record["payload"].is_null()
        );
        assert!(
            !text.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c)),
            "{verb}"
        );
    }
    let root = stdout(&eawf(&["--help"]));
    assert_eq!(unknown_flags(&root, &BTreeSet::new()), Vec::<String>::new());
}

#[test]
fn help_contract_reports_a_flag_the_verb_lacks() {
    // The 0.7.x help texts named init flags that did not exist; agents
    // copied them.
    let init = by_verb(&records())["init"].clone();
    assert_eq!(
        unknown_flags(
            "run eawf init --quick, or eawf init --no-input",
            &flag_names(&init)
        ),
        ["--quick"]
    );
}

#[test]
fn help_contract_group_and_root_help_list_their_verbs() {
    let text = stdout(&eawf(&["task", "--help"]));
    for verb in [
        "task create",
        "task show",
        "task list",
        "task edit",
        "task prove",
    ] {
        assert_eq!(
            text.lines()
                .filter(|line| line.trim_start().starts_with(&format!("{verb}  ")))
                .count(),
            1,
            "{verb}: {text}"
        );
    }
    assert!(text.contains("eawf verbs --json"), "{text}");
    let root = stdout(&eawf(&["--help"]));
    assert!(root.contains("eawf verbs --json"));
    let lines = root
        .lines()
        .filter(|line| line.starts_with("  ") && !line.trim_start().starts_with('-'));
    assert_eq!(lines.count(), 149);
}

#[test]
fn help_contract_help_verb_prints_what_the_help_flag_prints() {
    let verb = eawf(&["help", "plan", "submit"]);
    let flag = eawf(&["plan", "submit", "--help"]);
    assert_eq!(verb.status.code(), Some(0));
    assert_eq!(stdout(&verb), stdout(&flag));
    let output = eawf(&["help", "nope", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json(&output)["errors"][0]["code"], "usage_error");
}

#[test]
fn schema_dump_and_examples_schema_dump_prints_one_schema_and_creates_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let output = eawf_in(dir.path(), &["schema", "dump", "SubmitPlanParams"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let schema = json(&output);
    assert_eq!(schema["title"], "SubmitPlanParams");
    assert_eq!(schema["type"], "object");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn schema_dump_and_examples_unknown_type_lists_valid_values() {
    let output = eawf(&["schema", "dump", "Nope", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let error = &json(&output)["errors"][0];
    assert_eq!(error["entity_ref"], "Nope");
    let remediation = error["remediation"].as_str().unwrap();
    assert!(remediation.starts_with("valid values: "));
    assert!(remediation.contains("SubmitPlanParams") && remediation.contains("QuestionSet"));
}

/// Checks `document` against the top level of `schema`: every key is a
/// named property, every required property is present, and nothing else.
#[expect(
    clippy::unwrap_used,
    reason = "a schema or document that is not an object fails the test"
)]
fn assert_top_level_fits(document: &Value, schema: &Value, verb: &str) {
    let properties = schema["properties"].as_object().unwrap();
    let keys = document.as_object().unwrap();
    for key in keys.keys() {
        assert!(
            properties.contains_key(key),
            "{verb}: {key} is not in the schema"
        );
    }
    for required in schema["required"].as_array().unwrap() {
        assert!(
            keys.contains_key(required.as_str().unwrap()),
            "{verb}: {required} missing"
        );
    }
    assert_eq!(schema["additionalProperties"], false, "{verb}");
}

#[test]
fn schema_dump_and_examples_every_payload_example_is_accepted_by_its_request_schema() {
    let payload_verbs: Vec<Value> = records()
        .into_iter()
        .filter(|record| !record["payload"].is_null())
        .collect();
    let names: Vec<&str> = payload_verbs
        .iter()
        .map(|r| r["verb"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["plan submit", "ask"]);
    for record in &payload_verbs {
        let verb = record["verb"].as_str().unwrap();
        let kind = record["payload"]["type"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut args: Vec<&str> = verb.split(' ').collect();
        args.push("--example");
        let output = eawf_in(dir.path(), &args);
        assert_eq!(output.status.code(), Some(0), "{verb}: {}", stderr(&output));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{verb}");
        let text = stdout(&output);
        let document: Value = serde_json::from_str(&text).unwrap();
        let schema = json(&eawf(&["schema", "dump", kind]));
        assert_top_level_fits(&document, &schema, verb);
        if kind == "SubmitPlanParams" {
            let request: SubmitPlanParams = serde_json::from_str(&text).unwrap();
            assert_eq!(plan::check(&request.proposal), Vec::new(), "{verb}");
        } else {
            assert_eq!(kind, "QuestionSet", "{verb}: no request type check");
            serde_json::from_str::<QuestionSet>(&text).unwrap();
        }
    }
}

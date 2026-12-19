//! Regression forms of facts read outside the repository: the hook payload
//! fields Claude Code sent on the day of the hook probe, and the guard that
//! keeps eawf 0.7.4 state files out of the tracked tree.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::Deserialize;

/// The hook-field record: what one probe run saw, field names only.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookFieldRecord {
    claude_code_version: String,
    command: String,
    exit_status: i32,
    read_on: String,
    /// Field paths seen per event, keyed `<hook>` or `<hook>/<tool>`.
    events: BTreeMap<String, Vec<String>>,
    deviations: Vec<Deviation>,
    /// Pinned rows the probe could not exercise, with why.
    not_covered: Vec<NotCovered>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deviation {
    event: String,
    field: String,
    change: Change,
    new_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Change {
    Renamed,
    Removed,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotCovered {
    event: String,
    fields: Vec<String>,
    reason: String,
}

/// Which tool calls a pinned row covers.
#[derive(Clone, Copy)]
enum Tool {
    /// The hook carries no tool.
    None,
    /// Calls of this tool.
    Is(&'static str),
    /// Calls of any tool without a row of its own.
    Other,
}

/// Tools with rows of their own in the pinned table.
const NAMED_TOOLS: [&str; 2] = ["Agent", "AskUserQuestion"];

/// The pinned hook payload table: hook, tools, fields eawf reads.
const PINNED: [(&str, Tool, &[&str]); 10] = [
    (
        "SessionStart",
        Tool::None,
        &["session_id", "transcript_path", "cwd"],
    ),
    (
        "PreToolUse",
        Tool::Is("Agent"),
        &[
            "session_id",
            "tool_use_id",
            "tool_input.description",
            "tool_input.prompt",
            "tool_input.subagent_type",
            "tool_input.run_in_background",
        ],
    ),
    (
        "PreToolUse",
        Tool::Is("AskUserQuestion"),
        &["tool_use_id", "tool_input.questions"],
    ),
    ("PreToolUse", Tool::Other, &["agent_id", "agent_type"]),
    (
        "PostToolUse",
        Tool::Is("Agent"),
        &[
            "tool_use_id",
            "tool_response.agentId",
            "tool_response.status",
        ],
    ),
    (
        "PostToolUse",
        Tool::Is("AskUserQuestion"),
        &[
            "tool_input.questions",
            "tool_response.answers",
            "tool_response.annotations",
        ],
    ),
    ("PostToolUse", Tool::Other, &["tool_use_id"]),
    ("PostToolUseFailure", Tool::Other, &["tool_use_id"]),
    (
        "SubagentStart",
        Tool::None,
        &[
            "agent_id",
            "agent_type",
            "cwd",
            "hook_event_name",
            "prompt_id",
            "session_id",
            "transcript_path",
        ],
    ),
    (
        "SubagentStop",
        Tool::None,
        &[
            "agent_transcript_path",
            "stop_hook_active",
            "background_tasks",
            "session_crons",
        ],
    ),
];

/// The name deviations and `not_covered` entries use for a pinned row:
/// the hook, plus the tool for a row of a named tool.
fn row_label(hook: &str, tool: Tool) -> String {
    match tool {
        Tool::Is(name) => format!("{hook}/{name}"),
        Tool::None | Tool::Other => hook.to_owned(),
    }
}

/// Whether the record's event key `key` holds payloads of a pinned row.
fn row_matches(key: &str, hook: &str, tool: Tool) -> bool {
    match (tool, key.split_once('/')) {
        (Tool::None, None) => key == hook,
        (Tool::Is(name), Some((event, used))) => event == hook && used == name,
        (Tool::Other, Some((event, used))) => event == hook && !NAMED_TOOLS.contains(&used),
        (Tool::None, Some(_)) | (Tool::Is(_) | Tool::Other, None) => false,
    }
}

/// Lists each pinned field the record neither saw live nor explains, as
/// `<row> <field>`, plus each entry that contradicts the record: a
/// `not_covered` row with live payloads, an entry for no pinned row or
/// field, or a rename without a new name.
fn record_gaps(record: &HookFieldRecord) -> Vec<String> {
    let mut gaps = Vec::new();
    let mut labels = Vec::new();
    for (hook, tool, fields) in PINNED {
        let label = row_label(hook, tool);
        let seen: Vec<&Vec<String>> = record
            .events
            .iter()
            .filter(|(key, _)| row_matches(key, hook, tool))
            .map(|(_, fields)| fields)
            .collect();
        let row_not_covered = record.not_covered.iter().any(|entry| entry.event == label);
        if row_not_covered && !seen.is_empty() {
            gaps.push(format!("{label} is not_covered but has live payloads"));
        }
        for field in fields {
            let not_covered = record
                .not_covered
                .iter()
                .any(|entry| entry.event == label && entry.fields.iter().any(|name| name == field));
            let live = seen
                .iter()
                .any(|names| names.iter().any(|name| name == field));
            let deviation = record
                .deviations
                .iter()
                .any(|entry| entry.event == label && entry.field == *field);
            if !(live || deviation || not_covered) {
                gaps.push(format!("{label} {field}"));
            }
        }
        labels.push((label, fields));
    }
    for entry in &record.not_covered {
        for field in &entry.fields {
            let pinned = labels
                .iter()
                .any(|(label, fields)| *label == entry.event && fields.contains(&field.as_str()));
            if !pinned {
                gaps.push(format!(
                    "not_covered names no pinned field: {} {field}",
                    entry.event
                ));
            }
        }
    }
    for entry in &record.deviations {
        let pinned = labels
            .iter()
            .any(|(label, fields)| *label == entry.event && fields.contains(&entry.field.as_str()));
        if !pinned {
            gaps.push(format!(
                "deviation names no pinned field: {} {}",
                entry.event, entry.field
            ));
        }
        if (entry.change == Change::Renamed) != entry.new_name.is_some() {
            gaps.push(format!(
                "deviation {} {} gives a new name exactly when renamed",
                entry.event, entry.field
            ));
        }
    }
    gaps
}

/// Lists every field entry of the record that is not a field path, such
/// as a payload value pasted in by mistake.
fn non_field_names(record: &HookFieldRecord) -> Result<Vec<String>> {
    let path = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(\.([A-Za-z_][A-Za-z0-9_]*|N))*$")?;
    let mut found: Vec<String> = record
        .events
        .values()
        .flatten()
        .chain(record.deviations.iter().map(|entry| &entry.field))
        .chain(record.not_covered.iter().flat_map(|entry| &entry.fields))
        .chain(
            record
                .deviations
                .iter()
                .filter_map(|entry| entry.new_name.as_ref()),
        )
        .filter(|name| !path.is_match(name))
        .cloned()
        .collect();
    found.sort();
    Ok(found)
}

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

#[test]
fn hook_fields_record_covers_the_pinned_table() -> Result<()> {
    let path = workspace_root()?.join("crates/xtask/tests/fixtures/entry-checks/hook-fields.json");
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let record: HookFieldRecord = serde_json::from_str(&text)?;

    assert!(Regex::new(r"^\d+\.\d+\.\d+$")?.is_match(&record.claude_code_version));
    assert!(Regex::new(r"^\d{4}-\d{2}-\d{2}$")?.is_match(&record.read_on));
    assert!(record.command.starts_with("claude "));
    assert_eq!(record.exit_status, 0);
    assert!(!record.events.is_empty());
    assert!(
        record
            .not_covered
            .iter()
            .all(|entry| !entry.reason.is_empty())
    );
    assert_eq!(record_gaps(&record), Vec::<String>::new());
    assert_eq!(non_field_names(&record)?, Vec::<String>::new());
    // Session ids, tool-use ids and home paths are the values a payload
    // carries; none may survive into the committed record.
    let leak = Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-|toolu_|~/|/home/|\.jsonl")?;
    assert!(!leak.is_match(&text), "the record holds a payload value");

    // A field the payload lost is a gap until a deviation names it.
    let mut lost = record.clone();
    lost.events
        .get_mut("PostToolUse/Agent")
        .context("the probe saw PostToolUse on Agent")?
        .retain(|name| name != "tool_response.agentId");
    assert_eq!(
        record_gaps(&lost),
        vec!["PostToolUse/Agent tool_response.agentId"]
    );
    lost.deviations.push(Deviation {
        event: "PostToolUse/Agent".to_owned(),
        field: "tool_response.agentId".to_owned(),
        change: Change::Renamed,
        new_name: Some("tool_response.agent_id".to_owned()),
    });
    assert_eq!(record_gaps(&lost), Vec::<String>::new());

    // A row exercised live cannot also be declared not covered.
    let mut contradicted = record.clone();
    contradicted.not_covered.push(NotCovered {
        event: "SubagentStop".to_owned(),
        fields: vec!["session_crons".to_owned()],
        reason: "fixture".to_owned(),
    });
    assert_eq!(
        record_gaps(&contradicted),
        vec!["SubagentStop is not_covered but has live payloads"]
    );

    // A not_covered entry excuses only the fields it lists, and only
    // pinned ones.
    let mut partial = record.clone();
    for entry in &mut partial.not_covered {
        entry.fields.retain(|name| name != "tool_response.answers");
        if entry.event == "PreToolUse/AskUserQuestion" {
            entry.fields.push("tool_response.answers".to_owned());
        }
    }
    assert_eq!(
        record_gaps(&partial),
        vec![
            "PostToolUse/AskUserQuestion tool_response.answers",
            "not_covered names no pinned field: PreToolUse/AskUserQuestion tool_response.answers",
        ]
    );

    let mut leaked = record;
    leaked
        .events
        .get_mut("SubagentStart")
        .context("the probe saw SubagentStart")?
        .push("~/.claude/projects/probe/session.jsonl".to_owned());
    assert_eq!(
        non_field_names(&leaked)?,
        vec!["~/.claude/projects/probe/session.jsonl"]
    );
    Ok(())
}

/// Lists the paths of a `git ls-files` listing that hold 0.7.4 state: a
/// `.ea` folder outside the root one with a state entry the 0.7.4 data-loss
/// guard refuses, or a root state file this repository never tracks.
fn legacy_state_paths(listing: &str) -> Result<Vec<String>> {
    let nested = Regex::new(
        r"(^|/)\.ea/(state\.json|telemetry\.db|store|ledger|generations|local/epoch2)(/|$)",
    )?;
    let root_files = [
        "AGENTS.md",
        ".ea/config.yaml",
        ".ea/epoch2-opt-in.json",
        ".ea/state.json",
    ];
    let root_folders = [".ea/generations/", ".ea/store/", ".ea/indexes/"];
    Ok(listing
        .lines()
        .filter(|path| {
            (!path.starts_with(".ea/") && nested.is_match(path))
                || root_files.contains(path)
                || root_folders.iter().any(|folder| path.starts_with(folder))
        })
        .map(str::to_owned)
        .collect())
}

#[test]
fn no_legacy_state_paths_tracked() -> Result<()> {
    let output = Command::new("git")
        .args(["ls-files"])
        .current_dir(workspace_root()?)
        .output()
        .context("start git ls-files")?;
    ensure!(
        output.status.success(),
        "git ls-files exited with {}",
        output.status
    );
    let listing = String::from_utf8(output.stdout)?;
    ensure!(!listing.is_empty(), "git ls-files lists the tree");
    assert_eq!(legacy_state_paths(&listing)?, Vec::<String>::new());

    let repo = common::TempRepo::init()?;
    let flagged = [
        ".ea/config.yaml",
        ".ea/epoch2-opt-in.json",
        ".ea/generations/gen-0001/state.json",
        ".ea/indexes/tasks.json",
        ".ea/state.json",
        ".ea/store/event.jsonl",
        "AGENTS.md",
        "crates/eawf-store/tests/fixtures/repo/.ea/generations/gen-0001/state.json",
        "crates/eawf-store/tests/fixtures/repo/.ea/ledger",
        "crates/eawf-store/tests/fixtures/repo/.ea/local/epoch2/canary.json",
        "crates/eawf-store/tests/fixtures/repo/.ea/state.json",
        "crates/eawf-store/tests/fixtures/repo/.ea/store/event.jsonl",
        "crates/eawf-store/tests/fixtures/repo/.ea/telemetry.db",
    ];
    let kept = [
        ".ea/profile.yaml",
        ".ea/rules.yaml",
        ".ea/storefront.md",
        "crates/eawf-store/tests/fixtures/repo/.ea/local/notes.md",
        "crates/eawf-store/tests/fixtures/repo/.ea/rules.yaml",
        "crates/eawf-store/tests/fixtures/repo/.ea/stores/a.json",
        "crates/eawf-store/tests/fixtures/repo/x.ea/state.json",
        "docs/AGENTS.md",
    ];
    for path in flagged.iter().chain(&kept) {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().context("a fixture file has a folder")?)?;
        fs::write(path, "{}\n")?;
    }
    // --force, so a machine-wide ignore of AGENTS.md or .ea/ files cannot
    // shrink the fixture.
    repo.git(&["add", "--force", "--all"])?;
    let listing = repo.git(&["ls-files"])?;
    assert_eq!(listing.lines().count(), flagged.len() + kept.len());
    assert_eq!(legacy_state_paths(&listing)?, flagged);
    Ok(())
}

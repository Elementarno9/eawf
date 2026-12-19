//! The repository rules in `.ea/rules.yaml`. The installed eawf 0.7.4 reads
//! the file live, so these checks pin what 0.7.4 needs from it: the rule
//! that keeps 0.7.4 state out of git, and no supersession of a builtin core
//! rule, which 0.7.4 protects and refuses.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use saphyr::{LoadableYamlNode, YamlOwned};

/// The rule that states the exception to the core state-commit rules.
const STATE_RULE: &str = "repo.state.no-legacy-state-commit";

/// The prefix of the builtin rules 0.7.4 protects from supersession.
const CORE_PREFIX: &str = "eawf.core.";

/// The longest instruction the 0.7.4 rule schema accepts, in characters.
const INSTRUCTION_MAX: usize = 320;

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/repo-rules")
        .join(name)
}

/// Parses a rules file and returns its `rules` sequence.
fn rules(path: &Path) -> Result<Vec<YamlOwned>> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let docs =
        YamlOwned::load_from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        docs.len() == 1,
        "{} holds one YAML document",
        path.display()
    );
    docs.into_iter()
        .next()
        .and_then(|doc| {
            doc.as_mapping_get("rules")
                .and_then(YamlOwned::as_vec)
                .cloned()
        })
        .with_context(|| format!("{} holds a rules sequence", path.display()))
}

/// Reads the string at a key path of a rule mapping.
fn text<'a>(rule: &'a YamlOwned, path: &[&str]) -> Result<&'a str> {
    let mut node = rule;
    for key in path {
        node = node
            .as_mapping_get(key)
            .with_context(|| format!("the rule has {}", path.join(".")))?;
    }
    node.as_str()
        .with_context(|| format!("{} is a string", path.join(".")))
}

/// Names each supersession claim on a protected core rule as
/// `<rule_id> supersedes <superseded rule_id>`.
fn core_supersessions(rules: &[YamlOwned]) -> Result<Vec<String>> {
    let mut claims = Vec::new();
    for rule in rules {
        let Some(supersedes) = rule.as_mapping_get("supersedes") else {
            continue;
        };
        let rule_id = text(rule, &["rule_id"])?;
        let entries = supersedes.as_vec().context("supersedes is a sequence")?;
        for entry in entries {
            let superseded = text(entry, &["rule_id"])?;
            if superseded.starts_with(CORE_PREFIX) {
                claims.push(format!("{rule_id} supersedes {superseded}"));
            }
        }
    }
    Ok(claims)
}

#[test]
fn repo_rule_state_exception_carries_its_pinned_fields() -> Result<()> {
    let rules = rules(&workspace_root()?.join(".ea/rules.yaml"))?;
    let matching: Vec<&YamlOwned> = rules
        .iter()
        .filter(|rule| text(rule, &["rule_id"]).is_ok_and(|id| id == STATE_RULE))
        .collect();
    ensure!(
        matching.len() == 1,
        "exactly one {STATE_RULE} rule, found {}",
        matching.len()
    );
    let rule = matching[0];

    assert_eq!(text(rule, &["obligation_id"])?, "state.v08-layout-only");
    assert_eq!(text(rule, &["zone"])?, "steering");
    assert_eq!(text(rule, &["force"])?, "must");
    let activities: Vec<&str> = rule
        .as_mapping_get("scope")
        .and_then(|scope| scope.as_mapping_get("activities"))
        .and_then(YamlOwned::as_vec)
        .context("the rule has a scope.activities sequence")?
        .iter()
        .map(|activity| activity.as_str().context("an activity is a string"))
        .collect::<Result<_>>()?;
    assert_eq!(activities, ["commit", "integrate", "release"]);
    assert!(
        !rule.contains_mapping_key("supersedes"),
        "the rule claims no supersession"
    );

    let instruction = text(rule, &["instruction"])?.trim();
    let length = instruction.chars().count();
    assert!(
        length <= INSTRUCTION_MAX,
        "instruction is {length} characters"
    );
    for path in ["AGENTS.md", ".ea/generations/", ".ea/store/"] {
        assert!(instruction.contains(path), "the instruction names {path}");
    }
    Ok(())
}

#[test]
fn repo_rules_no_core_supersession_in_the_rules_file() -> Result<()> {
    let rules = rules(&workspace_root()?.join(".ea/rules.yaml"))?;
    assert_eq!(core_supersessions(&rules)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn repo_rules_no_core_supersession_fires_on_a_core_claim() -> Result<()> {
    let rules = rules(&fixture("core-supersession.yaml"))?;
    assert_eq!(
        core_supersessions(&rules)?,
        [format!(
            "{STATE_RULE} supersedes eawf.core.state.ea-directory-committed"
        )]
    );
    Ok(())
}

//! The managed half of the context probe: the project code and store
//! format `.ea/config.toml` declares, the instance whose hub serves the
//! hook, and whether that instance registered the repository.

use std::fs;
use std::io;
use std::path::Path;

pub use eawf_layout::INSTANCE_FILE;
use eawf_layout::{Instance, Repo, User, UserRoots};
use serde_json::Value;

/// The highest store format this binary reads; equal to `FORMAT_WRITE` of
/// eawf-model, which the hook cannot link.
pub const FORMAT_MAX: u32 = 2;

/// The registry's file name in the hub home.
const REGISTRY_FILE: &str = "registry.json";

/// What `.ea/config.toml` declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// `project.code`.
    pub code: String,
    /// N of `schema_version = "<N>.0"`, the store format of the tree.
    pub format: u32,
}

/// Reads `project.code` and the format of `schema_version` from the
/// repository's `.ea/config.toml`.
///
/// # Errors
///
/// Returns the reason as text when the file cannot be read or lacks
/// either value.
pub fn tree(repo: &Repo) -> Result<Tree, String> {
    let text = fs::read_to_string(repo.config()).map_err(|error| error.to_string())?;
    scan_config(&text)
}

/// Finds the two values with a line scan, enough for the TOML subset eawf
/// writes: `schema_version` before any table header, `code` under
/// `[project]`, each a basic string.
fn scan_config(text: &str) -> Result<Tree, String> {
    let mut table = "";
    let (mut schema, mut code) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            table = line;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match (table, key.trim()) {
            ("", "schema_version") => schema = basic_string(value),
            ("[project]", "code") => code = basic_string(value),
            _ => {}
        }
    }
    let format = schema
        .as_deref()
        .and_then(|version| version.strip_suffix(".0")?.parse().ok())
        .ok_or("no schema_version \"<N>.0\"")?;
    let code = code
        .filter(|code| !code.is_empty())
        .ok_or("no project.code")?;
    Ok(Tree { code, format })
}

/// The content of a TOML basic string value, without escapes.
fn basic_string(value: &str) -> Option<String> {
    let inner = value.trim().strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_owned())
}

/// The instance whose hub serves this hook, and its roots.
#[derive(Debug, Clone)]
pub struct Target {
    /// The selected instance.
    pub instance: Instance,
    /// Its roots, the endpoint and the hub home among them.
    pub roots: UserRoots,
}

/// Selects the instance as `eawfd` does, first match wins: `flag`, the
/// value of a leading `--instance`; `EAWF_INSTANCE`; this binary's file
/// stem `eawf-hook-<name>`; the `instance` of `<EAWF_HOME>/instance.json` (else
/// `test`) when `EAWF_HOME` is set; the instance compiled in.
///
/// # Errors
///
/// Returns the reason as text when the home folder is unknown or the
/// selected name is not an instance name.
pub fn target(flag: Option<&str>) -> Result<Target, String> {
    let user = User::host().map_err(|error| error.to_string())?;
    let program = std::env::args_os().next().and_then(|program| {
        Path::new(&program)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    let name = eawf_layout::select(flag, program.as_deref(), "eawf-hook-", &user.env)
        .name(recorded_instance);
    let instance = Instance::parse(&name).map_err(|error| format!("{name:?}: {error}"))?;
    Ok(Target {
        roots: user.roots(&instance),
        instance,
    })
}

/// The instance the install record in `hub_home` names; `None` when it
/// names none or cannot be read, as `eawfd` reads a test home.
fn recorded_instance(hub_home: &Path) -> Option<String> {
    fs::read(hub_home.join(INSTANCE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|record| record.get("instance")?.as_str().map(str::to_owned))
}

/// Whether the registry in `hub_home` holds `code` at `main_root`. A
/// missing registry registers nothing.
///
/// # Errors
///
/// Returns the reason as text when the registry exists but cannot be read
/// or is not JSON.
pub fn registered(hub_home: &Path, code: &str, main_root: &Path) -> Result<bool, String> {
    let bytes = match fs::read(hub_home.join(REGISTRY_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let registry: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    Ok(registry
        .get("repos")
        .and_then(|repos| repos.get(code))
        .and_then(|entry| entry.get("main_root"))
        .and_then(Value::as_str)
        .is_some_and(|root| Path::new(root) == main_root))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::Path;

    use super::{FORMAT_MAX, REGISTRY_FILE, Tree, scan_config};

    /// The text of `rel` in this workspace's `crates/` folder.
    pub(crate) fn workspace_source(rel: &str) -> std::io::Result<String> {
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel))
    }

    /// The value of the constant `name` in `source`, quotes removed: the
    /// right-hand side of its `const <name>: <type> = <value>;` line.
    pub(crate) fn const_value(source: &str, name: &str) -> Option<String> {
        let head = format!("const {name}: ");
        source.lines().find_map(|line| {
            let rest = line
                .trim_start()
                .trim_start_matches("pub ")
                .strip_prefix(&head)?;
            let value = rest.split_once(" = ")?.1.strip_suffix(';')?;
            Some(value.trim_matches('"').to_owned())
        })
    }

    #[test]
    fn copied_constants_equal_the_ones_the_hook_cannot_import() -> std::io::Result<()> {
        let format = workspace_source("eawf-model/src/format.rs")?;
        assert_eq!(
            Some(FORMAT_MAX.to_string()),
            const_value(&format, "FORMAT_WRITE")
        );
        let registry = workspace_source("eawf-hub/src/registry.rs")?;
        assert_eq!(
            Some(REGISTRY_FILE.to_owned()),
            const_value(&registry, "REGISTRY_FILE")
        );
        Ok(())
    }

    #[test]
    fn scan_config_reads_code_and_format_of_the_written_subset() {
        let text = "#:schema ./schema.json\nschema_version = \"2.0\"\n\n[project]\ncode = \"ABC\" # ok\nname = \"x\"\n[vcs]\ncode = \"NOT\"\n";
        assert_eq!(
            scan_config(text),
            Ok(Tree {
                code: "ABC".to_owned(),
                format: 2
            })
        );
        let newer = scan_config("schema_version = \"3.0\"\n[project]\ncode = \"ABC\"\n");
        assert_eq!(newer.map(|tree| tree.format), Ok(3));
    }

    #[test]
    fn scan_config_refuses_a_missing_or_malformed_value() {
        for text in [
            "",
            "[project]\ncode = \"ABC\"\n",
            "schema_version = \"2.0\"\n",
            "schema_version = \"2.1\"\n[project]\ncode = \"ABC\"\n",
            "schema_version = 2\n[project]\ncode = \"ABC\"\n",
            "schema_version = \"2.0\"\n[project]\ncode = \"\"\n",
            "[project]\nschema_version = \"2.0\"\ncode = \"ABC\"\n",
        ] {
            assert!(scan_config(text).is_err(), "{text:?}");
        }
    }
}

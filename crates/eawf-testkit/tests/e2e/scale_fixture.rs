//! The doubled store fixture: `scale-fixture` over the F5 0.7.4 fixture
//! tree writes a tree whose every collection holds twice the rows, the
//! copies under fresh keys, and whose shadow import refuses no row and
//! counts twice what the source's import counts; the generator refuses a
//! bad command line, an output folder that holds anything, a source that
//! is no 0.7.4 tree and a key it cannot double within its digits.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_layout::process::command;
use eawf_layout::{Instance, Repo};
use eawf_store::import::receipt::Receipt;
use eawf_store::import::{Options, Outcome, run};
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const SCALE_FIXTURE: &str = env!("CARGO_BIN_EXE_scale-fixture");

/// The committed, scrubbed 0.7.4 seed tree the nightly run doubles.
const SEED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy/F5.tar.gz"
);

/// The generation folder of the seed.
const SEED_GENERATION: &str = "gen-ca819f3245bf71a8";

/// The fields that name a row, in the order they are looked up: a change
/// row's id, a ledger row's key, a store row's id.
const ROW_KEYS: [&str; 3] = ["change_id", "record_key", "id"];

/// A folder holding the unpacked seed at `seed/`, removed on drop.
struct Scratch {
    dir: TempDir,
}

impl Scratch {
    /// Unpacks the seed archive into a fresh folder. The archive is copied
    /// beside the tree and named relatively, so no tar reads a drive
    /// letter as a host name.
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::Builder::new().prefix("eawf-scale-").tempdir()?;
        fs::copy(SEED, dir.path().join("seed.tar.gz"))?;
        let seed = dir.path().join("seed");
        fs::create_dir(&seed)?;
        let status = command("tar")
            .args(["-xzf", "../seed.tar.gz"])
            .current_dir(&seed)
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("tar exited with {status}").into());
        }
        Ok(Self { dir })
    }

    fn seed(&self) -> PathBuf {
        self.dir.path().join("seed")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// Runs `scale-fixture` with `args`.
fn generate(args: &[&Path]) -> Result<Output, Box<dyn Error>> {
    Ok(command(SCALE_FIXTURE)
        .args(args)
        .stdin(Stdio::null())
        .output()?)
}

/// Runs `scale-fixture --from <from> --out <out>`.
fn double(from: &Path, out: &Path) -> Result<Output, Box<dyn Error>> {
    generate(&[Path::new("--from"), from, Path::new("--out"), out])
}

/// `rel`, a layout path with `/` separators, below `root`.
fn below(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The rows of every `.jsonl` file under the generations and store
/// folders of the tree at `root`, by path relative to `root`.
fn collections(root: &Path) -> Result<BTreeMap<PathBuf, Vec<Value>>, Box<dyn Error>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![
        below(root, Repo::GENERATIONS_DIR_REL),
        below(root, Repo::LEGACY_STORE_DIR_REL),
    ];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                let rows = fs::read_to_string(&path)?
                    .lines()
                    .map(serde_json::from_str)
                    .collect::<Result<Vec<Value>, _>>()?;
                found.insert(path.strip_prefix(root)?.to_path_buf(), rows);
            }
        }
    }
    Ok(found)
}

/// The key a row is named by, if any.
fn row_key(row: &Value) -> Option<&str> {
    ROW_KEYS
        .iter()
        .find_map(|field| row.get(*field).and_then(Value::as_str))
}

/// The generation document of the tree at `root`.
fn document(root: &Path) -> Result<Value, Box<dyn Error>> {
    let path = below(root, Repo::GENERATIONS_DIR_REL)
        .join(SEED_GENERATION)
        .join("state.json");
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// The keys of the map `field` of a generation document.
fn map_keys<'a>(document: &'a Value, field: &str) -> BTreeSet<&'a str> {
    document
        .get(field)
        .and_then(Value::as_object)
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

/// Imports the tree at `tree` as a shadow into the hub home `hub` and
/// returns its receipt.
fn shadow_import(tree: &Path, hub: &Path) -> Result<Receipt, Box<dyn Error>> {
    let options = Options {
        repo: tree.to_path_buf(),
        from: None,
        shadow: true,
        dry_run: false,
        // The user's own plugin cache stays out of the result.
        allow_old_clients: true,
        hub_home: hub.to_path_buf(),
        instance: Instance::parse("default")?,
    };
    match run(&options)? {
        Outcome::Imported(receipt) => Ok(*receipt),
        other @ (Outcome::AlreadyMigrated | Outcome::Planned(_)) => {
            Err(format!("a shadow import answered {other:?}").into())
        }
    }
}

/// Replaces `from` by `to` in the seed's committed change history.
fn plant(seed: &Path, from: &str, to: &str) -> TestResult {
    let path = below(seed, Repo::GENERATIONS_DIR_REL)
        .join(SEED_GENERATION)
        .join("history")
        .join("change.jsonl");
    let text = fs::read_to_string(&path)?;
    assert!(text.contains(from), "the history names {from}");
    fs::write(&path, text.replace(from, to))?;
    Ok(())
}

#[test]
fn scale_fixture_doubles_every_collection_under_fresh_keys() -> TestResult {
    let scratch = Scratch::new()?;
    let doubled = scratch.path("doubled");
    let output = double(&scratch.seed(), &doubled)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let source = collections(&scratch.seed())?;
    let written = collections(&doubled)?;
    assert_eq!(
        source.keys().collect::<Vec<_>>(),
        written.keys().collect::<Vec<_>>()
    );
    assert!(source.len() > 20, "the seed holds its collections");
    for (path, rows) in &source {
        let copied = &written[path];
        assert_eq!(copied.len(), 2 * rows.len(), "{}", path.display());
        let old: BTreeSet<&str> = rows.iter().filter_map(row_key).collect();
        let all: BTreeSet<&str> = copied.iter().filter_map(row_key).collect();
        let fresh: BTreeSet<&str> = all.difference(&old).copied().collect();
        assert!(old.is_subset(&all), "{}", path.display());
        assert_eq!(fresh.len(), old.len(), "{}", path.display());
        let keyed = rows.iter().filter(|row| row_key(row).is_some()).count();
        let under_old_keys = copied
            .iter()
            .filter(|row| row_key(row).is_some_and(|key| old.contains(key)))
            .count();
        assert_eq!(under_old_keys, keyed, "{}", path.display());
    }

    let before = document(&scratch.seed())?;
    let after = document(&doubled)?;
    for field in ["task", "plan_revision", "batch", "open_question"] {
        let old = map_keys(&before, field);
        let new = map_keys(&after, field);
        assert!(!old.is_empty(), "the seed document holds {field} rows");
        assert!(old.is_subset(&new), "{field}");
        assert_eq!(new.len(), 2 * old.len(), "{field}");
    }
    for singleton in ["project", "repository", "track"] {
        assert_eq!(map_keys(&before, singleton), map_keys(&after, singleton));
    }
    Ok(())
}

#[test]
fn scale_fixture_shadow_import_refuses_no_row_and_counts_twice_the_source() -> TestResult {
    let scratch = Scratch::new()?;
    let doubled = scratch.path("doubled");
    let output = double(&scratch.seed(), &doubled)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let single = shadow_import(&scratch.seed(), &scratch.path("hub-seed"))?;
    let twice = shadow_import(&doubled, &scratch.path("hub-doubled"))?;
    assert_eq!(
        single.counts.keys().collect::<Vec<_>>(),
        twice.counts.keys().collect::<Vec<_>>()
    );
    for (collection, count) in &single.counts {
        let doubled_count = twice.counts[collection];
        assert_eq!(
            (
                doubled_count.source,
                doubled_count.written,
                doubled_count.destination
            ),
            (2 * count.source, 2 * count.written, count.destination),
            "{collection}"
        );
    }
    assert!(single.counts["task"].written > 0, "the seed writes Tasks");
    assert!(single.counts["milestone"].written > 0, "the seed seals");
    assert_eq!(twice.aliases, 2 * single.aliases);
    assert_eq!(single.sources.len(), twice.sources.len());
    for (seed_file, doubled_file) in single.sources.iter().zip(&twice.sources) {
        assert_eq!(seed_file.path, doubled_file.path);
        let factor = if seed_file.path.ends_with(".jsonl") {
            2
        } else {
            1
        };
        assert_eq!(
            doubled_file.rows,
            factor * seed_file.rows,
            "{}",
            seed_file.path
        );
    }
    Ok(())
}

/// The keys `ZZ-0000` up to `ZZ-<last>`, space-separated.
fn zz_keys(last: u32) -> String {
    (0..=last)
        .map(|number| format!("ZZ-{number:04}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn scale_fixture_doubles_a_prefix_filling_half_its_digits_and_refuses_one_more() -> TestResult {
    // 5,000 four-digit numbers leave 5,000 free ones (5000 to 9999) for
    // their copies; 5,001 leave 4,999.
    let scratch = Scratch::new()?;
    plant(&scratch.seed(), "EAWF-0319", &zz_keys(4_999))?;
    let fits = double(&scratch.seed(), &scratch.path("fits"))?;
    assert!(
        fits.status.success(),
        "{}",
        String::from_utf8_lossy(&fits.stderr)
    );

    plant(&scratch.seed(), "ZZ-4999", "ZZ-4999 ZZ-5000")?;
    let past = scratch.path("past");
    let refused = double(&scratch.seed(), &past)?;
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("ZZ- has 5001 numbers of 4 digits"),
        "{stderr}"
    );
    assert!(!past.exists(), "nothing is written");
    Ok(())
}

#[test]
fn scale_fixture_renames_a_sparse_prefix_within_its_digits() -> TestResult {
    let scratch = Scratch::new()?;
    plant(&scratch.seed(), "EAWF-0319", "ZZ-0001 ZZ-9999")?;
    let doubled = scratch.path("doubled");
    let output = double(&scratch.seed(), &doubled)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let history = below(&doubled, Repo::GENERATIONS_DIR_REL)
        .join(SEED_GENERATION)
        .join("history")
        .join("change.jsonl");
    let text = fs::read_to_string(history)?;
    assert!(text.contains("ZZ-0001 ZZ-9999"), "the source rows stay");
    assert!(text.contains("ZZ-0002 ZZ-0003"), "the copies fill the gap");
    Ok(())
}

#[test]
fn scale_fixture_refuses_a_bad_command_line_with_exit_2() -> TestResult {
    let scratch = Scratch::new()?;
    let seed = scratch.seed();
    let out = scratch.path("out");
    for args in [
        vec![],
        vec![Path::new("--from"), &seed],
        vec![Path::new("--from"), &seed, Path::new("--out")],
        vec![
            Path::new("--from"),
            &seed,
            Path::new("--out"),
            &out,
            Path::new("--more"),
        ],
    ] {
        let output = generate(&args)?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage"),
            "{args:?}"
        );
    }
    assert!(!out.exists());
    Ok(())
}

#[test]
fn scale_fixture_refuses_a_non_empty_output_folder_and_a_source_with_no_tree() -> TestResult {
    let scratch = Scratch::new()?;
    let out = scratch.path("out");
    fs::create_dir(&out)?;
    fs::write(out.join("kept.txt"), "kept")?;
    let output = double(&scratch.seed(), &out)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(fs::read_dir(&out)?.count(), 1);
    assert_eq!(fs::read_to_string(out.join("kept.txt"))?, "kept");

    let empty = scratch.path("empty");
    fs::create_dir(&empty)?;
    let fresh = scratch.path("fresh");
    let output = double(&empty, &fresh)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(!fresh.exists(), "nothing is written");
    Ok(())
}

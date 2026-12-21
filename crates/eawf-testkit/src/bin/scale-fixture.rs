//! Writes the doubled store fixture of an eawf 0.7.4 tree, the tree the
//! scale run imports and measures the hub against.
//!
//! Usage: `scale-fixture --from <0.7.4 main checkout> --out <folder>`.
//!
//! Every collection, each `.jsonl` file under the selected generation and
//! the store, is written with each row twice: as read, then as a copy
//! under fresh keys. Every keyed map of the generation document is doubled
//! the same way; its project, repository and Track, of which the importer
//! takes one, are not. The copies repeat the source row for row, so the
//! shape mix stays the source's, and every value written is scrubbed of
//! personal data. The other files the importer reads are copied as they
//! are; the source is never written.
//!
//! A copy renames a key the same way wherever it appears, so the copies
//! reference each other as the source rows do:
//!
//! - a token of capitals and digits, then `-` and at least four digits,
//!   such as a Task, Milestone, Batch or Run key, takes a number its
//!   prefix has nowhere in the source, keeping its digit count: the next
//!   above the prefix's highest while they fit, so a dense range moves up
//!   whole;
//! - a Decision key `D<N>` has its number raised by one more than the
//!   highest Decision number, keeping a leading zero;
//! - a row key or document map key that no token rule changes, such as a
//!   legacy phase `P<NN>`, gets `-2` (or the next free suffix) appended
//!   wherever it is a whole value.
//!
//! The output folder must be absent or empty; outside a git repository,
//! `eawf import --shadow --repo <folder>` takes it as its main checkout.
//!
//! Exit status: 0 when every collection written holds twice its source's
//! rows and every copy carries a fresh key, printing one line per
//! collection and a total; 1, with nothing written, when the source is no
//! readable 0.7.4 tree, the output folder holds anything or a prefix has
//! no free numbers left for its copies; 1 when a write fails or a check
//! of the written rows does not hold; 2 on a bad command line.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use eawf_layout::{Class, Repo};
use eawf_store::import::legacy::{marker_path, read_tree, selection_path};
use eawf_store::import::scrub::{scrub_text, scrub_value};
use serde_json::Value;

const USAGE: &str = "usage: scale-fixture --from <0.7.4 main checkout> --out <folder>";

/// The fields that name a row, in the order they are looked up: a change
/// row's id, a ledger row's key, a store row's id.
const ROW_KEYS: [&str; 3] = ["change_id", "record_key", "id"];

/// The generation document's maps that are copied but not doubled: the
/// importer takes one project and one Track.
const SINGLETONS: [&str; 3] = ["project", "repository", "track"];

/// The fewest digits after the `-` of a renumbered token.
const MIN_DIGITS: usize = 4;

/// The most digits of a renumbered token, so its number and its raised
/// Decision number fit a `u64`.
const MAX_DIGITS: usize = 18;

/// The prefix of a Decision key, whose number has no fixed digit count.
const DECISION: &str = "D";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let [from_flag, from, out_flag, out] = args.as_slice() else {
        eprintln!("scale-fixture: {USAGE}");
        return ExitCode::from(2);
    };
    if from_flag != "--from" || out_flag != "--out" {
        eprintln!("scale-fixture: {USAGE}");
        return ExitCode::from(2);
    }
    match write_fixture(Path::new(from), Path::new(out)) {
        Ok(summary) => {
            print!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("scale-fixture: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Writes the doubled tree of the 0.7.4 main checkout `from` into `out`.
///
/// # Returns
///
/// The lines to print: one per collection, `rows <source> -> <written>
/// <path>`, then the totals of rows and bytes written.
///
/// # Errors
///
/// Before anything is written: the source is no readable 0.7.4 tree, `out`
/// holds anything, or a prefix has no free numbers left. After:
/// a read or write fails, or a collection written does not hold twice its
/// source's rows with a fresh key on every copy.
fn write_fixture(from: &Path, out: &Path) -> io::Result<String> {
    let plan = Plan::read(from)?;
    claim(out)?;
    let mut renamer = Renamer::default();
    for rel in &plan.collections {
        renamer.learn_rows(from, rel)?;
    }
    renamer.learn_document(from, &plan.document)?;
    renamer.settle()?;

    fs::create_dir_all(out)?;
    let mut summary = String::new();
    let mut total = 0;
    for rel in &plan.collections {
        let rows = renamer.double_rows(from, out, rel)?;
        let written = count_lines(&out.join(rel))?;
        if written != 2 * rows {
            return Err(io::Error::other(format!(
                "{}: {rows} rows read but {written} written",
                rel.display()
            )));
        }
        summary.push_str(&format!("rows {rows} -> {written} {}\n", rel.display()));
        total += rows;
    }
    renamer.double_document(from, out, &plan.document)?;
    let mut bytes = 0;
    for rel in plan.collections.iter().chain([&plan.document]) {
        bytes += fs::metadata(out.join(rel))?.len();
    }
    for rel in &plan.verbatim {
        let to = out.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        bytes += fs::copy(from.join(rel), to)?;
    }
    summary.push_str(&format!(
        "doubled {} collections: {total} rows -> {} rows, {bytes} bytes written\n",
        plan.collections.len(),
        2 * total
    ));
    Ok(summary)
}

/// The files of the source the fixture is built from, relative to its main
/// checkout.
struct Plan {
    /// The `.jsonl` files whose rows are doubled.
    collections: Vec<PathBuf>,
    /// The generation document, whose keyed maps are doubled.
    document: PathBuf,
    /// The files copied as they are: the files at the top of the layout
    /// folder, the generation marker and selection, the local configuration
    /// and branch files, and every other file of the generation and the
    /// store.
    verbatim: Vec<PathBuf>,
}

impl Plan {
    /// Reads the 0.7.4 tree at `root` once, refusing one the importer
    /// would refuse, and lists its files.
    ///
    /// # Errors
    ///
    /// The tree's first refused source, and a folder that cannot be listed.
    fn read(root: &Path) -> io::Result<Self> {
        let repo = Repo {
            main_root: root.to_path_buf(),
            class: Class::Legacy07,
        };
        let tree = read_tree(&repo)
            .map_err(|error| io::Error::other(format!("{}: {error}", root.display())))?;
        let mut verbatim = files(root, &native(Repo::EA_DIR_REL), false)?;
        for rel in [
            marker_path(),
            selection_path(),
            native(Repo::LEGACY_LOCAL_CONFIG_REL),
        ] {
            if root.join(&rel).is_file() {
                verbatim.push(rel);
            }
        }
        verbatim.extend(files(root, &native(Repo::LEGACY_BRANCHES_DIR_REL), true)?);
        let mut collections = Vec::new();
        for dir in [tree.generation.dir, native(Repo::LEGACY_STORE_DIR_REL)] {
            for rel in files(root, &dir, true)? {
                if rel == tree.document_path {
                    continue;
                }
                if rel.extension().is_some_and(|ext| ext == "jsonl") {
                    collections.push(rel);
                } else {
                    verbatim.push(rel);
                }
            }
        }
        Ok(Self {
            collections,
            document: tree.document_path,
            verbatim,
        })
    }
}

/// Refuses an output folder that holds anything; an absent one is made
/// later, once nothing can refuse the run.
fn claim(out: &Path) -> io::Result<()> {
    match fs::read_dir(out) {
        Ok(mut entries) => match entries.next() {
            Some(_) => Err(io::Error::other(format!(
                "{} holds files; name an absent or empty folder",
                out.display()
            ))),
            None => Ok(()),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// How the copies rename keys, learnt from every string of the source.
#[derive(Debug, Default)]
struct Renamer {
    /// The numbers of each token prefix, such as `EAWF-` or `D`, by digit
    /// count; once settled, each number's fresh one.
    numbers: HashMap<String, HashMap<usize, BTreeMap<u64, u64>>>,
    /// The row keys and doubled document map keys of the source.
    keys: HashSet<String>,
    /// The whole-value renames of the keys no token rule changes.
    renamed: HashMap<String, String>,
}

impl Renamer {
    /// Learns every row of the collection `rel`.
    fn learn_rows(&mut self, root: &Path, rel: &Path) -> io::Result<()> {
        let reader = BufReader::new(File::open(root.join(rel))?);
        for (index, line) in reader.lines().enumerate() {
            let row = parse_row(&line?, rel, index)?;
            self.learn_value(&row);
            if let Some(key) = row_key(&row) {
                self.keys.insert(key.to_owned());
            }
        }
        Ok(())
    }

    /// Learns the generation document `rel` and the keys of its doubled
    /// maps.
    fn learn_document(&mut self, root: &Path, rel: &Path) -> io::Result<()> {
        let document = read_document(root, rel)?;
        self.learn_value(&document);
        for (name, value) in document.as_object().into_iter().flatten() {
            if let (false, Some(map)) = (SINGLETONS.contains(&name.as_str()), value.as_object()) {
                self.keys.extend(map.keys().cloned());
            }
        }
        Ok(())
    }

    fn learn_value(&mut self, value: &Value) {
        match value {
            Value::String(text) => self.learn_text(text),
            Value::Array(items) => items.iter().for_each(|item| self.learn_value(item)),
            Value::Object(map) => {
                for (key, item) in map {
                    self.learn_text(key);
                    self.learn_value(item);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn learn_text(&mut self, text: &str) {
        for token in tokens(text) {
            self.numbers
                .entry(token.prefix.to_owned())
                .or_default()
                .entry(token.digits)
                .or_default()
                .insert(token.number, token.number);
        }
    }

    /// Gives every token number its fresh number and every key no token
    /// rule changes its whole-value rename.
    ///
    /// A Decision number is raised by one more than the highest Decision
    /// number, whatever its digits. Any other prefix's numbers of one digit
    /// count take, in order, the numbers above their highest that keep the
    /// count, then the free ones below it, never 0: a dense range moves up
    /// whole, and a sparse one, such as hash-like ids, stays within its
    /// digits.
    ///
    /// # Errors
    ///
    /// A prefix holding more numbers of one digit count than that count
    /// leaves free.
    fn settle(&mut self) -> io::Result<()> {
        for (prefix, by_digits) in &mut self.numbers {
            if prefix == DECISION {
                let highest = by_digits
                    .values()
                    .filter_map(|numbers| numbers.keys().next_back())
                    .max()
                    .copied()
                    .unwrap_or_default();
                for numbers in by_digits.values_mut() {
                    for (number, fresh) in numbers.iter_mut() {
                        *fresh = number + highest + 1;
                    }
                }
                continue;
            }
            for (digits, numbers) in by_digits.iter_mut() {
                let limit = u32::try_from(*digits)
                    .ok()
                    .and_then(|digits| 10_u64.checked_pow(digits))
                    .unwrap_or(u64::MAX);
                let highest = numbers.keys().next_back().copied().unwrap_or_default();
                let taken: Vec<u64> = numbers.keys().copied().collect();
                let mut free = (highest + 1..limit)
                    .chain((1..highest).filter(|number| taken.binary_search(number).is_err()));
                for fresh in numbers.values_mut() {
                    *fresh = free.next().ok_or_else(|| {
                        io::Error::other(format!(
                            "{prefix} has {} numbers of {digits} digits; their copies need as many more, past {digits} digits",
                            taken.len()
                        ))
                    })?;
                }
            }
        }
        let mut unchanged: Vec<&String> = self
            .keys
            .iter()
            .filter(|key| self.renumber(key) == **key)
            .collect();
        unchanged.sort();
        let mut taken = self.keys.clone();
        let mut renamed = HashMap::new();
        for key in unchanged {
            let fresh = (2..)
                .map(|suffix| format!("{key}-{suffix}"))
                .find(|candidate| !taken.contains(candidate))
                .unwrap_or_default();
            taken.insert(fresh.clone());
            renamed.insert(key.clone(), fresh);
        }
        self.renamed = renamed;
        Ok(())
    }

    /// `text` with every token's number replaced by its fresh one.
    fn renumber(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for token in tokens(text) {
            let fresh = self
                .numbers
                .get(token.prefix)
                .and_then(|by_digits| by_digits.get(&token.digits))
                .and_then(|numbers| numbers.get(&token.number));
            if let Some(fresh) = fresh {
                let start = token.end - token.digits;
                out.push_str(&text[at..start]);
                // A Decision number grows past its digits; one written with
                // a leading zero, which the Decision grammar refuses, keeps
                // it so its copy is refused alike.
                let padded = text.as_bytes()[start] == b'0' && token.digits > 1;
                if token.prefix != DECISION {
                    out.push_str(&format!("{fresh:0width$}", width = token.digits));
                } else if padded {
                    out.push_str(&format!("0{fresh}"));
                } else {
                    out.push_str(&fresh.to_string());
                }
                at = token.end;
            }
        }
        out.push_str(&text[at..]);
        out
    }

    /// The copy of the string `text`, scrubbed.
    fn fresh(&self, text: &str) -> String {
        let renamed = self
            .renamed
            .get(text)
            .cloned()
            .unwrap_or_else(|| self.renumber(text));
        scrub_text(&renamed)
    }

    /// Turns `value` into its copy: every string and object key fresh.
    fn fresh_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.fresh(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.fresh_value(item)),
            Value::Object(map) => {
                for (key, mut item) in std::mem::take(map) {
                    self.fresh_value(&mut item);
                    map.insert(self.fresh(&key), item);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Writes the collection `rel` under `out` with each row scrubbed and
    /// followed by its copy.
    ///
    /// # Returns
    ///
    /// The rows read.
    ///
    /// # Errors
    ///
    /// A read or write failure, a row that is not JSON, and a copy that
    /// keeps a source key or two source keys whose copies share one.
    fn double_rows(&self, root: &Path, out: &Path, rel: &Path) -> io::Result<usize> {
        let reader = BufReader::new(File::open(root.join(rel))?);
        let to = out.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut writer = BufWriter::new(File::create(to)?);
        let mut source_keys = HashSet::new();
        let mut copy_keys = HashSet::new();
        let mut rows = 0;
        for (index, line) in reader.lines().enumerate() {
            let mut row = parse_row(&line?, rel, index)?;
            let mut copy = row.clone();
            self.fresh_value(&mut copy);
            scrub_value(&mut row);
            if let Some(key) = row_key(&row) {
                source_keys.insert(key.to_owned());
            }
            if let Some(key) = row_key(&copy) {
                copy_keys.insert(key.to_owned());
            }
            for written in [&row, &copy] {
                serde_json::to_writer(&mut writer, written)?;
                writer.write_all(b"\n")?;
            }
            rows += 1;
        }
        writer.flush()?;
        if let Some(key) = source_keys.intersection(&copy_keys).next() {
            return Err(io::Error::other(format!(
                "{}: a copy keeps the source key {key}",
                rel.display()
            )));
        }
        if copy_keys.len() != source_keys.len() {
            return Err(io::Error::other(format!(
                "{}: {} source keys have {} fresh keys",
                rel.display(),
                source_keys.len(),
                copy_keys.len()
            )));
        }
        Ok(rows)
    }

    /// Writes the generation document `rel` under `out` with every keyed
    /// map but the singletons doubled and every value scrubbed.
    ///
    /// # Errors
    ///
    /// A read or write failure, a document that is not a JSON object, and
    /// a copied key that meets another key of its map.
    fn double_document(&self, root: &Path, out: &Path, rel: &Path) -> io::Result<()> {
        let mut document = read_document(root, rel)?;
        let fields = document
            .as_object_mut()
            .ok_or_else(|| io::Error::other(format!("{} is no JSON object", rel.display())))?;
        for (name, value) in fields.iter_mut() {
            let map = match value {
                Value::Object(map) if !SINGLETONS.contains(&name.as_str()) => map,
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Array(_)
                | Value::Object(_) => {
                    scrub_value(value);
                    continue;
                }
            };
            let rows = std::mem::take(map);
            let count = rows.len();
            for (key, mut row) in rows {
                let mut copy = row.clone();
                self.fresh_value(&mut copy);
                scrub_value(&mut row);
                map.insert(scrub_text(&key), row);
                map.insert(self.fresh(&key), copy);
            }
            if map.len() != 2 * count {
                return Err(io::Error::other(format!(
                    "{}: the {count} rows of {name} have {} keys once doubled",
                    rel.display(),
                    map.len()
                )));
            }
        }
        let to = out.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        fs::write(to, bytes)
    }
}

/// One renumbered token of a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token<'a> {
    /// Its capitals and digits with any `-`, such as `EAWF-` or `D`.
    prefix: &'a str,
    /// Its number.
    number: u64,
    /// The digit count of its number.
    digits: usize,
    /// The byte offset just past it.
    end: usize,
}

/// A word character as a regular expression's `\b` sees it; a non-ASCII
/// byte is part of a letter.
const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// The tokens of `text` in order: a run of capitals and digits that starts
/// with a capital after a non-word byte, followed either by `-` and 4 to
/// 18 digits, or, for a lone `D`, by 1 to 18 digits and a non-word byte.
fn tokens(text: &str) -> Vec<Token<'_>> {
    let bytes = text.as_bytes();
    let digits_from = |start: usize| {
        bytes[start..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map_or(bytes.len(), |offset| start + offset)
    };
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let starts = bytes[at].is_ascii_uppercase() && (at == 0 || !is_word(bytes[at - 1]));
        if !starts {
            at += 1;
            continue;
        }
        let word_end = bytes[at + 1..]
            .iter()
            .position(|byte| !(byte.is_ascii_uppercase() || byte.is_ascii_digit()))
            .map_or(bytes.len(), |offset| at + 1 + offset);
        let (prefix_end, end) = if bytes[at] == b'D'
            && digits_from(at + 1) == word_end
            && word_end > at + 1
            && bytes.get(word_end).is_none_or(|byte| !is_word(*byte))
        {
            (at + 1, word_end)
        } else if bytes.get(word_end) == Some(&b'-') {
            let end = digits_from(word_end + 1);
            if end - (word_end + 1) < MIN_DIGITS {
                at = word_end;
                continue;
            }
            (word_end + 1, end)
        } else {
            at = word_end;
            continue;
        };
        let number = text[prefix_end..end].parse::<u64>();
        match number {
            Ok(number) if end - prefix_end <= MAX_DIGITS => found.push(Token {
                prefix: &text[at..prefix_end],
                number,
                digits: end - prefix_end,
                end,
            }),
            Ok(_) | Err(_) => {}
        }
        at = end;
    }
    found
}

/// The key a row is named by, if any.
fn row_key(row: &Value) -> Option<&str> {
    ROW_KEYS
        .iter()
        .find_map(|field| row.get(*field).and_then(Value::as_str))
}

/// Parses line `index` of the collection `rel`.
fn parse_row(line: &str, rel: &Path, index: usize) -> io::Result<Value> {
    serde_json::from_str(line)
        .map_err(|error| io::Error::other(format!("{}:{}: {error}", rel.display(), index + 1)))
}

fn read_document(root: &Path, rel: &Path) -> io::Result<Value> {
    serde_json::from_slice(&fs::read(root.join(rel))?)
        .map_err(|error| io::Error::other(format!("{}: {error}", rel.display())))
}

/// The lines of the file at `path`.
fn count_lines(path: &Path) -> io::Result<usize> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut buffer = [0; 64 * 1024];
    let mut lines = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(lines);
        }
        lines += buffer[..read].iter().filter(|byte| **byte == b'\n').count();
    }
}

/// The layout path `rel`, written with `/` separators, as a relative path
/// with the platform's separator; a trailing `/` is dropped.
fn native(rel: &str) -> PathBuf {
    rel.split('/').filter(|part| !part.is_empty()).collect()
}

/// The regular files in the folder `rel` of `root`, relative to `root` and
/// sorted, below its subfolders too when `deep`; none when it is absent.
fn files(root: &Path, rel: &Path, deep: bool) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(root.join(rel)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let child = rel.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_file() {
            found.push(child);
        } else if kind.is_dir() && deep {
            found.extend(files(root, &child, true)?);
        }
    }
    found.sort();
    Ok(found)
}

//! The git reads of the scan: the identities and the file contents a scope
//! covers, from the repository of the working directory.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, anyhow, bail, ensure};

/// The tree mode of a submodule entry, whose object lives in another
/// repository.
const GITLINK_MODE: &str = "160000";

/// What one scan covers.
#[derive(Debug)]
pub enum Scope<'a> {
    /// Commits `base..head`, the tags pointing at them, and the files
    /// changed in `base...head` as they are at `head`.
    Range { base: &'a str, head: &'a str },
    /// Every commit and tag of every ref, and every file in the index.
    All,
    /// The files staged in the index; no commit exists yet.
    Staged,
}

/// The addresses recorded on one commit or tag.
#[derive(Debug)]
pub struct Identity {
    /// The commit id, or for a tag the id of the tag object (the target
    /// commit for a lightweight tag).
    pub object: String,
    /// Whether this is a tag, whose empty tagger address passes.
    pub is_tag: bool,
    /// Author and committer for a commit; the tagger, empty for a
    /// lightweight tag, for a tag.
    pub emails: Vec<String>,
}

/// One text file to scan.
#[derive(Debug)]
pub struct File {
    /// The repository-relative path.
    pub path: String,
    /// The content, with invalid UTF-8 replaced.
    pub text: String,
}

/// Runs git with `args` and returns its standard output.
fn git(args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("start git {}", args.join(" ")))?;
    ensure!(
        output.status.success(),
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the identities of the commits and tags `scope` covers.
///
/// # Errors
///
/// Returns an error when a git call fails, for example on a revision git
/// cannot resolve, or prints a line of an unexpected shape.
pub fn identities(scope: &Scope<'_>) -> Result<Vec<Identity>> {
    let revisions = match scope {
        Scope::Range { base, head } => format!("{base}..{head}"),
        Scope::All => "--all".to_owned(),
        Scope::Staged => return Ok(Vec::new()),
    };
    let log = git(&[
        "log",
        "--no-show-signature",
        "--format=%H%x00%ae%x00%ce",
        &revisions,
    ])?;
    let mut commits = BTreeSet::new();
    let mut identities = Vec::new();
    for line in log.lines() {
        let [object, author, committer] = fields(line)?;
        commits.insert(object.to_owned());
        identities.push(Identity {
            object: object.to_owned(),
            is_tag: false,
            emails: vec![author.to_owned(), committer.to_owned()],
        });
    }

    let tags = git(&[
        "for-each-ref",
        "refs/tags",
        "--format=%(objectname)%00%(*objectname)%00%(taggeremail)",
    ])?;
    for line in tags.lines() {
        let [object, peeled, tagger] = fields(line)?;
        let target = if peeled.is_empty() { object } else { peeled };
        if matches!(scope, Scope::All) || commits.contains(target) {
            identities.push(Identity {
                object: object.to_owned(),
                is_tag: true,
                emails: vec![
                    tagger
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .to_owned(),
                ],
            });
        }
    }
    Ok(identities)
}

/// Splits a line of three NUL-separated fields.
fn fields(line: &str) -> Result<[&str; 3]> {
    let parts: Vec<&str> = line.split('\0').collect();
    <[&str; 3]>::try_from(parts.as_slice())
        .map_err(|_| anyhow!("git printed a line with {} fields, not 3", parts.len()))
}

/// Reads the text files `scope` covers, in git's path order. Binary files,
/// told by a NUL byte, and submodule entries are skipped.
///
/// # Errors
///
/// Returns an error when a git call fails or its output has an unexpected
/// shape.
pub fn files(scope: &Scope<'_>) -> Result<Vec<File>> {
    const DIFF: [&str; 6] = [
        "--raw",
        "-z",
        "--no-renames",
        "--no-abbrev",
        "--no-relative",
        "--diff-filter=d",
    ];
    let entries = match scope {
        Scope::Range { base, head } => {
            let range = format!("{base}...{head}");
            let mut args = vec!["diff"];
            args.extend(DIFF);
            args.push(&range);
            raw_diff_entries(&git(&args)?)?
        }
        Scope::Staged => {
            let mut args = vec!["diff", "--cached"];
            args.extend(DIFF);
            raw_diff_entries(&git(&args)?)?
        }
        Scope::All => index_entries(&git(&["ls-files", "--stage", "-z"])?)?,
    };
    read_blobs(entries)
}

/// One blob to read: its mode, object id and path.
struct Entry {
    mode: String,
    oid: String,
    path: String,
}

/// Parses `git diff --raw -z`: a `:<mode> <mode> <oid> <oid> <status>`
/// field, then the path, for each changed file.
fn raw_diff_entries(output: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut fields = output.split('\0').filter(|field| !field.is_empty());
    while let Some(meta) = fields.next() {
        let path = fields
            .next()
            .context("git diff printed a change without a path")?;
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [_, mode, _, oid, _] = parts.as_slice() else {
            bail!("git diff printed a change of an unexpected shape");
        };
        entries.push(Entry {
            mode: (*mode).to_owned(),
            oid: (*oid).to_owned(),
            path: path.to_owned(),
        });
    }
    Ok(entries)
}

/// Parses `git ls-files --stage -z`: `<mode> <oid> <stage>\t<path>` per entry.
fn index_entries(output: &str) -> Result<Vec<Entry>> {
    output
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(|record| {
            let (meta, path) = record
                .split_once('\t')
                .context("git ls-files printed an entry without a path")?;
            let [mode, oid, _] = meta.split(' ').collect::<Vec<_>>()[..] else {
                bail!("git ls-files printed an entry of an unexpected shape");
            };
            Ok(Entry {
                mode: mode.to_owned(),
                oid: oid.to_owned(),
                path: path.to_owned(),
            })
        })
        .collect()
}

/// Reads every entry's blob through one `git cat-file --batch`, writing the
/// requests from a second thread so neither pipe fills while the other
/// waits.
fn read_blobs(entries: Vec<Entry>) -> Result<Vec<File>> {
    let entries: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| entry.mode != GITLINK_MODE)
        .collect();
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start git cat-file --batch")?;
    let mut stdin = child
        .stdin
        .take()
        .context("git cat-file has no input pipe")?;
    let request: String = entries
        .iter()
        .map(|entry| format!("{}\n", entry.oid))
        .collect();
    let writer = thread::spawn(move || stdin.write_all(request.as_bytes()));
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .context("git cat-file has no output pipe")?,
    );

    let mut files = Vec::new();
    for entry in entries {
        let mut header = String::new();
        stdout
            .read_line(&mut header)
            .context("read a git cat-file header")?;
        let size = match header.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "blob", size] => size.parse::<usize>().context("read a blob size")?,
            _ => bail!("git cat-file did not find the blob of {}", entry.path),
        };
        // The content is followed by one line feed.
        let mut content = vec![0; size + 1];
        stdout.read_exact(&mut content).context("read a blob")?;
        content.truncate(size);
        if !content.contains(&0) {
            files.push(File {
                path: entry.path,
                text: String::from_utf8_lossy(&content).into_owned(),
            });
        }
    }
    writer
        .join()
        .map_err(|_| anyhow!("the git cat-file writer thread panicked"))?
        .context("write the git cat-file requests")?;
    let status = child.wait().context("wait for git cat-file")?;
    ensure!(status.success(), "git cat-file exited with {status}");
    Ok(files)
}

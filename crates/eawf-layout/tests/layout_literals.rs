//! The layout-literal scan: the fire-proof fixture, the workspace itself,
//! and inline snippets for every way a lexer can misread a string literal.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_layout::lint::{self, Finding};

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The workspace root: two levels above this crate's manifest folder.
fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or(manifest)
        .to_path_buf()
}

/// The line and value of every finding in `source`.
fn found(source: &str) -> Vec<(usize, String)> {
    lint::scan_source(Path::new("snippet.rs"), source)
        .into_iter()
        .map(|finding| (finding.line, finding.literal))
        .collect()
}

/// A temporary folder removed when the test ends, whatever its outcome.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> io::Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "eawf-layout-literals-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    /// Writes `text` to `rel` below the folder, creating its parents.
    fn write(&self, rel: &str, text: &[u8]) -> io::Result<PathBuf> {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, text)?;
        Ok(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn layout_literals_fixture_reports_the_health_record_path_and_exits_1() -> TestResult {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/layout_literals/health.rs.txt");
    let findings = lint::scan_file(&fixture)?;
    assert_eq!(
        findings,
        [Finding {
            file: fixture,
            line: 8,
            literal: ".ea/local/hooks/health.jsonl".to_owned(),
        }]
    );
    assert_eq!(lint::exit_code(&findings), 1);
    Ok(())
}

#[test]
fn layout_literals_workspace_has_none_outside_eawf_layout_and_exits_0() -> TestResult {
    let findings = lint::scan(&workspace_root())?;
    assert_eq!(findings, []);
    assert_eq!(lint::exit_code(&findings), 0);
    Ok(())
}

#[test]
fn layout_literals_scan_walks_member_src_and_skips_layout_xtask_and_tests() -> TestResult {
    let root = Scratch::new("walk")?;
    let hit = r#"pub const P: &str = ".ea/x";"#.as_bytes();
    let model = root.write("crates/eawf-model/src/deep/a.rs", hit)?;
    let store = root.write(
        "crates/eawf-store/src/lib.rs",
        b"\n\nconst Q: &str = \".ea\";\n",
    )?;
    root.write("crates/eawf-layout/src/lib.rs", hit)?;
    root.write("crates/xtask/src/lib.rs", hit)?;
    root.write("crates/eawf-model/tests/t.rs", hit)?;
    root.write("crates/eawf-model/src/notes.txt", hit)?;
    root.write("crates/eawf-model/build.rs", hit)?;
    let findings = lint::scan(&root.0)?;
    assert_eq!(
        findings,
        [
            Finding {
                file: model,
                line: 1,
                literal: ".ea/x".to_owned()
            },
            Finding {
                file: store,
                line: 3,
                literal: ".ea".to_owned()
            },
        ]
    );
    assert_eq!(lint::exit_code(&findings), 1);
    Ok(())
}

#[test]
fn layout_literals_scan_fails_on_a_missing_root_naming_the_path() -> TestResult {
    let root = Scratch::new("missing")?;
    let missing = root.0.join("absent");
    let error = lint::scan(&missing)
        .err()
        .ok_or("scan of a missing root succeeded")?;
    assert_eq!(error.path, missing.join("crates"));
    assert_eq!(error.source.kind(), io::ErrorKind::NotFound);
    Ok(())
}

#[test]
fn layout_literals_scan_file_fails_on_a_missing_or_non_utf8_file() -> TestResult {
    let root = Scratch::new("bad-file")?;
    let missing = root.0.join("absent.rs");
    let error = lint::scan_file(&missing)
        .err()
        .ok_or("missing file scanned")?;
    assert_eq!(error.path, missing);
    assert_eq!(error.source.kind(), io::ErrorKind::NotFound);

    let binary = root.write("binary.rs", &[0x22, 0xff, 0xfe, 0x22])?;
    let error = lint::scan_file(&binary)
        .err()
        .ok_or("non-UTF-8 file scanned")?;
    assert_eq!(error.path, binary);
    assert_eq!(error.source.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn layout_literals_exit_code_is_0_on_none_and_1_on_one_or_more() {
    let one = Finding {
        file: PathBuf::from("a.rs"),
        line: 1,
        literal: ".ea".to_owned(),
    };
    assert_eq!(lint::exit_code(&[]), 0);
    assert_eq!(lint::exit_code(std::slice::from_ref(&one)), 1);
    assert_eq!(lint::exit_code(&[one.clone(), one]), 1);
}

#[test]
fn layout_literals_match_only_the_exact_name_or_a_separator_after_it() {
    assert_eq!(found(""), []);
    assert_eq!(found(r#"let a = "";"#), []);
    assert_eq!(found(r#"let a = ".ea";"#), [(1, ".ea".to_owned())]);
    assert_eq!(found(r#"let a = "x/.ea/y";"#), [(1, "x/.ea/y".to_owned())]);
    assert_eq!(
        found(r#"let a = ".ea\\local";"#),
        [(1, ".ea\\local".to_owned())]
    );
    for quiet in [
        r#"let a = ".e";"#,
        r#"let a = ".eawf/x";"#,
        r#"let a = "x/.ea";"#,
        r#"let a = ".ea ";"#,
        r#"let a = "idea";"#,
        r#"let a = ".EA/x";"#,
        "let a = self.ea; // a field, not a string",
    ] {
        assert_eq!(found(quiet), [], "{quiet}");
    }
}

#[test]
fn layout_literals_skip_line_block_nested_and_doc_comments() {
    let source = r#"
// let a = ".ea/line";
/// let b = ".ea/outer-doc";
//! let c = ".ea/inner-doc";
/* let d = ".ea/block"; */
/** let e = ".ea/block-doc"; */
/* outer /* let f = ".ea/nested"; */ still a comment ".ea/after-nested" */
/* a quote " inside a comment opens no string */ let g = ".ea/code";
let h = 1; // trailing ".ea/trailing"
"#;
    assert_eq!(found(source), [(8, ".ea/code".to_owned())]);
}

#[test]
fn layout_literals_comment_markers_inside_strings_are_text() {
    let source = r#"let a = "// .ea/"; let b = "/* .ea/";
let c = ".ea/after";"#;
    assert_eq!(
        found(source),
        [
            (1, "// .ea/".to_owned()),
            (1, "/* .ea/".to_owned()),
            (2, ".ea/after".to_owned())
        ]
    );
}

#[test]
fn layout_literals_escaped_quotes_and_backslashes_keep_string_bounds() {
    let source = r#"let a = "say \" .ea/inside \" done";
let b = "ends in a backslash \\"; let c = ".ea/next";
let d = "\".ea/x\"";
let e = "quote \" then // not a comment .ea/y";"#;
    assert_eq!(
        found(source),
        [
            (1, "say \" .ea/inside \" done".to_owned()),
            (2, ".ea/next".to_owned()),
            (3, "\".ea/x\"".to_owned()),
            (4, "quote \" then // not a comment .ea/y".to_owned()),
        ]
    );
}

#[test]
fn layout_literals_decode_escapes_before_matching() {
    let source = r#"let a = "\x2eea/x"; let b = "\u{2e}ea"; let c = ".e\
        a/continued"; let d = "\n.ea\t/";"#;
    assert_eq!(
        found(source),
        [
            (1, ".ea/x".to_owned()),
            (1, ".ea".to_owned()),
            (1, ".ea/continued".to_owned())
        ]
    );
}

#[test]
fn layout_literals_read_raw_strings_with_and_without_hashes() {
    let source = r###"let a = r".ea\local";
let b = r#"a "quoted" .ea/x"#;
let c = r##"holds "# and .ea/y"##;
let d = r#"no match"#; let e = ".ea/after";
let r#type = 1; let f = ".ea/raw-ident";"###;
    assert_eq!(
        found(source),
        [
            (1, ".ea\\local".to_owned()),
            (2, "a \"quoted\" .ea/x".to_owned()),
            (3, "holds \"# and .ea/y".to_owned()),
            (4, ".ea/after".to_owned()),
            (5, ".ea/raw-ident".to_owned()),
        ]
    );
}

#[test]
fn layout_literals_read_byte_and_c_strings() {
    let source = r##"let a = b".ea/x"; let b = br#".ea/y"#; let c = c".ea"; let d = cr".ea/z";"##;
    assert_eq!(
        found(source),
        [
            (1, ".ea/x".to_owned()),
            (1, ".ea/y".to_owned()),
            (1, ".ea".to_owned()),
            (1, ".ea/z".to_owned()),
        ]
    );
}

#[test]
fn layout_literals_char_literals_and_lifetimes_open_no_string() {
    let source = r#"let q = '"'; let a = ".ea/one";
let bq = b'"'; let e = '\''; let s = '\\';
fn f<'a>(x: &'a str) -> &'a str { 'outer: loop { break 'outer x; } }
let u = '\u{22}'; let b = ".ea/two";"#;
    assert_eq!(
        found(source),
        [(1, ".ea/one".to_owned()), (4, ".ea/two".to_owned())]
    );
}

#[test]
fn layout_literals_report_the_line_a_multiline_string_starts_on() {
    let source = "\n\nlet a = \"first\nsecond .ea/x\nthird\";\nlet b = \".ea\";\n";
    assert_eq!(
        found(source),
        [
            (3, "first\nsecond .ea/x\nthird".to_owned()),
            (6, ".ea".to_owned())
        ]
    );
}

#[test]
fn layout_literals_unterminated_string_ends_at_end_of_input() {
    assert_eq!(found(r#"let a = ".ea/open"#), [(1, ".ea/open".to_owned())]);
    assert_eq!(
        found(r##"let a = r#".ea/open"##),
        [(1, ".ea/open".to_owned())]
    );
    assert_eq!(found("/* never closed \".ea/x\""), []);
}

//! The contract of `scripts/pc-jail-check.ps1`, read from the script text.
//!
//! The script runs on the operator's Windows PC before a stable release and
//! no PowerShell runs on the Linux test hosts, so each check reads the
//! script and pins the statements that carry the contract: the head sha it
//! takes, the attestation of every downloaded file before anything runs,
//! the two jail rows it runs in order, the `jail.pc_check` row it prints and
//! the scratch folder every write stays in. The names it shares with the
//! rest of the repository (artefact names, test names, row fields, npm
//! package) are read from their sources, so a rename there fails here.
//! Every check is also run against a copy with one defect put in, so a
//! check that cannot fail is seen.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> Result<String> {
    let path = repo_root().join(relative);
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

fn script() -> Result<String> {
    read("scripts/pc-jail-check.ps1")
}

/// The byte offset of `needle` in `text`, which must hold it exactly once.
fn once(text: &str, needle: &str) -> Result<usize> {
    let mut found = text.match_indices(needle).map(|(at, _)| at);
    let Some(at) = found.next() else {
        bail!("missing: {needle}");
    };
    ensure!(found.next().is_none(), "more than once: {needle}");
    Ok(at)
}

/// Checks that the statements occur once each, in the order given.
fn in_order(text: &str, needles: &[&str]) -> Result<()> {
    let mut last: Option<(usize, &str)> = None;
    for needle in needles {
        let at = once(text, needle)?;
        if let Some((before, previous)) = last {
            ensure!(before < at, "{needle} comes before {previous}");
        }
        last = Some((at, needle));
    }
    Ok(())
}

/// The text of the PowerShell function `name`, from its `function` line to
/// the closing brace at the start of a line.
fn function_text<'a>(text: &'a str, name: &str) -> Result<&'a str> {
    let start = once(text, &format!("function {name} {{"))?;
    let end = text[start..]
        .find("\n}")
        .with_context(|| format!("function {name} is not closed"))?;
    Ok(&text[start..start + end + 2])
}

/// The script's top-level steps: everything after the scratch folder is
/// named, where the functions are called in order.
fn main_body(text: &str) -> Result<&str> {
    let start = once(text, "$Scratch = ")?;
    Ok(&text[start..])
}

/// The text inside the script's `param(...)` block, which must be the first
/// statement.
fn param_block(text: &str) -> Result<&str> {
    let start = text.find("param(").context("no param( block")?;
    for line in text[..start].lines() {
        let line = line.trim();
        ensure!(
            line.is_empty() || line.starts_with('#'),
            "statement before the param block: {line}"
        );
    }
    let open = start + "param(".len();
    let mut depth = 1_u32;
    for (offset, byte) in text[open..].bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(&text[open..open + offset]);
                }
            }
            _ => {}
        }
    }
    bail!("param( block is not closed")
}

/// The field names of the store's `jail.pc_check` record, in declared
/// order, read from its source because xtask does not link the store.
fn record_fields(record_source: &str) -> Result<Vec<String>> {
    let start = once(record_source, "pub struct JailPcCheck {")?;
    let end = record_source[start..]
        .find("\n}")
        .context("JailPcCheck is not closed")?;
    let field = Regex::new(r"(?m)^\s*pub (\w+):")?;
    Ok(field
        .captures_iter(&record_source[start..start + end])
        .map(|caps| caps[1].to_owned())
        .collect())
}

/// The two row tests of the Windows jail row test, the jailed run then the
/// jail-off run, read from its source: its first two ignored tests. The
/// script runs these alone, so any further ignored test may follow them.
fn jail_tests(test_source: &str) -> Result<(String, String)> {
    let ignored = Regex::new(r"#\[ignore[^\n]*\n\s*async fn (\w+)\(")?;
    let names: Vec<String> = ignored
        .captures_iter(test_source)
        .map(|caps| caps[1].to_owned())
        .collect();
    let [jail, jail_off, ..] = names.as_slice() else {
        bail!("the jail row test has fewer than two ignored tests: {names:?}");
    };
    ensure!(
        jail_off.starts_with("jail_off_"),
        "the second ignored test is not the jail-off run: {jail_off}"
    );
    Ok((jail.clone(), jail_off.clone()))
}

/// The npm package of the Windows row of the release platform map, read
/// from its source because xtask does not link the release crate.
fn windows_package(platform_source: &str) -> Result<String> {
    let row = Regex::new(r#"triple: "[^"]+",\s*package: "([^"]+)",\s*os: "win32",\s*cpu: "x64","#)?;
    let caps = row
        .captures(platform_source)
        .context("no win32 x64 row in the release platform map")?;
    Ok(caps[1].to_owned())
}

/// The sources the script's shared names come from.
struct Sources {
    gate: String,
    justfile: String,
    record: String,
    jail_test: String,
    platform: String,
}

fn read_sources() -> Result<Sources> {
    Ok(Sources {
        gate: read(".github/workflows/gate.yaml")?,
        justfile: read("justfile")?,
        record: read("crates/eawf-store/src/record.rs")?,
        jail_test: read("crates/eawf-hub/tests/windows_jail_escape.rs")?,
        platform: read("crates/eawf-release/src/platform.rs")?,
    })
}

fn check_parameters(text: &str) -> Result<()> {
    let block = param_block(text)?;
    let declared = Regex::new(r"\]\s*\$(\w+)")?;
    let names: Vec<&str> = declared
        .captures_iter(block)
        .filter_map(|caps| caps.get(1).map(|name| name.as_str()))
        .collect();
    ensure!(names == ["Sha"], "parameters are {names:?}");
    in_order(
        block,
        &[
            "[Parameter(Mandatory = $true)]",
            "[ValidatePattern('^[0-9a-f]{40}$')]",
            "[string]$Sha",
        ],
    )
}

fn check_artefacts(text: &str, sources: &Sources) -> Result<()> {
    for (script_line, gate_line) in [
        (
            "$JailArtefact = \"jail-test-x86_64-$Sha\"",
            "name: jail-test-x86_64-${{ needs.plan.outputs.sha }}",
        ),
        (
            "$DistArtefact = \"dist-$Sha\"",
            "name: dist-${{ needs.plan.outputs.sha }}",
        ),
    ] {
        once(text, script_line)?;
        once(&sources.gate, gate_line).context("in the gate workflow")?;
    }
    once(text, "$Repository = 'Elementarno9/eawf'")?;
    once(
        text,
        &format!("$Package = '{}'", windows_package(&sources.platform)?),
    )?;
    in_order(
        function_text(text, "Find-ArtefactRun")?,
        &[
            "gh api \"repos/$Repository/actions/artifacts?name=$Name\"",
            "select(.expired == false)",
            "throw \"gh api exited $LASTEXITCODE",
            "throw \"no unexpired artefact $Name",
        ],
    )?;
    check_artefact_files(text, sources)
}

/// The binaries the script verifies and runs are exactly the files the
/// jail-test-binary recipe copies and gate-windows attests and uploads.
fn check_artefact_files(text: &str, sources: &Sources) -> Result<()> {
    let listed = Regex::new(r"(?m)^\$TestBinaries = @\(([^)]*)\)$")?;
    let caps = listed.captures(text).context("no $TestBinaries list")?;
    let quoted = Regex::new(r"'([\w-]+)'")?;
    let binaries: Vec<&str> = quoted
        .captures_iter(caps.get(1).map_or("", |list| list.as_str()))
        .filter_map(|caps| caps.get(1).map(|name| name.as_str()))
        .collect();
    ensure!(
        binaries.first() == Some(&"windows_jail_escape"),
        "the test binary is not the first of {binaries:?}"
    );
    let block: String = binaries
        .iter()
        .map(|bin| format!("            jail-test/{bin}.exe\n"))
        .collect();
    for input in ["subject-path", "path"] {
        let attested = format!("\n          {input}: |\n{block}          ");
        once(&sources.gate, &attested)
            .with_context(|| format!("gate-windows {input} is not exactly {binaries:?}"))?;
    }
    let copies = Regex::new(r#"cp "\$exe" "\$1/([\w-]+)\.exe""#)?;
    let copied: Vec<&str> = copies
        .captures_iter(&sources.justfile)
        .filter_map(|caps| caps.get(1).map(|name| name.as_str()))
        .collect();
    ensure!(
        copied == binaries,
        "the jail-test-binary recipe copies {copied:?}, the script verifies {binaries:?}"
    );
    Ok(())
}

fn check_attestation_before_running(text: &str) -> Result<()> {
    in_order(
        function_text(text, "Assert-Attested")?,
        &[
            "@('attestation', 'verify', $Path, '--repo', $Repository)",
            "if ($code -ne 0) { throw \"gh attestation verify exited $code for $Path; no row\" }",
        ],
    )?;
    in_order(
        main_body(text)?,
        &[
            "'--name', $JailArtefact, '--dir', $bin)",
            "foreach ($name in $TestBinaries) {",
            "Assert-Attested (Join-Path $bin \"$name.exe\")",
            "'--name', $DistArtefact, '--dir', $dist)",
            "if ($manifest.sha -cne $Sha) {",
            "foreach ($entry in $manifest.npm) {",
            "if ($entry.name -ceq $Package) {",
            "$archiveSha256 = Get-Digest $archive",
            "if ($archiveSha256 -cne $listed) { throw",
            "Assert-Attested $archive",
            "$jail = Invoke-Row $testExe $JailRow",
            "$jailOff = Invoke-Row $testExe $JailOffRow",
            "Write-Output ($row | ConvertTo-Json -Compress)",
        ],
    )?;
    once(
        text,
        "$TestBinaries = @('windows_jail_escape', 'eawf-jail-probe', 'eawfd')",
    )?;
    // The test binary runs only through the one function, called only for
    // the two rows above.
    once(text, "& $TestExe")?;
    ensure!(
        function_text(text, "Invoke-Row")?.contains("& $TestExe"),
        "the test binary runs outside Invoke-Row"
    );
    let calls = text.matches("Invoke-Row $").count();
    ensure!(calls == 2, "Invoke-Row is called {calls} times");
    Ok(())
}

fn check_rows(text: &str, sources: &Sources) -> Result<()> {
    let (jail, jail_off) = jail_tests(&sources.jail_test)?;
    in_order(
        text,
        &[
            &format!("$JailRow = '{jail}'"),
            &format!("$JailOffRow = '{jail_off}'"),
        ],
    )?;
    in_order(
        function_text(text, "Invoke-Row")?,
        &[
            "& $TestExe --exact $Name --include-ignored --test-threads=1 | ForEach-Object {",
            "if ($_ -ceq \"test $Name ... ok\") { $ran = $true }",
            "$code = $LASTEXITCODE",
            "if ($code -ne 0) { return $code }",
            "if (-not $ran) {",
            "return 1",
        ],
    )?;
    once(
        main_body(text)?,
        "$status = if ($jail -ne 0) { $jail } elseif ($jailOff -ne 0) { $jailOff } else { 0 }",
    )?;
    Ok(())
}

fn check_row_shape(text: &str, sources: &Sources) -> Result<()> {
    let fields = record_fields(&sources.record)?;
    let start = once(text, "$row = [ordered]@{")?;
    let end = text[start..]
        .find("\n    }")
        .context("the row is not closed")?;
    let key = Regex::new(r"(?m)^\s*'(\w+)' = ")?;
    let keys: Vec<String> = key
        .captures_iter(&text[start + "$row = [ordered]@{".len()..start + end])
        .map(|caps| caps[1].to_owned())
        .collect();
    ensure!(
        keys == fields,
        "the row's keys {keys:?} are not the jail.pc_check fields {fields:?}"
    );
    in_order(
        &text[start..start + end],
        &[
            "'sha' = $Sha",
            "'exit' = $status",
            "'windows_build' = $windowsBuild",
            "'binary_sha256' = $binarySha256",
            "'archive_sha256' = $archiveSha256",
            "'at' = (Get-Date).ToUniversalTime().ToString(\"yyyy-MM-dd'T'HH:mm:ss.fff'Z'\", [System.Globalization.CultureInfo]::InvariantCulture)",
        ],
    )?;
    once(
        function_text(text, "Get-Digest")?,
        "return 'sha256:' + (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()",
    )?;
    in_order(
        main_body(text)?,
        &[
            "$testExe = Join-Path $bin 'windows_jail_escape.exe'",
            "Get-ItemProperty -LiteralPath 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion'",
            "$windowsBuild = \"$($current.CurrentBuildNumber).$($current.UBR)\"",
            "$binarySha256 = Get-Digest $testExe",
        ],
    )?;
    // stdout carries the row alone: one Write-Output, every other message
    // through stderr.
    once(text, "Write-Output")?;
    for banned in ["Write-Host", "Write-Information", "Out-Host"] {
        ensure!(!text.contains(banned), "{banned} writes to stdout");
    }
    once(text, "exit $status")?;
    Ok(())
}

/// The variables naming a path inside the scratch folder: `$Scratch` and
/// every variable set by `Join-Path` from one of them.
fn scratch_paths(text: &str) -> Result<BTreeSet<String>> {
    let joined = Regex::new(r"(?m)^\s*(\$\w+) = Join-Path (\$\w+) ")?;
    let mut paths = BTreeSet::from(["$Scratch".to_owned()]);
    loop {
        let before = paths.len();
        for caps in joined.captures_iter(text) {
            if paths.contains(&caps[2]) {
                paths.insert(caps[1].to_owned());
            }
        }
        if paths.len() == before {
            return Ok(paths);
        }
    }
}

fn check_scratch_only(text: &str) -> Result<()> {
    once(
        text,
        "$Scratch = Join-Path ([System.IO.Path]::GetTempPath()) \"eawf-pc-jail-check-$Sha-$PID\"",
    )?;
    let paths = scratch_paths(text)?;
    let redirect = Regex::new(r"\d?>>?\s|\*>")?;
    let writes = [
        "New-Item",
        "Set-Content",
        "Add-Content",
        "Out-File",
        "Copy-Item",
        "Move-Item",
        "Remove-Item",
        "Expand-Archive",
        "Set-ItemProperty",
        "New-ItemProperty",
        "'--dir'",
        "Invoke-WebRequest",
    ];
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let writes = writes.iter().any(|write| line.contains(write)) || redirect.is_match(line);
        ensure!(
            !writes || paths.iter().any(|path| line.contains(path.as_str())),
            "writes outside the scratch folder: {line}"
        );
    }
    // The test's own temporary folders land in the scratch folder too, and
    // the test finds its siblings there instead of building them.
    in_order(
        main_body(text)?,
        &[
            "New-Item -ItemType Directory -Path $Scratch | Out-Null",
            "try {",
            "New-Item -ItemType Directory -Path $tmp | Out-Null",
            "$env:TEMP = $tmp",
            "$env:TMP = $tmp",
            "$env:EAWF_TEST_BIN_DIR = $bin",
            "$jail = Invoke-Row $testExe $JailRow",
            "finally {",
            "[Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')",
            "Remove-Item -LiteralPath $Scratch -Recurse -Force",
        ],
    )?;
    ensure!(
        paths.contains("$tmp") && paths.contains("$bin"),
        "$tmp and $bin are not inside the scratch folder"
    );
    once(
        text,
        "$saved = @{ TEMP = $env:TEMP; TMP = $env:TMP; EAWF_TEST_BIN_DIR = $env:EAWF_TEST_BIN_DIR }",
    )?;
    Ok(())
}

fn check_ascii(text: &str) -> Result<()> {
    if let Some((line, content)) = text.lines().enumerate().find(|(_, line)| !line.is_ascii()) {
        bail!("line {} holds a non-ASCII character: {content}", line + 1);
    }
    Ok(())
}

/// Every check of the script against `sources`.
fn check_all(text: &str, sources: &Sources) -> Result<()> {
    check_parameters(text)?;
    check_artefacts(text, sources)?;
    check_attestation_before_running(text)?;
    check_rows(text, sources)?;
    check_row_shape(text, sources)?;
    check_scratch_only(text)?;
    check_ascii(text)
}

/// Applies `defect` to the real script and returns the check's result on it.
fn on_defect(
    check: impl Fn(&str) -> Result<()>,
    defect: impl Fn(&str) -> String,
) -> Result<Result<()>> {
    let text = script()?;
    let broken = defect(&text);
    ensure!(broken != text, "the defect changed nothing");
    Ok(check(&broken))
}

#[test]
fn pc_jail_check_ps1_meets_its_contract() -> Result<()> {
    check_all(&script()?, &read_sources()?)
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_empty_script() -> Result<()> {
    let sources = read_sources()?;
    assert!(check_parameters("").is_err());
    assert!(check_artefacts("", &sources).is_err());
    assert!(check_attestation_before_running("").is_err());
    assert!(check_rows("", &sources).is_err());
    assert!(check_row_shape("", &sources).is_err());
    assert!(check_scratch_only("").is_err());
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_second_parameter() -> Result<()> {
    let result = on_defect(check_parameters, |text| {
        text.replacen("[string]$Sha", "[string]$Sha,\n    [string]$Repo", 1)
    })?;
    ensure!(result.is_err(), "a second parameter passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_short_sha() -> Result<()> {
    let result = on_defect(check_parameters, |text| text.replacen("{40}", "{7,40}", 1))?;
    ensure!(result.is_err(), "an abbreviated sha passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_artefact_the_gate_does_not_upload() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_artefacts(text, &sources),
        |text| text.replacen("jail-test-x86_64-$Sha", "jail-test-$Sha", 1),
    )?;
    ensure!(result.is_err(), "an artefact name the gate lacks passed");
    let renamed = Sources {
        gate: sources
            .gate
            .replace("jail-test-x86_64-", "jail-test-amd64-"),
        ..read_sources()?
    };
    ensure!(
        check_artefacts(&script()?, &renamed).is_err(),
        "a renamed gate artefact passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_artefact_of_the_test_binary_alone() -> Result<()> {
    let sources = read_sources()?;
    let block = "            jail-test/windows_jail_escape.exe\n            jail-test/eawf-jail-probe.exe\n            jail-test/eawfd.exe\n";
    let single = Sources {
        gate: sources
            .gate
            .replace(
                &format!("subject-path: |\n{block}"),
                "subject-path: jail-test/windows_jail_escape.exe\n",
            )
            .replace(
                &format!("path: |\n{block}"),
                "path: jail-test/windows_jail_escape.exe\n",
            ),
        ..read_sources()?
    };
    ensure!(single.gate != sources.gate, "the defect changed nothing");
    ensure!(
        check_artefacts(&script()?, &single).is_err(),
        "an artefact without the probe and eawfd passed"
    );
    let uncopied = Sources {
        justfile: sources
            .justfile
            .replacen(" && cp \"$exe\" \"$1/eawfd.exe\"", "", 1),
        ..read_sources()?
    };
    ensure!(
        uncopied.justfile != sources.justfile,
        "the defect changed nothing"
    );
    ensure!(
        check_artefacts(&script()?, &uncopied).is_err(),
        "a recipe that copies no eawfd passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_another_package() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_artefacts(text, &sources),
        |text| text.replacen("eawf-win32-x64", "eawf-win32-arm64", 1),
    )?;
    ensure!(result.is_err(), "another npm package passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_unchecked_attestation() -> Result<()> {
    let result = on_defect(check_attestation_before_running, |text| {
        text.replacen(
            "if ($code -ne 0) { throw \"gh attestation",
            "if ($false) { throw \"gh attestation",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "an attestation exit code left unchecked passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_run_before_the_archive_attestation() -> Result<()> {
    let result = on_defect(check_attestation_before_running, |text| {
        let moved = text.replacen("    Assert-Attested $archive\n", "", 1);
        moved.replacen(
            "    $jailOff = Invoke-Row $testExe $JailOffRow\n",
            "    $jailOff = Invoke-Row $testExe $JailOffRow\n    Assert-Attested $archive\n",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "an archive verified after the rows ran passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_unverified_sibling_binary() -> Result<()> {
    let result = on_defect(check_attestation_before_running, |text| {
        text.replacen(", 'eawf-jail-probe'", "", 1)
    })?;
    ensure!(
        result.is_err(),
        "a probe run without its attestation passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_third_test_run() -> Result<()> {
    let result = on_defect(check_attestation_before_running, |text| {
        text.replacen(
            "    $jail = Invoke-Row $testExe $JailRow\n",
            "    $jail = Invoke-Row $testExe $JailRow\n    $null = Invoke-Row $testExe 'j3_fixture'\n",
            1,
        )
    })?;
    ensure!(result.is_err(), "a third test run passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_rows_out_of_order() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_rows(text, &sources),
        |text| {
            text.replacen("$JailRow = '", "$JailRowX = '", 1)
                .replacen("$JailOffRow = '", "$JailRow = '", 1)
                .replacen("$JailRowX = '", "$JailOffRow = '", 1)
        },
    )?;
    ensure!(
        result.is_err(),
        "the jail-off run before the jailed run passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_renamed_jail_test() -> Result<()> {
    let sources = read_sources()?;
    let (jail, jail_off) = jail_tests(&sources.jail_test)?;
    // A test that lost its `#[ignore]` is missing from the ignored ones.
    let jail_off_fn = format!("async fn {jail_off}(");
    let run = format!("#[cfg(any())]\n{jail_off_fn}");
    for (from, to) in [
        (jail.as_str(), "rows_hold_in_the_container"),
        (jail_off.as_str(), "jail_off_fails_other_rows"),
        (jail_off.as_str(), "rows_fail_with_no_jail"),
        (jail_off_fn.as_str(), run.as_str()),
    ] {
        let changed = Sources {
            jail_test: sources.jail_test.replace(from, to),
            ..read_sources()?
        };
        ensure!(
            changed.jail_test != sources.jail_test,
            "{to}: the defect changed nothing"
        );
        ensure!(
            check_rows(&script()?, &changed).is_err(),
            "{to}: a script naming a test the binary no longer has passed"
        );
    }
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_run_without_the_ignored_tests() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_rows(text, &sources),
        |text| text.replacen(" --include-ignored", "", 1),
    )?;
    ensure!(result.is_err(), "a run that skips the ignored rows passed");
    let result = on_defect(
        |text| check_rows(text, &sources),
        |text| text.replacen("if (-not $ran) {", "if ($false) {", 1),
    )?;
    ensure!(result.is_err(), "a run of no test passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_row_field_the_store_lacks() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_row_shape(text, &sources),
        |text| text.replacen("'windows_build' = ", "'build' = ", 1),
    )?;
    ensure!(result.is_err(), "a renamed row field passed");
    let grown = Sources {
        record: sources.record.replacen(
            "    pub at: UtcMillis,\n}\n\n/// The key kinds",
            "    pub at: UtcMillis,\n    pub host: String,\n}\n\n/// The key kinds",
            1,
        ),
        ..read_sources()?
    };
    ensure!(grown.record != sources.record, "the defect changed nothing");
    ensure!(
        check_row_shape(&script()?, &grown).is_err(),
        "a row missing a field the store added passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_an_upper_case_digest() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_row_shape(text, &sources),
        |text| text.replacen(".Hash.ToLowerInvariant()", ".Hash", 1),
    )?;
    ensure!(result.is_err(), "an upper-case digest passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_second_stdout_line() -> Result<()> {
    let sources = read_sources()?;
    let result = on_defect(
        |text| check_row_shape(text, &sources),
        |text| {
            text.replacen(
                "    Write-Output ($row",
                "    Write-Host 'done'\n    Write-Output ($row",
                1,
            )
        },
    )?;
    ensure!(result.is_err(), "a second line on stdout passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_write_outside_the_scratch_folder() -> Result<()> {
    let result = on_defect(check_scratch_only, |text| {
        text.replacen(
            "    $windowsBuild = ",
            "    Set-Content -LiteralPath \"$env:USERPROFILE\\pc-check.txt\" -Value $Sha\n    $windowsBuild = ",
            1,
        )
    })?;
    ensure!(result.is_err(), "a write into the profile passed");
    let result = on_defect(check_scratch_only, |text| {
        text.replacen(
            "$bin = Join-Path $Scratch 'bin'",
            "$bin = Join-Path $env:USERPROFILE 'bin'",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "a download folder outside the scratch folder passed"
    );
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_test_temporaries_outside_the_scratch_folder() -> Result<()> {
    let result = on_defect(check_scratch_only, |text| {
        text.replacen("    $env:TEMP = $tmp\n", "", 1)
    })?;
    ensure!(result.is_err(), "a test writing into the user TEMP passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_scratch_folder_left_behind() -> Result<()> {
    let result = on_defect(check_scratch_only, |text| {
        text.replacen(
            "    Remove-Item -LiteralPath $Scratch -Recurse -Force -ErrorAction SilentlyContinue\n",
            "",
            1,
        )
    })?;
    ensure!(result.is_err(), "a scratch folder left behind passed");
    Ok(())
}

#[test]
fn pc_jail_check_ps1_check_refuses_a_literal_non_ascii_character() -> Result<()> {
    let result = on_defect(check_ascii, |text| {
        text.replacen("# Runs the Windows", "# Runs the E\u{e4} Windows", 1)
    })?;
    ensure!(result.is_err(), "a non-ASCII character passed");
    Ok(())
}

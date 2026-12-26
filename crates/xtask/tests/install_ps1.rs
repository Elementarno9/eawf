//! The contract of `scripts/install.ps1`, read from the script text.
//!
//! No PowerShell runs on the Linux test hosts, so each check reads the
//! script and pins the statements that carry the contract: the parameter
//! block, the checksum comparison, the user-facing texts and the order in
//! which the install steps run. The smoke job of the release workflow runs
//! the script itself on Windows. Every check is also run against a copy of
//! the script with one defect put in, so a check that cannot fail is seen.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;

/// The unsigned-binary notice the installer prints after the checksum check.
const NOTICE: &str = "Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums \
                      matched the release's sums file. Windows SmartScreen may warn when one \
                      first starts.";

/// The refusal when Smart App Control is on.
const SAC_ON: &str = "Smart App Control is on. It blocks unsigned programs such as eawf.exe and \
                      allows no exception for one program. Eä binaries are unsigned in 0.1.0. \
                      See docs/install.md#windows.";

/// The warning when Smart App Control is in evaluation mode.
const SAC_EVALUATION: &str =
    "Smart App Control is in evaluation mode; if Windows turns it on, eawf.exe stops starting.";

/// The line printed when the Smart App Control state cannot be read.
const SAC_UNREAD: &str =
    "Smart App Control state not checked; if Windows blocks eawf.exe, see docs/install.md#windows";

/// How the script spells the product name: as a character code, because
/// Windows PowerShell 5.1 reads a script without a byte order mark in the
/// system code page and would turn a literal `ä` into two other characters.
const BRAND_DEFINITION: &str = "$Brand = \"E$([char]0x00E4)\"";

/// Where the script finds the tar.exe Windows ships, by full path.
const TAR_DEFINITION: &str = "$TarExe = Join-Path $env:SystemRoot 'System32\\tar.exe'";

/// The unpack step and the refusal that must follow it at once, because a
/// native command reports failure only through its exit code.
const TAR_CALL: &str = "& $TarExe -xzf $tarballPath -C $stage";
const TAR_EXIT_CHECK: &str = "if ($LASTEXITCODE -ne 0) {";
const TAR_FAILED: &str =
    "throw \"$TarExe exited $LASTEXITCODE unpacking $tarball; nothing installed\"";

/// The refusal when Windows has no tar.exe.
const TAR_MISSING: &str = "throw \"$TarExe not found; install.ps1 needs the tar.exe of Windows 10 \
                           1803 or later; nothing installed\"";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn raw_script() -> Result<String> {
    let path = repo_root().join("scripts/install.ps1");
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

/// The script with every `$Brand` use replaced by the product name it
/// stands for, so a user-facing text can be compared as it prints.
fn expand(raw: &str) -> String {
    raw.replace("$Brand", "Eä")
}

fn script() -> Result<String> {
    Ok(expand(&raw_script()?))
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

/// The text of the main install function, where the steps run in order.
fn install_body(text: &str) -> Result<&str> {
    function_text(text, "Install-Eawf")
}

/// The text inside the script's `param(...)` block, which must be the first
/// statement so the script runs both as a file and as a script block.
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

fn check_parameters(text: &str) -> Result<()> {
    let block = param_block(text)?;
    let declared = Regex::new(r"\]\s*\$(\w+)")?;
    let names: Vec<&str> = declared
        .captures_iter(block)
        .filter_map(|caps| caps.get(1).map(|name| name.as_str()))
        .collect();
    ensure!(
        names == ["Channel", "Version", "Prefix", "NoSetup"],
        "parameters are {names:?}"
    );
    in_order(
        block,
        &[
            "[ValidateSet('latest', 'next')]",
            "[string]$Channel = 'latest'",
            "[string]$Version",
            "[ValidateNotNullOrEmpty()]",
            "[string]$Prefix = \"$env:LOCALAPPDATA\\Programs\\eawf\"",
            "[switch]$NoSetup",
        ],
    )
}

fn check_checksum(text: &str) -> Result<()> {
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "Save-Url \"$releaseUrl/$tarball\" $tarballPath",
            "Save-Url \"$releaseUrl/SHA256SUMS\" $sumsPath",
            "$expected = Find-Checksum $sumsPath $tarball",
            "throw \"no checksum for $tarball in SHA256SUMS; nothing installed\"",
            "(Get-FileHash -LiteralPath $tarballPath -Algorithm SHA256).Hash",
            "if ($actual -ne $expected) {",
            "throw \"checksum mismatch for $tarball; nothing installed\"",
            "New-Item -ItemType Directory -Force -Path $Prefix",
            TAR_CALL,
        ],
    )?;
    // Before the check, the script may write only into its temporary folder.
    let checked = once(
        body,
        "throw \"checksum mismatch for $tarball; nothing installed\"",
    )?;
    for line in body[..checked].lines() {
        let writes = [
            "New-Item",
            "Move-Noted",
            "Remove-Item",
            "& $TarExe",
            "Copy-Item",
        ]
        .iter()
        .any(|write| line.contains(write));
        ensure!(
            !writes || line.contains("$work"),
            "writes outside the temporary folder before the checksum check: {}",
            line.trim()
        );
    }
    Ok(())
}

fn check_notice(text: &str) -> Result<()> {
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "throw \"checksum mismatch for $tarball; nothing installed\"",
            &format!("Write-Host \"{NOTICE}\""),
            "New-Item -ItemType Directory -Force -Path $Prefix",
        ],
    )
}

fn check_ascii(raw: &str) -> Result<()> {
    if let Some((line, text)) = raw.lines().enumerate().find(|(_, text)| !text.is_ascii()) {
        bail!("line {} holds a non-ASCII character: {text}", line + 1);
    }
    once(raw, BRAND_DEFINITION)?;
    Ok(())
}

/// The npm package of the Windows row of the release platform map, read
/// from its source because xtask does not link the release crate.
fn windows_package() -> Result<String> {
    let path = repo_root().join("crates/eawf-release/src/platform.rs");
    let source = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let row = Regex::new(r#"triple: "[^"]+",\s*package: "([^"]+)",\s*os: "win32",\s*cpu: "x64","#)?;
    let caps = row
        .captures(&source)
        .context("no win32 x64 row in the release platform map")?;
    Ok(caps[1].to_owned())
}

fn check_platform(text: &str, package: &str) -> Result<()> {
    once(text, &format!("$Package = '{package}'"))?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "foreach ($entry in $manifest.npm) {",
            "if ($entry.name -ceq $Package) {",
            "$tarball = [string]$entry.tarball",
            "$tarball -notmatch '^[A-Za-z0-9_-][A-Za-z0-9._-]*\\.tgz$'",
            TAR_CALL,
            "$folder = Join-Path $stage 'package\\bin'",
        ],
    )
}

fn check_tar(text: &str) -> Result<()> {
    once(text, TAR_DEFINITION)?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "if (-not (Test-Path -LiteralPath $TarExe -PathType Leaf)) {",
            TAR_MISSING,
            "Save-Url \"$releaseUrl/release-manifest.json\" $manifestPath",
            "New-Item -ItemType Directory -Path $stage | Out-Null",
            TAR_CALL,
            TAR_FAILED,
        ],
    )?;
    let call = once(body, TAR_CALL)?;
    let failed = once(body, TAR_FAILED)?;
    ensure!(
        body[call + TAR_CALL.len()..failed].trim() == TAR_EXIT_CHECK,
        "the unpack step is not followed at once by its exit code check"
    );
    if let Some(line) = text.lines().map(str::trim).find(|line| {
        line.starts_with("tar ") || line.starts_with("tar.exe ") || line.starts_with("& tar")
    }) {
        bail!("tar runs by name, not by its System32 path: {line}");
    }
    Ok(())
}

fn check_release_urls(text: &str) -> Result<()> {
    once(text, "$Repository = 'Elementarno9/eawf'")?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "Read-Api \"https://api.github.com/repos/$Repository/releases/latest\"",
            "Read-Api \"https://api.github.com/repos/$Repository/releases?per_page=30\"",
            "$releaseUrl = \"https://github.com/$Repository/releases/download/v$Version\"",
            "Save-Url \"$releaseUrl/release-manifest.json\" $manifestPath",
        ],
    )
}

fn check_smart_app_control(text: &str) -> Result<()> {
    in_order(
        function_text(text, "Get-SmartAppControlState")?,
        &[
            "Get-ItemProperty -LiteralPath 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\CI\\Policy' -Name VerifiedAndReputablePolicyState",
            "0 { return 'off' }",
            "1 { return 'on' }",
            "2 { return 'evaluation' }",
            "return 'unknown'",
        ],
    )?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "throw \"unsupported platform:",
            "switch (Get-SmartAppControlState) {",
            &format!("'on' {{ throw \"{SAC_ON}\" }}"),
            &format!("'evaluation' {{ Write-Host \"{SAC_EVALUATION}\" }}"),
            &format!("'unknown' {{ Write-Host '{SAC_UNREAD}' }}"),
            "Read-Api \"https://api.github.com/repos/$Repository/releases/latest\"",
        ],
    )?;
    let guard = once(body, "switch (Get-SmartAppControlState) {")?;
    for step in ["Read-Api ", "Save-Url ", "New-Item", "Move-Noted"] {
        if let Some(at) = body.find(step) {
            ensure!(at > guard, "{step} runs before the Smart App Control check");
        }
    }
    Ok(())
}

/// Checks that each program is renamed to a unique name before its successor
/// takes its place, that every rename is a noted one, and that the older
/// programs are deleted only once all are replaced.
fn check_rename(text: &str) -> Result<()> {
    once(text, "$Binaries = @('eawf', 'eawfd', 'eawf-hook')")?;
    in_order(
        install_body(text)?,
        &[
            "$target = Join-Path $Prefix \"$bin.exe\"",
            "if (Test-Path -LiteralPath $target) {",
            "Move-Noted $target \"$target.$([guid]::NewGuid().ToString('N')).old\" $target $moves",
            "Move-Noted (Join-Path $folder \"$bin.exe\") $target $target $moves",
            "$replaced = $true",
            "Get-ChildItem -LiteralPath $Prefix -Filter \"$bin.exe*.old\" -File",
            "Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue",
        ],
    )
}

/// Checks that the worker bundle is looked for with the programs, before
/// anything moves, and is swapped as one folder before any program is
/// replaced.
fn check_bundle(text: &str) -> Result<()> {
    once(
        text,
        "$BundleFiles = @('worker-claude.mjs', 'package-lock.json')",
    )?;
    let body = install_body(text)?;
    let refusal =
        "throw \"tarball $tarball has no package\\bin\\worker-claude\\$file; nothing installed\"";
    in_order(
        body,
        &[
            "$folder = Join-Path $stage 'package\\bin'",
            "foreach ($file in $BundleFiles) {",
            "if (-not (Test-Path -LiteralPath (Join-Path $folder \"worker-claude\\$file\") -PathType Leaf)) {",
            refusal,
            "$bundle = Join-Path $Prefix 'worker-claude'",
            "if (Test-Path -LiteralPath $bundle) {",
            "Move-Noted $bundle (Join-Path $stage 'old-worker-claude') $bundle $moves",
            "Move-Noted (Join-Path $folder 'worker-claude') $bundle $bundle $moves",
            "Move-Noted $target ",
        ],
    )?;
    let checked = once(body, refusal)?;
    ensure!(
        body.find("Move-Noted").is_some_and(|first| first > checked),
        "a file moves before the bundle is looked for"
    );
    Ok(())
}

/// Checks that a failed or cut-off replacement is taken back: every rename
/// is noted before it runs, a failed one undoes them all, the last first,
/// and names its file, and the folder that holds the older bundle goes only
/// when nothing is left in it. `Move-Item` is refused everywhere, as it
/// copies and deletes a folder file by file when a program holds a file of
/// it open.
fn check_put_back(text: &str) -> Result<()> {
    ensure!(
        !text
            .lines()
            .any(|line| !line.trim_start().starts_with('#') && line.contains("Move-Item")),
        "Move-Item moves a file"
    );
    in_order(
        function_text(text, "Undo-Moves")?,
        &[
            "for ($i = $Moves.Count - 1; $i -ge 0; $i--) {",
            "if (Test-Path -LiteralPath $move.To) {",
            "[System.IO.Directory]::Move($move.To, $move.From)",
            "$Moves.RemoveAt($i)",
            "\"$($move.From) is now $($move.To)\"",
        ],
    )?;
    in_order(
        function_text(text, "Move-Noted")?,
        &[
            "$Moves.Add(@{ From = $From; To = $To })",
            "[System.IO.Directory]::Move($From, $To)",
            "$stuck = @(Undo-Moves $Moves)",
            "throw \"cannot replace ${Target}: $reason The earlier install could not be put back whole: $($stuck -join '; ')\"",
            "throw \"cannot replace ${Target}: $reason A running program may hold it open; nothing installed\"",
        ],
    )?;
    in_order(
        install_body(text)?,
        &[
            "$replaced = $false",
            "$replaced = $true",
            "} finally {",
            "if (-not $replaced) { $stuck = @(Undo-Moves $moves) }",
            "if ($stage -and -not $stuck) {",
            "Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue",
        ],
    )
}

fn check_user_path(text: &str) -> Result<()> {
    in_order(
        function_text(text, "Add-UserPath")?,
        &[
            "[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)",
            "$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)",
            "$kind = $key.GetValueKind('Path')",
            "return",
            "$key.SetValue('Path', $joined, $kind)",
            "Write-Host \"added $Dir to your user Path; open a new terminal\"",
        ],
    )?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "Move-Noted (Join-Path $folder \"$bin.exe\") $target $target $moves",
            "Add-UserPath $Prefix",
            "if (-not $NoSetup) {",
        ],
    )
}

/// Applies `defect` to the real script and returns the check's result on it.
fn on_defect(check: fn(&str) -> Result<()>, defect: impl Fn(&str) -> String) -> Result<Result<()>> {
    let text = script()?;
    let broken = defect(&text);
    ensure!(broken != text, "the defect changed nothing");
    Ok(check(&broken))
}

#[test]
fn install_ps1_contract_declares_exactly_the_four_parameters() -> Result<()> {
    check_parameters(&script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_fifth_parameter() -> Result<()> {
    let result = on_defect(check_parameters, |text| {
        text.replacen(
            "[switch]$NoSetup",
            "[switch]$NoSetup,\n    [switch]$Force",
            1,
        )
    })?;
    ensure!(result.is_err(), "a fifth parameter passed");
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_another_default_channel() -> Result<()> {
    let result = on_defect(check_parameters, |text| {
        text.replacen("$Channel = 'latest'", "$Channel = 'next'", 1)
    })?;
    ensure!(result.is_err(), "a default channel of next passed");
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_a_statement_before_the_param_block() -> Result<()> {
    let result = on_defect(check_parameters, |text| {
        text.replacen("param(", "Set-StrictMode -Version 2\nparam(", 1)
    })?;
    ensure!(result.is_err(), "a statement before param( passed");
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_an_empty_script() {
    assert!(check_parameters("").is_err());
    assert!(check_checksum("").is_err());
    assert!(check_smart_app_control("").is_err());
    assert!(check_tar("").is_err());
    assert!(check_bundle("").is_err());
}

#[test]
fn install_ps1_contract_verifies_the_tarball_with_get_filehash_before_writing() -> Result<()> {
    check_checksum(&script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_write_before_the_checksum() -> Result<()> {
    let result = on_defect(check_checksum, |text| {
        text.replacen(
            "    $expected = Find-Checksum $sumsPath $tarball",
            "    New-Item -ItemType Directory -Force -Path $Prefix | Out-Null\n    $expected = Find-Checksum $sumsPath $tarball",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "a write into the prefix before the check passed"
    );
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_an_unpack_before_the_checksum() -> Result<()> {
    let result = on_defect(check_checksum, |text| {
        text.replacen(
            "    $expected = Find-Checksum $sumsPath $tarball",
            "    & $TarExe -xzf $tarballPath -C $Prefix\n    $expected = Find-Checksum $sumsPath $tarball",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "an unpack into the prefix before the check passed"
    );
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_another_hash_algorithm() -> Result<()> {
    let result = on_defect(check_checksum, |text| {
        text.replacen("-Algorithm SHA256", "-Algorithm SHA1", 1)
    })?;
    ensure!(result.is_err(), "SHA1 passed");
    Ok(())
}

#[test]
fn install_ps1_contract_prints_the_unsigned_binary_notice_after_the_check() -> Result<()> {
    check_notice(&script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_notice_one_byte_off() -> Result<()> {
    let result = on_defect(check_notice, |text| {
        text.replacen("first starts.", "first starts", 1)
    })?;
    ensure!(result.is_err(), "a notice without its last period passed");
    Ok(())
}

#[test]
fn install_ps1_contract_keeps_the_script_ascii() -> Result<()> {
    check_ascii(&raw_script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_literal_umlaut() -> Result<()> {
    let raw = raw_script()?;
    let broken = raw.replacen("E$([char]0x00E4)", "Eä", 1);
    ensure!(broken != raw, "the defect changed nothing");
    ensure!(check_ascii(&broken).is_err(), "a literal ä passed");
    Ok(())
}

#[test]
fn install_ps1_contract_installs_the_npm_tarball_of_the_windows_row() -> Result<()> {
    check_platform(&script()?, &windows_package()?)
}

#[test]
fn install_ps1_contract_check_refuses_another_package() -> Result<()> {
    let package = windows_package()?;
    let text = script()?;
    let broken = text.replacen(&package, "@elementarno/eawf-win32-arm64", 1);
    ensure!(broken != text, "the defect changed nothing");
    ensure!(
        check_platform(&broken, &package).is_err(),
        "another package passed"
    );
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_the_plain_archive() -> Result<()> {
    let package = windows_package()?;
    let text = script()?;
    let broken = text.replacen(
        "foreach ($entry in $manifest.npm) {",
        "foreach ($entry in $manifest.artefacts) {",
        1,
    );
    ensure!(broken != text, "the defect changed nothing");
    ensure!(
        check_platform(&broken, &package).is_err(),
        "a pick from the artefacts passed"
    );
    Ok(())
}

#[test]
fn install_ps1_contract_unpacks_with_the_system32_tar_and_checks_its_exit_code() -> Result<()> {
    check_tar(&script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_tar_found_on_path() -> Result<()> {
    let result = on_defect(check_tar, |text| {
        text.replacen(TAR_DEFINITION, "$TarExe = 'tar.exe'", 1)
    })?;
    ensure!(result.is_err(), "a tar.exe found on Path passed");
    let result = on_defect(check_tar, |text| {
        text.replacen(TAR_CALL, "tar -xzf $tarballPath -C $stage", 1)
    })?;
    ensure!(result.is_err(), "a tar called by name passed");
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_an_unchecked_tar_exit_code() -> Result<()> {
    let result = on_defect(check_tar, |text| {
        text.replacen(
            &format!("{TAR_CALL}\n        {TAR_EXIT_CHECK}"),
            &format!("{TAR_CALL}\n        if ($false) {{"),
            1,
        )
    })?;
    ensure!(result.is_err(), "a tar exit code left unchecked passed");
    Ok(())
}

#[test]
fn install_ps1_contract_check_refuses_a_missing_tar_message_without_the_windows_release()
-> Result<()> {
    let result = on_defect(check_tar, |text| {
        text.replacen("Windows 10 1803 or later", "a newer Windows", 1)
    })?;
    ensure!(
        result.is_err(),
        "a missing tar.exe message without its Windows release passed"
    );
    Ok(())
}

#[test]
fn install_ps1_contract_reads_the_pinned_release_urls() -> Result<()> {
    check_release_urls(&script()?)
}

#[test]
fn install_ps1_smart_app_control_reads_the_state_before_resolving_the_version() -> Result<()> {
    check_smart_app_control(&script()?)
}

#[test]
fn install_ps1_smart_app_control_check_refuses_a_download_before_the_guard() -> Result<()> {
    let result = on_defect(check_smart_app_control, |text| {
        text.replacen(
            "    switch (Get-SmartAppControlState) {",
            "    Save-Url 'https://example.invalid/x' $work\n    switch (Get-SmartAppControlState) {",
            1,
        )
    })?;
    ensure!(result.is_err(), "a download before the guard passed");
    Ok(())
}

#[test]
fn install_ps1_smart_app_control_check_refuses_an_on_branch_that_installs() -> Result<()> {
    let result = on_defect(check_smart_app_control, |text| {
        text.replacen(
            &format!("'on' {{ throw \"{SAC_ON}\" }}"),
            &format!("'on' {{ Write-Host \"{SAC_ON}\" }}"),
            1,
        )
    })?;
    ensure!(result.is_err(), "an on branch that goes on passed");
    Ok(())
}

#[test]
fn install_ps1_smart_app_control_check_refuses_a_missing_fallback() -> Result<()> {
    let result = on_defect(check_smart_app_control, |text| {
        text.replacen("    return 'unknown'\n", "", 1)
    })?;
    ensure!(result.is_err(), "an unread state with no fallback passed");
    Ok(())
}

#[test]
fn install_ps1_smart_app_control_renames_a_present_binary_before_the_move() -> Result<()> {
    check_rename(&script()?)
}

#[test]
fn install_ps1_smart_app_control_check_refuses_a_move_before_the_rename() -> Result<()> {
    let unique = "$target.$([guid]::NewGuid().ToString('N')).old";
    let rename = format!("Move-Noted $target \"{unique}\" $target $moves");
    let result = on_defect(check_rename, |text| text.replacen(&rename, "", 1))?;
    ensure!(result.is_err(), "a move with no rename passed");
    let result = on_defect(check_rename, |text| text.replacen(unique, "$target.old", 1))?;
    ensure!(result.is_err(), "a name an older hub may hold passed");
    Ok(())
}

#[test]
fn install_ps1_worker_bundle_is_swapped_as_one_folder_before_the_programs() -> Result<()> {
    check_bundle(&script()?)
}

#[test]
fn install_ps1_worker_bundle_check_refuses_a_partial_or_unguarded_swap() -> Result<()> {
    for (from, to) in [
        (
            "@('worker-claude.mjs', 'package-lock.json')",
            "@('worker-claude.mjs')",
        ),
        (
            "throw \"tarball $tarball has no package\\bin\\worker-claude\\$file; nothing installed\"",
            "Write-Host \"no $file\"",
        ),
        (
            "Move-Noted $bundle (Join-Path $stage 'old-worker-claude') $bundle $moves",
            "Remove-Item -LiteralPath $bundle -Recurse -Force",
        ),
        (
            "        foreach ($file in $BundleFiles) {",
            "        Move-Noted $folder $Prefix $Prefix $moves\n        foreach ($file in $BundleFiles) {",
        ),
    ] {
        let result = on_defect(check_bundle, |text| text.replacen(from, to, 1))?;
        ensure!(result.is_err(), "the check passed {to:?}");
    }
    Ok(())
}

#[test]
fn install_ps1_puts_the_earlier_install_back_when_a_move_fails() -> Result<()> {
    check_put_back(&script()?)
}

#[test]
fn install_ps1_put_back_check_refuses_a_failure_that_leaves_a_mix() -> Result<()> {
    for (from, to) in [
        (
            "[System.IO.Directory]::Move($From, $To)",
            "Move-Item -LiteralPath $From -Destination $To",
        ),
        (
            "        $stuck = @(Undo-Moves $Moves)\n",
            "        $stuck = @()\n",
        ),
        (
            "for ($i = $Moves.Count - 1; $i -ge 0; $i--) {",
            "for ($i = 0; $i -lt $Moves.Count; $i++) {",
        ),
        ("if (-not $replaced) { $stuck = @(Undo-Moves $moves) }", ""),
        ("            $Moves.RemoveAt($i)\n", ""),
        ("if ($stage -and -not $stuck) {", "if ($stage) {"),
    ] {
        let result = on_defect(check_put_back, |text| text.replacen(from, to, 1))?;
        ensure!(result.is_err(), "the check passed {to:?}");
    }
    Ok(())
}

#[test]
fn install_ps1_smart_app_control_appends_a_missing_prefix_to_the_user_path() -> Result<()> {
    check_user_path(&script()?)
}

#[test]
fn install_ps1_smart_app_control_check_refuses_a_path_write_that_drops_the_value_type() -> Result<()>
{
    let result = on_defect(check_user_path, |text| {
        text.replacen(
            "$key.SetValue('Path', $joined, $kind)",
            "$key.SetValue('Path', $joined)",
            1,
        )
    })?;
    ensure!(
        result.is_err(),
        "a Path write without its value type passed"
    );
    Ok(())
}

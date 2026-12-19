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
            "Save-Url \"$releaseUrl/$archive\" $archivePath",
            "Save-Url \"$releaseUrl/SHA256SUMS\" $sumsPath",
            "$expected = Find-Checksum $sumsPath $archive",
            "throw \"no checksum for $archive in SHA256SUMS; nothing installed\"",
            "(Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash",
            "if ($actual -ne $expected) {",
            "throw \"checksum mismatch for $archive; nothing installed\"",
            "New-Item -ItemType Directory -Force -Path $Prefix",
            "Expand-Archive -LiteralPath $archivePath -DestinationPath $stage",
        ],
    )?;
    // Before the check, the script may write only into its temporary folder.
    let checked = once(
        body,
        "throw \"checksum mismatch for $archive; nothing installed\"",
    )?;
    for line in body[..checked].lines() {
        let writes = [
            "New-Item",
            "Move-Item",
            "Remove-Item",
            "Expand-Archive",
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
            "throw \"checksum mismatch for $archive; nothing installed\"",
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

/// The triple and archive name of the Windows row of the release platform
/// map, read from its source because xtask does not link the release crate.
fn windows_platform() -> Result<(String, String)> {
    let path = repo_root().join("crates/eawf-release/src/platform.rs");
    let source = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let row = Regex::new(
        r#"triple: "([^"]+)",\s*package: "[^"]+",\s*os: "win32",\s*cpu: "x64",\s*archive: "([^"]+)","#,
    )?;
    let caps = row
        .captures(&source)
        .context("no win32 x64 row in the release platform map")?;
    Ok((caps[1].to_owned(), caps[2].to_owned()))
}

fn check_platform(text: &str, triple: &str, archive: &str) -> Result<()> {
    once(text, &format!("$Triple = '{triple}'"))?;
    let extension = archive
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .context("archive name has no extension")?;
    ensure!(
        archive == format!("eawf-{triple}.{extension}"),
        "archive {archive} is not named after {triple}"
    );
    once(
        text,
        &format!("$archive -notmatch '^[A-Za-z0-9_-][A-Za-z0-9._-]*\\.{extension}$'"),
    )?;
    once(
        text,
        &format!("$folder = Join-Path $stage ($archive -replace '\\.{extension}$', '')"),
    )?;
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
    for step in ["Read-Api ", "Save-Url ", "New-Item", "Move-Item"] {
        if let Some(at) = body.find(step) {
            ensure!(at > guard, "{step} runs before the Smart App Control check");
        }
    }
    Ok(())
}

fn check_rename(text: &str) -> Result<()> {
    once(text, "$Binaries = @('eawf', 'eawfd', 'eawf-hook')")?;
    let body = install_body(text)?;
    in_order(
        body,
        &[
            "Get-ChildItem -LiteralPath $Prefix -Filter '*.exe.old' -File",
            "Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue",
            "foreach ($bin in $Binaries) {",
            "$target = Join-Path $Prefix \"$bin.exe\"",
            "if (Test-Path -LiteralPath $target) {",
            "Move-Item -LiteralPath $target -Destination \"$target.old\" -Force",
            "Move-Item -LiteralPath (Join-Path $folder \"$bin.exe\") -Destination $target",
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
            "Move-Item -LiteralPath (Join-Path $folder \"$bin.exe\") -Destination $target",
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
}

#[test]
fn install_ps1_contract_verifies_the_archive_with_get_filehash_before_writing() -> Result<()> {
    check_checksum(&script()?)
}

#[test]
fn install_ps1_contract_check_refuses_a_write_before_the_checksum() -> Result<()> {
    let result = on_defect(check_checksum, |text| {
        text.replacen(
            "    $expected = Find-Checksum $sumsPath $archive",
            "    New-Item -ItemType Directory -Force -Path $Prefix | Out-Null\n    $expected = Find-Checksum $sumsPath $archive",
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
fn install_ps1_contract_installs_the_windows_row_of_the_platform_map() -> Result<()> {
    let (triple, archive) = windows_platform()?;
    check_platform(&script()?, &triple, &archive)
}

#[test]
fn install_ps1_contract_check_refuses_another_triple() -> Result<()> {
    let (triple, archive) = windows_platform()?;
    let text = script()?;
    let broken = text.replacen(&triple, "aarch64-pc-windows-msvc", 1);
    ensure!(broken != text, "the defect changed nothing");
    ensure!(
        check_platform(&broken, &triple, &archive).is_err(),
        "another triple passed"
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
    let rename = "Move-Item -LiteralPath $target -Destination \"$target.old\" -Force";
    let result = on_defect(check_rename, |text| text.replacen(rename, "", 1))?;
    ensure!(result.is_err(), "a move with no rename passed");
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

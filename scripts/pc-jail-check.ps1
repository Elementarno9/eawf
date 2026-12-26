# Runs the Windows jail rows of one gated commit on this PC and prints its
# jail.pc_check row.
#
#   pc-jail-check.ps1 -Sha <40 hex digits>
#
# It downloads the gate's attested jail test artefact and dist archive of
# that commit, refuses to go on unless `gh attestation verify` passes for
# every file of both, then runs from the test binary the jailed run (every
# row holds) and the jail-off run (exactly the expected rows escape). It
# prints one JSON line on stdout, the jail.pc_check row {sha, exit,
# windows_build, binary_sha256, archive_sha256, at}; every other message
# goes to stderr. The logged-in edit check with the release
# archive stays a step of its own.
#
# Nothing is built here: the test finds its probe and eawfd beside it, in
# the artefact. Every file it writes, the test's temporary folders
# included, lies in one scratch folder, removed at the end.
# Exit 1 with no row on a missing tool, a download or an attestation
# failure; otherwise the row's exit, 0 only when both runs passed.
#
# Needs: gh logged in with read access to the repository, Node and Git for
# Windows on PATH, a logged-in desktop session. The script holds ASCII
# only, so Windows PowerShell 5.1 reads it as written.

param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9a-f]{40}$')]
    [string]$Sha
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$Repository = 'Elementarno9/eawf'
$Package = '@elementarno/eawf-win32-x64'
$JailArtefact = "jail-test-x86_64-$Sha"
$DistArtefact = "dist-$Sha"
$TestBinaries = @('windows_jail_escape', 'eawf-jail-probe', 'eawfd')
$JailRow = 'rows_hold_inside_the_mxc_container_of_the_hub_run_launch'
$JailOffRow = 'jail_off_fails_exactly_rows_j2_to_j12_j15_and_j16'

# Writes a progress line to stderr, so stdout carries the row alone.
function Write-Note {
    param([string]$Text)
    [Console]::Error.WriteLine($Text)
}

# Runs a native command with its stdout sent to stderr and returns its exit
# code. Its stderr is left unredirected: Windows PowerShell 5.1 turns
# redirected native stderr lines into errors, which 'Stop' would throw.
function Invoke-Native {
    param([string]$Program, [string[]]$Arguments)
    & $Program @Arguments | ForEach-Object { [Console]::Error.WriteLine($_) }
    return $LASTEXITCODE
}

# Returns the id of the newest workflow run holding the unexpired artefact
# $Name, or throws when there is none.
function Find-ArtefactRun {
    param([string]$Name)
    $runId = & gh api "repos/$Repository/actions/artifacts?name=$Name" --jq '[.artifacts[] | select(.expired == false)] | sort_by(.created_at) | last | .workflow_run.id // empty'
    if ($LASTEXITCODE -ne 0) { throw "gh api exited $LASTEXITCODE looking up artefact $Name; no row" }
    if (-not $runId) { throw "no unexpired artefact $Name in $Repository; no row" }
    return [string]$runId
}

# Refuses the file $Path unless its build provenance attestation verifies.
function Assert-Attested {
    param([string]$Path)
    $code = Invoke-Native 'gh' @('attestation', 'verify', $Path, '--repo', $Repository)
    if ($code -ne 0) { throw "gh attestation verify exited $code for $Path; no row" }
}

# Returns the digest of the file $Path as the store writes one.
function Get-Digest {
    param([string]$Path)
    return 'sha256:' + (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

# Runs the one ignored test $Name of the test binary and returns its exit
# code, or 1 when the binary ran no test of that name: a filter matching
# nothing exits 0.
function Invoke-Row {
    param([string]$TestExe, [string]$Name)
    $ran = $false
    & $TestExe --exact $Name --include-ignored --test-threads=1 | ForEach-Object {
        if ($_ -ceq "test $Name ... ok") { $ran = $true }
        [Console]::Error.WriteLine($_)
    }
    $code = $LASTEXITCODE
    if ($code -ne 0) { return $code }
    if (-not $ran) {
        Write-Note "$Name did not run in $TestExe"
        return 1
    }
    return 0
}

foreach ($tool in @('gh', 'node', 'git')) {
    if (-not (Get-Command $tool -CommandType Application -ErrorAction SilentlyContinue)) {
        throw "$tool not found on PATH; no row"
    }
}

$Scratch = Join-Path ([System.IO.Path]::GetTempPath()) "eawf-pc-jail-check-$Sha-$PID"
$bin = Join-Path $Scratch 'bin'
$dist = Join-Path $Scratch 'dist'
$tmp = Join-Path $Scratch 'tmp'
$saved = @{ TEMP = $env:TEMP; TMP = $env:TMP; EAWF_TEST_BIN_DIR = $env:EAWF_TEST_BIN_DIR }
$status = 1
New-Item -ItemType Directory -Path $Scratch | Out-Null
try {
    $jailRun = Find-ArtefactRun $JailArtefact
    $code = Invoke-Native 'gh' @('run', 'download', $jailRun, '--repo', $Repository, '--name', $JailArtefact, '--dir', $bin)
    if ($code -ne 0) { throw "gh run download exited $code for $JailArtefact; no row" }
    foreach ($name in $TestBinaries) {
        Assert-Attested (Join-Path $bin "$name.exe")
    }
    $testExe = Join-Path $bin 'windows_jail_escape.exe'

    $distRun = Find-ArtefactRun $DistArtefact
    $code = Invoke-Native 'gh' @('run', 'download', $distRun, '--repo', $Repository, '--name', $DistArtefact, '--dir', $dist)
    if ($code -ne 0) { throw "gh run download exited $code for $DistArtefact; no row" }
    $manifest = Get-Content -LiteralPath (Join-Path $dist 'release-manifest.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($manifest.sha -cne $Sha) { throw "$DistArtefact holds the manifest of $($manifest.sha); no row" }
    $tarball = $null
    foreach ($entry in $manifest.npm) {
        if ($entry.name -ceq $Package) {
            $tarball = [string]$entry.tarball
            break
        }
    }
    if (-not $tarball) { throw "$DistArtefact has no npm package $Package; no row" }
    if ($tarball -notmatch '^[A-Za-z0-9_-][A-Za-z0-9._-]*\.tgz$') {
        throw "$DistArtefact names an invalid tarball: $tarball; no row"
    }
    $archive = Join-Path $dist $tarball
    $listed = $null
    foreach ($line in Get-Content -LiteralPath (Join-Path $dist 'SHA256SUMS')) {
        if ($line -match '^([0-9a-f]{64}) [ *](.+)$' -and $Matches[2] -ceq $tarball) {
            $listed = 'sha256:' + $Matches[1]
            break
        }
    }
    $archiveSha256 = Get-Digest $archive
    if ($archiveSha256 -cne $listed) { throw "$tarball does not match SHA256SUMS of $DistArtefact; no row" }
    Assert-Attested $archive

    $current = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    $windowsBuild = "$($current.CurrentBuildNumber).$($current.UBR)"
    $binarySha256 = Get-Digest $testExe

    New-Item -ItemType Directory -Path $tmp | Out-Null
    $env:TEMP = $tmp
    $env:TMP = $tmp
    $env:EAWF_TEST_BIN_DIR = $bin
    Write-Note "jail on: $JailRow"
    $jail = Invoke-Row $testExe $JailRow
    Write-Note "jail off: $JailOffRow"
    $jailOff = Invoke-Row $testExe $JailOffRow
    $status = if ($jail -ne 0) { $jail } elseif ($jailOff -ne 0) { $jailOff } else { 0 }

    $row = [ordered]@{
        'sha' = $Sha
        'exit' = $status
        'windows_build' = $windowsBuild
        'binary_sha256' = $binarySha256
        'archive_sha256' = $archiveSha256
        'at' = (Get-Date).ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'", [System.Globalization.CultureInfo]::InvariantCulture)
    }
    Write-Output ($row | ConvertTo-Json -Compress)
}
finally {
    # A null value removes a variable that was unset before.
    foreach ($name in $saved.Keys) {
        [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
    }
    Remove-Item -LiteralPath $Scratch -Recurse -Force -ErrorAction SilentlyContinue
}
exit $status

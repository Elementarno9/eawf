# Installs the eawf binaries and the Claude worker bundle for Windows x86_64
# from a GitHub Release.
#
#   install.ps1 [-Channel latest|next] [-Version <semver>] [-Prefix <dir>] [-NoSetup]
#
# Run it as a file, or as the documented one-line command:
#
#   & ([scriptblock]::Create((irm https://github.com/Elementarno9/eawf/releases/latest/download/install.ps1))) -Channel latest
#
# It installs the npm platform tarball of Windows x86_64, the file npm
# installs, which is checked against the release's SHA256SUMS before
# anything is written to the prefix. A run that fails while it replaces the
# earlier install puts that install back, so it is replaced whole or not at
# all.
# Exit 1 on a usage, platform, download or checksum failure, or when Smart
# App Control is on; 0 on success.
#
# The script holds ASCII only: Windows PowerShell 5.1 reads a file with no
# byte order mark, and the text irm returns, in a legacy code page, which
# would garble any other character.

param(
    [ValidateSet('latest', 'next')]
    [string]$Channel = 'latest',
    [string]$Version,
    [ValidateNotNullOrEmpty()]
    [string]$Prefix = "$env:LOCALAPPDATA\Programs\eawf",
    [switch]$NoSetup
)

# Read before any function runs, because $MyInvocation names the current
# scope: ExternalScript when the script runs as a file.
$RunAsFile = $MyInvocation.MyCommand.CommandType -eq 'ExternalScript'

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 redraws its progress bar for every block it
# receives, which slows a download many times over.
$ProgressPreference = 'SilentlyContinue'
# Windows PowerShell 5.1 may not offer TLS 1.2, which GitHub requires.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repository = 'Elementarno9/eawf'
$Package = '@elementarno/eawf-win32-x64'
# Called by full path: a GNU tar earlier on Path, such as Git's, reads the
# C: of a Windows path as a remote host name.
$TarExe = Join-Path $env:SystemRoot 'System32\tar.exe'
$Binaries = @('eawf', 'eawfd', 'eawf-hook')
# eawfd starts Claude workers from the folder worker-claude beside it.
$BundleFiles = @('worker-claude.mjs', 'package-lock.json')
$Brand = "E$([char]0x00E4)"
$SemVer = '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$'

# Downloads $Url to the file $Path.
#
# Throws "download failed: <url>" when the request fails.
function Save-Url {
    param([string]$Url, [string]$Path)
    try {
        Invoke-WebRequest -Uri $Url -OutFile $Path -UseBasicParsing
    } catch {
        throw "download failed: $Url"
    }
}

# Returns the parsed JSON answer of a GitHub API request to $Url.
#
# Throws "download failed: <url>" when the request fails.
function Read-Api {
    param([string]$Url)
    try {
        return Invoke-RestMethod -Uri $Url -UseBasicParsing
    } catch {
        throw "download failed: $Url"
    }
}

# Returns -1, 0 or 1 as SemVer 2.0 orders $Left before, with or after
# $Right: build metadata is ignored, a pre-release sorts below its release,
# numeric identifiers compare as numbers and sort below alphanumeric ones,
# and with every shared identifier equal the longer list sorts higher.
function Compare-Version {
    param([string]$Left, [string]$Right)
    $leftCore, $leftPre = ($Left -replace '\+.*$', '') -split '-', 2
    $rightCore, $rightPre = ($Right -replace '\+.*$', '') -split '-', 2
    $leftParts = $leftCore -split '\.'
    $rightParts = $rightCore -split '\.'
    for ($i = 0; $i -lt 3; $i++) {
        $order = ([decimal]$leftParts[$i]).CompareTo([decimal]$rightParts[$i])
        if ($order -ne 0) { return $order }
    }
    if ($leftPre -ceq $rightPre) { return 0 }
    if (-not $leftPre) { return 1 }
    if (-not $rightPre) { return -1 }
    $leftIds = $leftPre -split '\.'
    $rightIds = $rightPre -split '\.'
    for ($i = 0; $i -lt [Math]::Min($leftIds.Count, $rightIds.Count); $i++) {
        $l = $leftIds[$i]
        $r = $rightIds[$i]
        if ($l -ceq $r) { continue }
        $lNumeric = $l -match '^[0-9]+$'
        $rNumeric = $r -match '^[0-9]+$'
        if ($lNumeric -and $rNumeric) { return ([decimal]$l).CompareTo([decimal]$r) }
        if ($lNumeric) { return -1 }
        if ($rNumeric) { return 1 }
        return [Math]::Sign([string]::CompareOrdinal($l, $r))
    }
    return $leftIds.Count.CompareTo($rightIds.Count)
}

# Returns the highest SemVer version among the releases of a GitHub API
# release list that are not drafts, pre-release or not, so the next channel
# is never older than latest; $null when there is none.
function Select-HighestVersion {
    param([object[]]$Releases)
    $best = $null
    foreach ($release in $Releases) {
        $tag = [string]$release.tag_name
        if ($release.draft -or -not $tag.StartsWith('v')) { continue }
        $candidate = $tag.Substring(1)
        if ($candidate -notmatch $SemVer) { continue }
        if ($null -eq $best -or (Compare-Version $candidate $best) -gt 0) {
            $best = $candidate
        }
    }
    return $best
}

# Returns the digest the sums file at $SumsPath lists for the file $Name,
# in sha256sum's text or binary form; $null when it lists none.
function Find-Checksum {
    param([string]$SumsPath, [string]$Name)
    foreach ($line in Get-Content -LiteralPath $SumsPath) {
        $fields = $line.Trim() -split '\s+', 2
        if ($fields.Count -eq 2 -and ($fields[1] -ceq $Name -or $fields[1] -ceq "*$Name")) {
            return $fields[0]
        }
    }
    return $null
}

# Returns the Smart App Control state: on, evaluation, off, or unknown when
# it cannot be read. Windows keeps it in the registry value read here as
# 0 off, 1 on and 2 evaluation; a Windows release without Smart App Control
# has no such value.
function Get-SmartAppControlState {
    $value = $null
    try {
        $value = (Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy' -Name VerifiedAndReputablePolicyState -ErrorAction Stop).VerifiedAndReputablePolicyState
    } catch {
        $value = $null
    }
    switch ($value) {
        0 { return 'off' }
        1 { return 'on' }
        2 { return 'evaluation' }
    }
    return 'unknown'
}

# Appends the folder $Dir to the user Path (value Path under
# HKCU\Environment) when no entry names it, keeping every entry and the
# value's registry type, so an entry such as %USERPROFILE%\bin stays
# unexpanded.
function Add-UserPath {
    param([string]$Dir)
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $current = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($null -ne $key.GetValue('Path')) {
            $kind = $key.GetValueKind('Path')
        }
        $wanted = $Dir.TrimEnd('\')
        $present = $current -split ';' | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -eq $wanted }
        if ($present) { return }
        $joined = $Dir
        if ($current) {
            $separator = ';'
            if ($current.EndsWith(';')) { $separator = '' }
            $joined = $current + $separator + $Dir
        }
        $key.SetValue('Path', $joined, $kind)
    } finally {
        $key.Close()
    }
    # Explorer, and every terminal started from it, reads the changed Path
    # only after a WM_SETTINGCHANGE broadcast. .NET sends one whenever it
    # sets a user variable; deleting a variable nobody has sends just that.
    [Environment]::SetEnvironmentVariable('EAWF_INSTALL_NOTIFY', $null, 'User')
    Write-Host "added $Dir to your user Path; open a new terminal"
}

# Takes back the moves of $Moves, the last one first, and drops each from
# $Moves once it is taken back or found not to have happened. A second call
# so tries only the rest again: the place a dropped move had filled holds
# the earlier file by then, which must stay.
#
# Returns one line for each move that cannot be taken back.
function Undo-Moves {
    param([System.Collections.Generic.List[object]]$Moves)
    for ($i = $Moves.Count - 1; $i -ge 0; $i--) {
        $move = $Moves[$i]
        try {
            if (Test-Path -LiteralPath $move.To) {
                [System.IO.Directory]::Move($move.To, $move.From)
            }
            $Moves.RemoveAt($i)
        } catch {
            "$($move.From) is now $($move.To)"
        }
    }
}

# Renames the file or folder $From to $To and notes it in $Moves, so that
# $Target ends up replaced. Directory.Move renames either kind or fails;
# Move-Item copies and deletes a folder file by file when a program holds a
# file of it open, which would tear it.
#
# Throws a message naming $Target when the rename fails, after it took back
# every move of $Moves.
function Move-Noted {
    param([string]$From, [string]$To, [string]$Target, [System.Collections.Generic.List[object]]$Moves)
    # Noted first, so an install cut off right after the rename knows of it.
    $Moves.Add(@{ From = $From; To = $To })
    try {
        [System.IO.Directory]::Move($From, $To)
    } catch {
        $reason = $_.Exception.InnerException.Message
        $stuck = @(Undo-Moves $Moves)
        if ($stuck) {
            throw "cannot replace ${Target}: $reason The earlier install could not be put back whole: $($stuck -join '; ')"
        }
        throw "cannot replace ${Target}: $reason A running program may hold it open; nothing installed"
    }
}

# Runs the install steps. Every failure throws the message to print.
function Install-Eawf {
    param([string]$Channel, [string]$Version, [string]$Prefix, [bool]$NoSetup)

    if ($Version -and $Version -notmatch $SemVer) {
        throw "invalid version: $Version; expected a SemVer version such as 0.1.0"
    }

    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    $os = [System.Environment]::OSVersion.Platform
    if ($os -ne [System.PlatformID]::Win32NT -or $arch -ne 'AMD64') {
        throw "unsupported platform: $os $arch; supported: linux x86_64, linux arm64, macos arm64, windows x86_64"
    }

    # Smart App Control blocks unsigned programs outright, so with it on an
    # install would leave binaries that cannot start.
    switch (Get-SmartAppControlState) {
        'on' { throw "Smart App Control is on. It blocks unsigned programs such as eawf.exe and allows no exception for one program. $Brand binaries are unsigned in 0.1.0. See docs/install.md#windows." }
        'evaluation' { Write-Host "Smart App Control is in evaluation mode; if Windows turns it on, eawf.exe stops starting." }
        'unknown' { Write-Host 'Smart App Control state not checked; if Windows blocks eawf.exe, see docs/install.md#windows' }
    }

    if (-not (Test-Path -LiteralPath $TarExe -PathType Leaf)) {
        throw "$TarExe not found; install.ps1 needs the tar.exe of Windows 10 1803 or later; nothing installed"
    }

    $Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix)
    $work = Join-Path ([System.IO.Path]::GetTempPath()) ('eawf-install.' + [guid]::NewGuid().ToString('N'))
    $stage = $null
    $moves = New-Object 'System.Collections.Generic.List[object]'
    $replaced = $false
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        if (-not $Version) {
            if ($Channel -eq 'latest') {
                $release = Read-Api "https://api.github.com/repos/$Repository/releases/latest"
                $tag = [string]$release.tag_name
                if (-not $tag) { throw "no latest release found at https://api.github.com/repos/$Repository/releases/latest" }
                $Version = $tag -replace '^v', ''
            } else {
                $releases = Read-Api "https://api.github.com/repos/$Repository/releases?per_page=30"
                $Version = Select-HighestVersion $releases
                if (-not $Version) { throw "no release found at https://api.github.com/repos/$Repository/releases" }
            }
            if ($Version -notmatch $SemVer) { throw "release tag v$Version is not a SemVer version" }
        }
        $releaseUrl = "https://github.com/$Repository/releases/download/v$Version"

        $manifestPath = Join-Path $work 'release-manifest.json'
        Save-Url "$releaseUrl/release-manifest.json" $manifestPath
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        $tarball = $null
        foreach ($entry in $manifest.npm) {
            if ($entry.name -ceq $Package) {
                $tarball = [string]$entry.tarball
                break
            }
        }
        if (-not $tarball) { throw "release v$Version has no npm package $Package" }
        if ($tarball -notmatch '^[A-Za-z0-9_-][A-Za-z0-9._-]*\.tgz$') {
            throw "release v$Version names an invalid tarball: $tarball"
        }

        $tarballPath = Join-Path $work $tarball
        $sumsPath = Join-Path $work 'SHA256SUMS'
        Save-Url "$releaseUrl/$tarball" $tarballPath
        Save-Url "$releaseUrl/SHA256SUMS" $sumsPath
        $expected = Find-Checksum $sumsPath $tarball
        if (-not $expected) {
            throw "no checksum for $tarball in SHA256SUMS; nothing installed"
        }
        # Get-FileHash gives upper-case hex and sums files hold lower case;
        # -ne compares without regard to case.
        $actual = (Get-FileHash -LiteralPath $tarballPath -Algorithm SHA256).Hash
        if ($actual -ne $expected) {
            throw "checksum mismatch for $tarball; nothing installed"
        }
        if (Get-Command gh -ErrorAction SilentlyContinue) {
            & gh attestation verify $tarballPath --repo $Repository | Out-Host
            if ($LASTEXITCODE -ne 0) {
                throw "build attestation verification failed for $tarball; nothing installed"
            }
        } else {
            Write-Host 'build attestation not checked: gh not found'
        }
        Write-Host "$Brand binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts."

        # Unpacking inside the prefix keeps each move a rename on one volume,
        # so a binary is replaced whole or not at all.
        New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
        $stage = Join-Path $Prefix ('.eawf-install.' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $stage | Out-Null
        # A native command reports failure only through its exit code; it
        # never throws.
        & $TarExe -xzf $tarballPath -C $stage
        if ($LASTEXITCODE -ne 0) {
            throw "$TarExe exited $LASTEXITCODE unpacking $tarball; nothing installed"
        }
        $folder = Join-Path $stage 'package\bin'
        foreach ($name in $Binaries) {
            if (-not (Test-Path -LiteralPath (Join-Path $folder "$name.exe") -PathType Leaf)) {
                throw "tarball $tarball has no package\bin\$name.exe; nothing installed"
            }
        }
        foreach ($file in $BundleFiles) {
            if (-not (Test-Path -LiteralPath (Join-Path $folder "worker-claude\$file") -PathType Leaf)) {
                throw "tarball $tarball has no package\bin\worker-claude\$file; nothing installed"
            }
        }

        # The bundle is swapped as one folder, so its two files are always of
        # one release. For the moment between the moves there is none, and
        # eawfd then refuses a Claude Run with worker_sdk_missing.
        $bundle = Join-Path $Prefix 'worker-claude'
        if (Test-Path -LiteralPath $bundle) {
            Move-Noted $bundle (Join-Path $stage 'old-worker-claude') $bundle $moves
        }
        Move-Noted (Join-Path $folder 'worker-claude') $bundle $bundle $moves

        # Windows refuses to replace the image of a running program but
        # allows its rename, so a running hub does not block the upgrade. The
        # new name is unique, because a hub two upgrades old may still run
        # from the name an earlier install gave it.
        foreach ($bin in $Binaries) {
            $target = Join-Path $Prefix "$bin.exe"
            if (Test-Path -LiteralPath $target) {
                Move-Noted $target "$target.$([guid]::NewGuid().ToString('N')).old" $target $moves
            }
            Move-Noted (Join-Path $folder "$bin.exe") $target $target $moves
        }
        $replaced = $true

        # A file a running process still holds cannot be deleted; a later
        # run deletes it once that process has ended.
        foreach ($bin in $Binaries) {
            foreach ($old in Get-ChildItem -LiteralPath $Prefix -Filter "$bin.exe*.old" -File) {
                Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue
            }
        }

        $eawf = Join-Path $Prefix 'eawf.exe'
        & $eawf --version
        if ($LASTEXITCODE -ne 0) { throw "$eawf --version exited $LASTEXITCODE" }

        Add-UserPath $Prefix

        if (-not $NoSetup) {
            if ([Console]::IsInputRedirected) {
                Write-Host 'next: run eawf setup'
            } else {
                & $eawf setup
                if ($LASTEXITCODE -ne 0) {
                    [Console]::Error.WriteLine('eawf setup did not finish; run eawf setup again')
                }
            }
        }
    } finally {
        # Ctrl+C runs this block and no catch, so the moves of an install
        # that was cut off are taken back here.
        $stuck = @()
        if (-not $replaced) { $stuck = @(Undo-Moves $moves) }
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
        # What could not be put back may be in this folder.
        if ($stage -and -not $stuck) {
            Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

try {
    Install-Eawf -Channel $Channel -Version $Version -Prefix $Prefix -NoSetup $NoSetup.IsPresent
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    # exit inside a script block ends the caller's PowerShell session, which
    # would close the window of someone who ran the one-line command; there
    # the failure is reported through $LASTEXITCODE instead.
    if ($RunAsFile) { exit 1 }
    $global:LASTEXITCODE = 1
    return
}
if ($RunAsFile) { exit 0 }

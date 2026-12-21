<#
.SYNOPSIS
    Install gea from a published GitHub release.

.DESCRIPTION
    irm https://raw.githubusercontent.com/perfectra1n/gea/main/install.ps1 | iex

    Knobs (set before piping):
      $env:GEA_VERSION       version to install, e.g. v0.2.4 (default: the latest release)
      $env:GEA_INSTALL_DIR   where the binary goes
                             (default: %LOCALAPPDATA%\Programs\gea\bin)

    Unlike install.sh, this script appends to the *user* PATH. That asymmetry is
    deliberate: on Unix there is no single well-defined place to write, so the
    shell script prints a line instead of guessing between .bashrc, .zshrc,
    .profile and friends. Windows has exactly one user PATH value, editing it is
    the platform norm (rustup and scoop both do it), and it is trivially
    reversible -- so declining to do it here would only produce
    "gea is not recognized" the first time someone opens a new terminal.
#>

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Releases are published from this repository under plain vX.Y.Z tags. Two are not:
# v0.2.3 and v0.2.4 were released from the fjo repository, under the tags gea-v0.2.3
# and gea-v0.2.4, while gea was developed there. They are downloaded from it, and
# v0.2.4 is the oldest version "latest" may resolve to.
$Repo = 'perfectra1n/gea'
$FjoRepo = 'perfectra1n/fjo'
$FjoLast = 'v0.2.4'
$InstallDir = if ($env:GEA_INSTALL_DIR) { $env:GEA_INSTALL_DIR }
              else { Join-Path $env:LOCALAPPDATA 'Programs\gea\bin' }

function Say { param($m) Write-Host "gea: $m" }

# Only one Windows target is published today. Fail clearly on arm64 rather than
# handing someone an x64 binary and letting emulation decide how that goes.
$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if ($arch -ne 'X64') {
    throw "gea: no published Windows build for $arch. Build from source: cargo install --git https://github.com/$Repo --locked gea"
}
$target = 'x86_64-pc-windows-msvc'

# Where to get a release. $Requested is GEA_VERSION, given as v0.2.4 or gea-v0.2.4, or
# empty for the latest. The result's Version is always vX.Y.Z.
function Resolve-GeaRelease {
    param([string]$Requested)

    if ($Requested) {
        $version = $Requested -replace '^gea-', ''
    } else {
        # The newest release in this repository that is neither a draft nor a prerelease.
        # A failed listing stops here; it is never read as "no release yet".
        try {
            $releases = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases?per_page=100"
        } catch {
            throw "gea: could not list the releases of $Repo ($($_.Exception.Message)). Set `$env:GEA_VERSION to install a specific version"
        }
        $version = $releases | ForEach-Object { $_ } |
            Where-Object { -not $_.draft -and -not $_.prerelease -and $_.tag_name -match '^v\d+\.\d+\.\d+$' } |
            Select-Object -First 1 -ExpandProperty tag_name
        # Older than the last release published from the fjo repository: that one is
        # the latest.
        if (-not $version -or [version]$version.Substring(1) -lt [version]$FjoLast.Substring(1)) {
            $version = $FjoLast
        }
    }

    if ($version -in 'v0.2.3', 'v0.2.4') {
        [pscustomobject]@{ Version = $version; Repo = $FjoRepo; Tag = "gea-$version" }
    } else {
        [pscustomobject]@{ Version = $version; Repo = $Repo; Tag = $version }
    }
}

$release = Resolve-GeaRelease $env:GEA_VERSION
$version = $release.Version

# The archive is named gea-vX.Y.Z-<target> in both repositories.
$stage = "gea-$version-$target"
$url   = "https://github.com/$($release.Repo)/releases/download/$($release.Tag)/$stage.zip"

Say "installing $version for $target"

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ([System.IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Path $tmp -Force | Out-Null
try {
    $zip = Join-Path $tmp "$stage.zip"
    Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing

    # release.yaml writes the Windows checksum with certutil, which emits the
    # bare hash with no filename -- unlike the shasum format used for tar.gz.
    try {
        $expected = (Invoke-WebRequest -Uri "$url.sha256" -UseBasicParsing).Content.Trim()
    } catch { $expected = $null }

    if ($expected) {
        $actual = (Get-FileHash -Path $zip -Algorithm SHA256).Hash
        if ($actual -ne $expected.Trim()) {
            throw "gea: checksum mismatch`n  expected $expected`n  actual   $actual"
        }
        Say 'checksum ok'
    } else {
        Say "warning: no published checksum for $stage.zip; skipping verification"
    }

    Expand-Archive -Path $zip -DestinationPath $tmp -Force
    $exe = Join-Path $tmp "$stage\gea.exe"
    if (-not (Test-Path $exe)) { throw 'gea: archive did not contain gea.exe' }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path $exe -Destination (Join-Path $InstallDir 'gea.exe') -Force
    Say "installed $InstallDir\gea.exe"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($userPath -notlike "*$InstallDir*") {
        [Environment]::SetEnvironmentVariable('Path', "$userPath;$InstallDir", 'User')
        Say "added $InstallDir to your user PATH (restart your terminal)"
    }

    # PowerShell completions are loaded from the profile, and rewriting someone's
    # profile is a bigger intrusion than appending to PATH -- so this one prints.
    # The script calls gea back on each TAB, so it needs gea on PATH.
    $comp = Join-Path $tmp "$stage\completions\gea.powershell"
    if (Test-Path $comp) {
        $dest = Join-Path $InstallDir 'gea.completion.ps1'
        Copy-Item -Path $comp -Destination $dest -Force
        Say "completions written to $dest"
        Say "  to enable, add to `$PROFILE:  . '$dest'"
    }
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

Say "done -- run 'gea auth login --host git.example.org' to get started"

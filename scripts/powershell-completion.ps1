# Drives gea's PowerShell completion through TabExpansion2, as a TAB at a prompt does.
#
#   mise run powershell-completion-check
#
# which runs this inside a pinned PowerShell image with a gea binary on PATH (see
# scripts/test-powershell-completion.sh). It checks what the registration script must never do
# (run anything on the line, or leave GEA_COMPLETE set so later `gea` runs print the script), and
# that completion still completes. Exits 1 on the first failed check.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$failed = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) {
        Write-Output "ok      $what"
    } else {
        Write-Output "FAILED  $what $detail"
        $script:failed++
    }
}

# Completions for $line with the cursor at $column (its end by default), as the texts PowerShell
# would insert.
function Complete([string]$line, [int]$column = -1) {
    if ($column -lt 0) { $column = $line.Length }
    $result = TabExpansion2 -inputScript $line -cursorColumn $column
    @($result.CompletionMatches | ForEach-Object { $_.CompletionText })
}

# A configuration of its own: two saved hosts and an alias, which complete without a network.
$config = Join-Path ([System.IO.Path]::GetTempPath()) "gea-pwsh-$PID"
New-Item -ItemType Directory -Path $config | Out-Null
$env:GEA_CONFIG_DIR = $config
@'
active = "a.test"

[[hosts]]
name = "a.test"
url = "https://a.test"

[[hosts]]
name = "b.test"
url = "https://b.test"
'@ | Set-Content -Path (Join-Path $config 'hosts.toml')
@'
[aliases]
shipit = "pr merge --squash"
'@ | Set-Content -Path (Join-Path $config 'config.toml')

$work = Join-Path $config 'work'
New-Item -ItemType Directory -Path $work | Out-Null
Set-Location $work

# Registered the way the docs say to: the script gea prints, run once.
gea completion powershell | Out-String | Invoke-Expression
$version = (gea --version | Out-String).Trim()
Check 'gea runs before any completion' ($version -like 'gea *') $version

# (a) A TAB inside an open quote. clap's script threw here before it restored GEA_COMPLETE, and
# every later `gea` printed the registration script and did nothing.
try { $null = Complete 'gea issue create --title "Fix' } catch { }
Check 'GEA_COMPLETE is not left set after a TAB in an open quote' ($null -eq $env:GEA_COMPLETE) "$env:GEA_COMPLETE"
Check '_GEA_COMP_WORDS is not left set' ($null -eq $env:_GEA_COMP_WORDS) "$env:_GEA_COMP_WORDS"
$after = (gea --version | Out-String).Trim()
Check 'gea still runs after a TAB in an open quote' ($after -eq $version) $after

# A value already set by the user is put back as it was.
$env:GEA_COMPLETE = 'mine'
$null = Complete 'gea iss'
Check 'a GEA_COMPLETE the user set is put back' ($env:GEA_COMPLETE -eq 'mine') "$env:GEA_COMPLETE"
Remove-Item Env:\GEA_COMPLETE

# A TAB runs gea, a native command, which sets $LASTEXITCODE: the user's is put back.
& sh -c 'exit 3'
$null = Complete 'gea iss'
Check 'the last exit code is what it was before the TAB' ($LASTEXITCODE -eq 3) "$LASTEXITCODE"

# (b) Nothing on the line runs. clap's script rebuilt the line and ran it through
# Invoke-Expression, so a redirect truncated the file and a subexpression ran.
Set-Content -Path keep.txt -Value 'precious'
$web = Complete 'gea issue list > keep.txt --we'
Check 'a redirect on the line leaves the file as it was' ((Get-Content keep.txt -Raw).Trim() -eq 'precious') "$(Get-Content keep.txt -Raw)"
Check 'a flag still completes after a redirect' ($web -contains '--web') "$web"
$null = Complete 'gea issue list > made.txt --we'
Check 'a redirect on the line creates no file' (-not (Test-Path made.txt))
$null = Complete 'gea $(New-Item -Path sub1) --we'
Check 'a $(...) before the cursor is not run' (-not (Test-Path sub1))
$null = Complete 'gea issue view @(New-Item -Path sub2) '
Check 'an @(...) before the cursor is not run' (-not (Test-Path sub2))
$null = Complete 'gea issue list --search "$(New-Item -Path sub3)" --we'
Check 'a $(...) inside a quoted word is not run' (-not (Test-Path sub3))
$null = Complete 'gea issue list; New-Item -Path sub4; gea iss'
Check 'another statement on the line is not run' (-not (Test-Path sub4))

# (c) Completion still completes: commands, flags, and values gea looks up.
$commands = Complete 'gea iss'
Check 'a command completes' ($commands -contains 'issue') "$commands"
$sub = Complete 'gea issue cr'
Check 'a subcommand completes' ($sub -contains 'create') "$sub"
$flags = Complete 'gea issue list --sta'
Check 'a flag completes' ($flags -contains '--state') "$flags"
$hosts = Complete 'gea issue list --host '
Check 'a saved host completes at an empty word' (($hosts -contains 'a.test') -and ($hosts -contains 'b.test')) "$hosts"
$one = Complete 'gea issue list --host b'
Check 'a saved host completes from its start' (($one -contains 'b.test') -and -not ($one -contains 'a.test')) "$one"
$aliases = Complete 'gea alias delete sh'
Check 'an alias completes' ($aliases -contains 'shipit') "$aliases"
$quoted = Complete "gea issue list --host 'b"
Check 'a value typed in quotes completes' (@($quoted | Where-Object { $_ -match 'b\.test' }).Count -gt 0) "$quoted"
# The cursor at the start of a word already typed completes that word, not the one after it.
$atStart = Complete 'gea issue list' 4
Check 'the cursor at the start of a word completes that word' (($atStart -contains 'issue') -and ($atStart -contains 'pr') -and -not ($atStart -contains 'list')) "$atStart"
$second = Complete 'gea issue list' 10
Check 'the cursor at the start of a later word completes that word' (($second -contains 'list') -and ($second -contains 'view')) "$second"
$mid = Complete 'gea issue list --sta --web' 'gea issue list --sta'.Length
Check 'the cursor at the end of a word before others completes it' (($mid -contains '--state') -and -not ($mid -contains '--web')) "$mid"

# PowerShell 5.1, and 7 with Legacy argument passing, drop an empty argument to a native command,
# which shifted every word after it by one.
foreach ($mode in 'Legacy', 'Standard') {
    $global:PSNativeCommandArgumentPassing = $mode
    $empty = Complete "gea issue list --search '' --sta"
    Check "an empty word on the line keeps the cursor on its word ($mode)" (($empty -contains '--state') -and -not ($empty -contains '--web')) "$empty"
    $space = Complete 'gea issue '
    Check "an empty word under the cursor completes ($mode)" (($space -contains 'list') -and ($space -contains 'view')) "$space"
    $later = Complete 'gea issue list --state open' 15
    Check "the cursor at the start of a later flag completes it ($mode)" (($later -contains '--state') -and ($later -contains '--web')) "$later"
    $start = Complete 'gea issue list' 4
    Check "the cursor at the start of a word completes it ($mode)" (($start -contains 'issue') -and ($start -contains 'pr') -and -not ($start -contains 'list')) "$start"
}
$global:PSNativeCommandArgumentPassing = 'Standard'

Check 'nothing was left set after all of it' (($null -eq $env:GEA_COMPLETE) -and ($null -eq $env:_GEA_COMP_WORDS))

Set-Location /
Remove-Item -Recurse -Force $config
if ($failed -gt 0) {
    Write-Output "$failed check(s) failed"
    exit 1
}
Write-Output 'all PowerShell completion checks passed'

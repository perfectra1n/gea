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

[[hosts]]
name = "127.0.0.1:18080"
url = "http://127.0.0.1:18080"
active_login = "me"

[[hosts.logins]]
user = "me"
token = "a-test-token"
'@ | Set-Content -Path (Join-Path $config 'hosts.toml')
chmod 600 (Join-Path $config 'hosts.toml')
@'
credential_store = "file"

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

# A session that has run no native command has no $LASTEXITCODE, and under strict mode reading
# one that is not there throws: completion still completes, and leaves none behind.
$strict = @'
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
gea completion powershell | Out-String | Invoke-Expression
Remove-Variable LASTEXITCODE -Scope Global -ErrorAction Ignore
$r = TabExpansion2 -inputScript 'gea iss' -cursorColumn 7
"found=" + (@($r.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' ')
"left=" + (Test-Path Variable:global:LASTEXITCODE)
'@
$out = @(pwsh -NoProfile -NonInteractive -Command $strict 2>&1 | ForEach-Object { "$_" })
Check 'completion completes under strict mode with no last exit code' (@($out | Where-Object { $_ -match '^found=.*\bissue\b' }).Count -eq 1) "$out"
Check 'completion leaves no last exit code where there was none' (@($out | Where-Object { $_ -eq 'left=False' }).Count -eq 1) "$out"

# Registered from a gea that is not on PATH, in a directory with a space in its name: the
# script calls that gea, not whichever `gea` PATH finds (here, none).
$elsewhere = Join-Path $config 'my bin'
New-Item -ItemType Directory -Path $elsewhere | Out-Null
Copy-Item (Get-Command gea -CommandType Application).Source (Join-Path $elsewhere 'gea')
$offPath = @'
param($gea)
$env:PATH = '/usr/bin:/bin'
& $gea completion powershell | Out-String | Invoke-Expression
$r = TabExpansion2 -inputScript 'gea iss' -cursorColumn 7
"found=" + (@($r.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' ')
'@
$script = Join-Path $config 'off-path.ps1'
Set-Content -Path $script -Value $offPath
$out = @(pwsh -NoProfile -NonInteractive -File $script (Join-Path $elsewhere 'gea') 2>&1 | ForEach-Object { "$_" })
Check 'a gea registered from off PATH completes through itself' (@($out | Where-Object { $_ -match '^found=.*\bissue\b' }).Count -eq 1) "$out"
# A curly quote ends a PowerShell single-quoted string as ' does: a path with one in it must
# still be the path, not the end of a string and the start of code.
$curly = Join-Path $config "it$([char]0x2019)s; bin"
New-Item -ItemType Directory -Path $curly | Out-Null
Copy-Item (Join-Path $elsewhere 'gea') (Join-Path $curly 'gea')
$out = @(pwsh -NoProfile -NonInteractive -File $script (Join-Path $curly 'gea') 2>&1 | ForEach-Object { "$_" })
Check 'a gea registered from a path with a curly quote completes through itself' (@($out | Where-Object { $_ -match '^found=.*\bissue\b' }).Count -eq 1) "$out"

# gea behind a PowerShell script of the same name (a .ps1 shim, as package managers install):
# PowerShell takes a bare -- for itself when it calls a script, so the marker gea answers on is
# passed as a quoted string, which reaches gea through the shim, and under Legacy passing too.
$shims = Join-Path $config 'shims'
New-Item -ItemType Directory -Path $shims | Out-Null
Set-Content -Path (Join-Path $shims 'gea.ps1') -Value "& '$((Get-Command gea -CommandType Application).Source)' @args"
$shimmed = @'
param($shims)
gea completion powershell | Out-String | Set-Variable registration
$registration -replace "(?m)^(\s*)\`$program = .*$", "`$1`$program = 'gea'" | Invoke-Expression
$env:PATH = "$shims" + [System.IO.Path]::PathSeparator + $env:PATH
foreach ($mode in 'Standard', 'Legacy') {
    $global:PSNativeCommandArgumentPassing = $mode
    $r = TabExpansion2 -inputScript 'gea iss' -cursorColumn 7
    "$mode=" + (@($r.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' ')
}
'@
$script = Join-Path $config 'shimmed.ps1'
Set-Content -Path $script -Value $shimmed
$out = @(pwsh -NoProfile -NonInteractive -File $script $shims 2>&1 | ForEach-Object { "$_" })
Check 'gea behind a .ps1 shim completes' (@($out | Where-Object { $_ -match '^Standard=.*\bissue\b' }).Count -eq 1) "$out"
Check 'gea behind a .ps1 shim completes with Legacy passing' (@($out | Where-Object { $_ -match '^Legacy=.*\bissue\b' }).Count -eq 1) "$out"

# A path the user started with ~ is completed bare, which PowerShell expands for a native
# command; quoted, it would not be.
New-Item -ItemType Directory -Path (Join-Path $HOME 'Documents') -Force | Out-Null
$home_path = Complete 'gea issue attachment upload 1 ~/Doc'
Check 'a path started with ~ completes bare' ($home_path -contains '~/Documents/') "$home_path"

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

# A whole quoted value under the cursor is read as its value, and a quote opened after `=` is
# not part of what was typed.
$whole = Complete "gea issue list --host 'b.test'"
Check 'a whole quoted value completes as its value' ($whole -contains 'b.test') "$whole"
$eq = Complete "gea issue list --host='b"
Check 'a quote opened after = is not part of the value' ($eq -contains '--host=b.test') "$eq"

# PowerShell takes the curly quotes for quotes too (U+2018 to U+201E): one opened, alone or after
# `=`, is not part of the value either.
$lsquo = [char]0x2018
$ldquo = [char]0x201C
# With the cursor inside the word, which is cut at the cursor rather than read as a value.
$line = "gea issue list --host $($lsquo)b.t$($lsquo) --web"
$curly = Complete $line ("gea issue list --host $($lsquo)b".Length)
Check 'a value opened with a curly quote completes' (@($curly | Where-Object { $_ -match 'b\.test' }).Count -gt 0) "$curly"
$line = "gea issue list --host=$($ldquo)b.t$([char]0x201D) --web"
$curlyEq = Complete $line ("gea issue list --host=$($ldquo)b".Length)
Check 'a curly quote opened after = is not part of the value' (@($curlyEq | Where-Object { $_ -match 'b\.test' }).Count -gt 0) "$curlyEq"

# The words reach gea joined by U+001F: a word with one in it would split, so nothing is
# completed rather than the wrong word.
$unit = @(Complete "gea issue list --search 'a$([char]31)b' --sta")
Check 'a word with U+001F in it completes nothing' ($unit.Count -eq 0) "$unit"

# A string with a variable in it PowerShell replaces whole, losing the variable: nothing is
# offered for it.
$var = Complete 'gea issue list --json "$x,ti'
Check 'nothing is offered inside a string with a variable' (@($var | Where-Object { $_ -match 'title' }).Count -eq 0) "$var"

# Values gea looks up, from a stand-in instance on the loopback address (the container has no
# other network): repositories and labels, typed in each of the ways PowerShell quotes a word.
$server = Start-ThreadJob -ScriptBlock {
    $listener = [System.Net.HttpListener]::new()
    $listener.Prefixes.Add('http://127.0.0.1:18080/')
    $listener.Start()
    while ($listener.IsListening) {
        $context = $listener.GetContext()
        $path = $context.Request.Url.AbsolutePath
        $body = switch -Wildcard ($path) {
            '*/version' { '{"version":"1.24.0"}' }
            '*/users/o' { '{"id":1,"login":"o"}' }
            '*/repos/search' {
                '{"ok":true,"data":[{"full_name":"o/r","name":"r","description":""},' +
                '{"full_name":"o/it''s","name":"it''s","description":""}]}'
            }
            '*/labels' {
                '[{"id":1,"name":"a go","description":""},{"id":2,"name":"bug","description":""},' +
                '{"id":3,"name":"x\u2019;Remove-Item -r ~;\u2019","description":""},' +
                '{"id":4,"name":"gr\u00f6\u00dfe","description":""},' +
                '{"id":5,"name":"x=y","description":""},{"id":6,"name":"''tick","description":""},' +
                '{"id":7,"name":"x=''y","description":""}]'
            }
            default { '[]' }
        }
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($body)
        $context.Response.ContentType = 'application/json'
        $context.Response.OutputStream.Write($bytes, 0, $bytes.Length)
        $context.Response.Close()
        if ($path -eq '/stop') { $listener.Stop() }
    }
}
Start-Sleep -Milliseconds 500
# A check that throws must not leave the listener waiting in GetContext, which keeps pwsh from
# exiting: the run would hang, not fail. A last request ends it, and the run fails.
trap {
    Write-Output "FAILED  the checks stopped on an error: $_"
    try { $null = Invoke-WebRequest -Uri 'http://127.0.0.1:18080/stop' -TimeoutSec 5 } catch { }
    exit 1
}
$on = '--host 127.0.0.1:18080'
$repoCases = @(
    @("gea issue list $on --repo='o/", 'o/r'),
    @("gea issue list $on --repo=`"o/", 'o/r'),
    @("gea issue list $on --repo='o/r'", 'o/r'),
    @("gea issue list $on -R 'o/r'", 'o/r'),
    @("gea issue list $on -R 'o/", 'o/r'),
    @("gea issue list $on -R 'o/it''s'", 'o/it''s')
)
foreach ($case in $repoCases) {
    $line, $want = $case
    $got = Complete $line
    $hit = @($got | Where-Object { $_.Replace("''", "'").Trim("'", '"') -like "*$want" }).Count -gt 0
    Check "a repository completes: $line" $hit "$got"
}
# With the cursor inside a single-quoted word, its doubled '' is one quote, as PowerShell reads it.
$inside = "gea issue list $on -R 'o/it''s' --web"
$got = Complete $inside ("gea issue list $on -R 'o/it''s".Length)
$hit = @($got | Where-Object { $_.Replace("''", "'").Trim("'") -like "*o/it's" }).Count -gt 0
Check "a doubled quote inside a single-quoted word is one quote" $hit "$got"
$labelCases = @(
    "gea issue edit 1 $on -R o/r --add-label='a go",
    "gea issue edit 1 $on -R o/r --add-label 'a go'"
)
foreach ($line in $labelCases) {
    $got = Complete $line
    $hit = @($got | Where-Object { $_ -match 'a go' }).Count -gt 0
    Check "a label with a space completes: $line" $hit "$got"
}
# The quote opened after the first `=` is the one left out, though the value has a `=` of its own.
# With the cursor inside the word, which is cut at the cursor rather than read as a value.
$line = "gea issue edit 1 $on -R o/r --add-label='x=y' --web"
$got = Complete $line ("gea issue edit 1 $on -R o/r --add-label='x=".Length)
Check 'a quote opened after the first = is not part of the value' (@($got | Where-Object { $_ -match 'x=y' }).Count -gt 0) "$got"
# Only the quote that opens the word is left out: in `'''t` the doubled quote after it is one
# quote of the value, which starts with it.
$line = "gea issue edit 1 $on -R o/r --add-label '''tick' --web"
$got = Complete $line ("gea issue edit 1 $on -R o/r --add-label '''t".Length)
Check 'a quote doubled after the opening quote is part of the value' (@($got | Where-Object { $_ -match 'tick' }).Count -gt 0) "$got"
# A word that opened with a quote is a value, not a flag: a quote after its `=` is the value's.
$line = "gea issue edit 1 $on -R o/r --add-label ""x='y"" --web"
$got = Complete $line ("gea issue edit 1 $on -R o/r --add-label ""x='".Length)
$hit = @($got | Where-Object { $_.Replace("''", "'") -match "x='y" }).Count -gt 0
$miss = @($got | Where-Object { $_ -match '^[''"]?x=y[''"]?$' }).Count -eq 0
Check 'a quote after = in a quoted value is part of it' ($hit -and $miss) "$got"
# The quote a flag's value opens follows the first `=` a quote follows, not only the first `=`:
# `--add-label=x='y` is the value `x=y`, as PowerShell reads it.
$at = "gea issue edit 1 $on -R o/r --add-label=x='y"
$got = Complete "$at' --web" $at.Length
$vals = @($got | ForEach-Object { $_.Replace("''", "'").Trim("'", '"') })
Check 'a quote after a later = in a flag is not part of the value' (($vals -contains '--add-label=x=y') -and -not ($vals -match "x='y")) "$got"
# A double quote opened after the flag's `=` keeps a single quote inside it.
$at = "gea issue edit 1 $on -R o/r --add-label=""x='"
$got = Complete ($at + 'y" --web') $at.Length
$vals = @($got | ForEach-Object { $_.Replace("''", "'").Trim("'", '"') })
Check 'a quote inside a value opened after = is part of it' (($vals -match "x='y").Count -gt 0 -and -not ($vals -contains '--add-label=x=y')) "$got"
# Not only in a flag: in any word that did not open with a quote, the quote after the first `=` a
# quote follows opens the rest, so `x='y` is the value `x=y` wherever it stands.
foreach ($case in @(
    @("gea label delete $on -R o/r x='y", 'x=y'),
    @("gea issue edit 1 $on -R o/r --add-label x='y", 'x=y')
)) {
    $at, $want = $case
    $got = Complete ($at + "' --web") $at.Length
    $vals = @($got | ForEach-Object { $_.Replace("''", "'").Trim("'", '"') })
    Check "a quote after = in a bare word opens its value: $at" (($vals -contains $want) -and -not ($vals -match "x='y")) "$got"
}
# A label with curly quotes in it is inserted as one literal word: PowerShell would end a
# single-quoted string at either, and run what follows.
$evil = "x$([char]0x2019);Remove-Item -r ~;$([char]0x2019)"
$got = @(Complete "gea issue edit 1 $on -R o/r --add-label x" | Where-Object { $_ -match 'Remove' })
$literal = $false
if ($got.Count -eq 1) {
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseInput("gea $($got[0])", [ref]$null, [ref]$errors)
    $elements = $ast.EndBlock.Statements[0].PipelineElements[0].CommandElements
    $literal = ($errors.Count -eq 0) -and ($ast.EndBlock.Statements.Count -eq 1) -and
        ($elements.Count -eq 2) -and
        ($elements[1] -is [System.Management.Automation.Language.StringConstantExpressionAst]) -and
        ($elements[1].Value -eq $evil)
}
Check 'a label with curly quotes is inserted as one literal word' $literal "$got"

# gea writes UTF-8, which PowerShell reads in [Console]::OutputEncoding: under another (an OEM
# code page, Latin-1) a name such as größe came back mangled. The script reads it as UTF-8.
$saved = [Console]::OutputEncoding
[Console]::OutputEncoding = [System.Text.Encoding]::Latin1
$umlaut = Complete "gea issue edit 1 $on -R o/r --add-label gr"
$after = [Console]::OutputEncoding
[Console]::OutputEncoding = $saved
Check 'a non-ASCII name completes under a non-UTF-8 output encoding' (@($umlaut | ForEach-Object { $_.Trim("'") }) -contains "gr$([char]0xF6)$([char]0xDF)e") "$umlaut"
Check 'the output encoding is put back' ($after.WebName -eq [System.Text.Encoding]::Latin1.WebName) "$($after.WebName)"

# The listener waits in GetContext, which Stop-Job cannot interrupt: a last request ends it.
try { $null = Invoke-WebRequest -Uri 'http://127.0.0.1:18080/stop' -TimeoutSec 5 } catch { }
$null = Wait-Job $server -Timeout 10
Remove-Job $server -Force -ErrorAction Ignore

# An empty line in gea's answer is no candidate, and the rest are still offered.
# Registered as a gea on PATH writes it, so the stand-in function below is the gea it calls.
(gea completion powershell | Out-String) -replace "(?m)^(\s*)\`$program = .*$", "`$1`$program = 'gea'" | Invoke-Expression
function global:gea { ''; "fake`thelp" }
$fake = Complete 'gea x'
Remove-Item Function:\gea
gea completion powershell | Out-String | Invoke-Expression
Check 'an empty answer line is skipped, not an error' ($fake -contains 'fake') "$fake"

Check 'nothing was left set after all of it' (($null -eq $env:GEA_COMPLETE) -and ($null -eq $env:_GEA_COMP_WORDS))

Set-Location /
Remove-Item -Recurse -Force $config
if ($failed -gt 0) {
    Write-Output "$failed check(s) failed"
    exit 1
}
Write-Output 'all PowerShell completion checks passed'

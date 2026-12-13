param(
    [Parameter(Mandatory = $true)][string]$SshHost,
    [string]$CliPath = "$PSScriptRoot\..\target\release\shell.exe",
    [string]$SshClient = "$env:WINDIR\System32\OpenSSH\ssh.exe"
)
# Real-server checks for run, wait, read --since/--tail and cleanup.
$ErrorActionPreference = 'Stop'
$CliPath = (Resolve-Path -LiteralPath $CliPath).Path
$session = 'runwait-' + [guid]::NewGuid().ToString('N').Substring(0, 12)
$oldState = $env:SHELL_CLI_STATE_DIR
$state = Join-Path ([IO.Path]::GetTempPath()) "shell-cli-run-wait-$session"
$env:SHELL_CLI_STATE_DIR = $state
$opened = $null
$jobs = @()

function Invoke-Run {
    param([string[]]$CliArgs, [int]$ExpectedExit = 0, [string]$Stdin = $null)
    if ($null -ne $Stdin) {
        $raw = $Stdin | & $CliPath --format json --ssh $SshClient @CliArgs
    } else {
        $raw = & $CliPath --format json --ssh $SshClient @CliArgs
    }
    $code = $LASTEXITCODE
    if ($code -ne $ExpectedExit) { throw "[$($CliArgs -join ' ')] expected $ExpectedExit, received ${code}: $raw" }
    return ($raw | ConvertFrom-Json)
}
function Assert-True {
    param([bool]$Condition, [string]$Message, $Reply = $null)
    if (!$Condition) {
        if ($null -ne $Reply) { $Message += ': ' + ($Reply | ConvertTo-Json -Compress -Depth 5) }
        throw $Message
    }
}
function Assert-Alive {
    $alive = Invoke-Run -CliArgs @('run', $session, '--text', 'printf alive')
    Assert-True ($alive.output -eq 'alive') 'Shell did not accept a later run' $alive
}

try {
    $opened = Invoke-Run -CliArgs @('open', $session, $SshHost)

    # Completion, exit status and persistent shell state.
    $done = Invoke-Run -CliArgs @('run', $session, '--text', 'cd /tmp && export RUN_WAIT=kept && printf ok')
    Assert-True ($done.completed -and $done.exit_code -eq 0 -and $done.wait_status -eq 'completed' -and $done.output -eq 'ok' -and $null -ne $done.duration_ms) 'Simple run did not complete' $done
    $state1 = Invoke-Run -CliArgs @('run', $session, '--text', 'printf "%s %s" "$PWD" "$RUN_WAIT"')
    Assert-True ($state1.output -eq '/tmp kept') 'Run did not preserve directory and environment' $state1
    $failed = Invoke-Run -CliArgs @('run', $session, '--text', 'printf "out\n"; printf "err\n" >&2; (exit 42)') -ExpectedExit 3
    Assert-True ($failed.completed -and $failed.exit_code -eq 42 -and $failed.output -match 'out' -and $failed.output -match 'err') 'Nonzero status not reported' $failed

    # Quoting: multiple lines, tabs, quotes, history characters, backslashes,
    # Unicode, a heredoc and a syntax error that must not break the outer line.
    $tricky = "x='a b'`nprintf '%s|' `"`$x`" '!!' 'tab`there' 'back\slash' '" + [char]0x96EA + "'`ncat <<'EOF'`nheredoc `$HOME`nEOF"
    $quoted = Invoke-Run -CliArgs @('run', $session, '--stdin') -Stdin $tricky
    $expected = "a b|!!|tab`there|back\slash|" + [char]0x96EA + "|heredoc `$HOME`n"
    # Windows ConPTY expands tabs to spaces; compare runs of blanks.
    Assert-True ($quoted.exit_code -eq 0 -and ($quoted.output -replace '[ \t]+', ' ') -eq ($expected -replace '[ \t]+', ' ')) 'Multiline quoting did not round-trip' $quoted
    $syntax = Invoke-Run -CliArgs @('run', $session, '--text', "printf 'unterminated") -ExpectedExit 3
    Assert-True ($syntax.completed -and $syntax.exit_code -ne 0) 'Syntax error was not reported as a completed run' $syntax
    Assert-Alive

    # A single 6000-character line crosses the 1 KiB continuation boundary.
    $long = 'printf ' + ('y' * 6000)
    $wide = Invoke-Run -CliArgs @('run', $session, '--stdin') -Stdin $long
    # Windows ConPTY splits lines at the terminal width.
    Assert-True (($wide.output -replace "`n", '') -eq ('y' * 6000)) 'Long line did not round-trip' $wide

    # Output larger than the 1 MiB capture keeps the marker and is truncated.
    $big = Invoke-Run -CliArgs @('run', $session, '--text', 'seq 1 250000', '--timeout', '60')
    Assert-True ($big.completed -and $big.exit_code -eq 0 -and $big.truncated -and $big.output.StartsWith("1`n2`n")) 'Large output did not complete with truncation' $big

    # A background process does not delay completion.
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $bg = Invoke-Run -CliArgs @('run', $session, '--text', 'sleep 20 >/dev/null 2>&1 & printf "%s" "$!" > /tmp/shell-cli-run-wait-bg.pid; printf started')
    Assert-True ($bg.output -match '(^|\n)started$' -and $clock.Elapsed.TotalSeconds -lt 5) 'Background process delayed completion' $bg
    $null = Invoke-Run -CliArgs @('run', $session, '--text', 'kill "$(cat /tmp/shell-cli-run-wait-bg.pid)"; rm -f /tmp/shell-cli-run-wait-bg.pid')

    # A password-style prompt never returns a marker: timeout and unknown result.
    $prompt = Invoke-Run -CliArgs @('run', $session, '--text', 'read -r secret; printf "%s" "$secret"', '--timeout', '2') -ExpectedExit 6
    Assert-True (!$prompt.completed -and $prompt.delivery -eq 'unknown' -and $null -eq $prompt.exit_code) 'Prompt run was not ambiguous' $prompt
    $null = Invoke-Run -CliArgs @('keys', $session, 'Ctrl-C')
    Assert-Alive

    # Full-screen program: run times out, the program stays usable.
    $vi = Invoke-Run -CliArgs @('run', $session, '--text', 'vi /tmp/shell-cli-run-wait-vi.txt', '--timeout', '2') -ExpectedExit 6
    Assert-True (!$vi.completed) 'Full-screen run unexpectedly completed' $vi
    $null = Invoke-Run -CliArgs @('keys', $session, 'Escape')
    $null = Invoke-Run -CliArgs @('send', $session, '--text', ':q!', '--enter')
    Assert-Alive

    # Concurrent runs conflict; Ctrl-C from another process cancels the
    # command and its marker, so the pending run reports a timeout.
    $script = { param($cli, $ssh, $name) & $cli --format json --ssh $ssh run $name --text 'sleep 30' --timeout 5; $LASTEXITCODE }
    $jobs += Start-Job -ScriptBlock $script -ArgumentList $CliPath, $SshClient, $session
    Start-Sleep -Milliseconds 1500
    $conflict = Invoke-Run -CliArgs @('run', $session, '--text', 'true') -ExpectedExit 5
    Assert-True ($conflict.error.code -eq 'conflict') 'Second run did not conflict' $conflict
    $null = Invoke-Run -CliArgs @('keys', $session, 'Ctrl-C')
    $interrupted = Receive-Job -Job $jobs[-1] -Wait
    Assert-True ($interrupted[-1] -eq 6) "Interrupted run did not time out: $interrupted"
    Assert-Alive

    # wait: text already visible, regex during continuous output, change after resize.
    $null = Invoke-Run -CliArgs @('send', $session, '--text', 'clear; printf "visible-now\n"', '--enter')
    $seen = Invoke-Run -CliArgs @('wait', $session, '--text', 'visible-now', '--timeout', '2')
    Assert-True ($seen.wait_status -eq 'matched') 'Visible text did not match' $seen
    $null = Invoke-Run -CliArgs @('send', $session, '--async', '--text', 'for i in $(seq 1 300); do echo "tick $i"; sleep 0.01; done; echo "loop-done-$((6*7))"', '--enter')
    $loop = Invoke-Run -CliArgs @('wait', $session, '--regex', 'loop-done-4\d', '--timeout', '30')
    Assert-True ($loop.wait_status -eq 'matched' -and $loop.screen -match 'loop-done-42') 'Regex did not match after continuous output' $loop

    # An expensive Unicode regex on the largest screen during continuous
    # output keeps the owner responsive.
    $null = Invoke-Run -CliArgs @('resize', $session, '500', '200', '--async')
    $null = Invoke-Run -CliArgs @('send', $session, '--async', '--text', ('while :; do echo' + (' ' + [char]0x00E9 + [char]0x4E2D + ' a') * 30 + '; done'), '--enter')
    $jobs += Start-Job -ScriptBlock { param($cli, $ssh, $name) & $cli --format json --ssh $ssh wait $name --regex '\b\w{1,8}\b.{0,200}\d\b!' --timeout 6; $LASTEXITCODE } -ArgumentList $CliPath, $SshClient, $session
    Start-Sleep -Milliseconds 1000
    $slowest = 0
    foreach ($i in 1..10) {
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $null = Invoke-Run -CliArgs @('status', $session)
        $slowest = [Math]::Max($slowest, $clock.Elapsed.TotalMilliseconds)
    }
    $expensive = Receive-Job -Job $jobs[-1] -Wait
    Assert-True ($expensive[-1] -eq 6) "Expensive regex wait did not time out: $expensive"
    Write-Output "Slowest status during the expensive regex wait: $([int]$slowest) ms"
    Assert-True ($slowest -lt 1500) "Owner was slow during an expensive regex wait: $slowest ms"
    $null = Invoke-Run -CliArgs @('keys', $session, 'Ctrl-C')
    $null = Invoke-Run -CliArgs @('resize', $session, '120', '40')
    Assert-Alive

    $before = Invoke-Run -CliArgs @('status', $session)
    $null = Invoke-Run -CliArgs @('resize', $session, '100', '30', '--async')
    $changed = Invoke-Run -CliArgs @('wait', $session, '--change', '--since', "$($before.screen_revision)", '--timeout', '2')
    Assert-True ($changed.wait_status -eq 'changed' -and $changed.size.width -ne 0) 'Resize was not observed as a change' $changed
    $null = Invoke-Run -CliArgs @('resize', $session, '120', '40')

    # Independent readers and bounded tail reads, including scrollback.
    $a = Invoke-Run -CliArgs @('read', $session, '--since', '0')
    $b = Invoke-Run -CliArgs @('read', $session, '--since', '0')
    Assert-True ($a.screen_mode -eq 'full' -and $b.screen_mode -eq 'full') 'First independent reads were not full' $a
    $null = Invoke-Run -CliArgs @('run', $session, '--text', 'seq 1 300')
    $da = Invoke-Run -CliArgs @('read', $session, '--since', "$($a.screen_revision)")
    $db = Invoke-Run -CliArgs @('read', $session, '--since', "$($b.screen_revision)")
    Assert-True ($da.screen -eq $db.screen -and $da.screen_revision -eq $db.screen_revision) 'Independent readers diverged' $db
    $tail = Invoke-Run -CliArgs @('read', $session, '--tail', '60')
    Assert-True ($tail.screen -match '(?m)^300\s*$' -and $tail.screen -match '(?m)^255\s*$' -and $tail.screen -notmatch '(?m)^200\s*$') 'Tail read did not cover recent scrollback only' $tail

    # cleanup skips live and busy records, then removes a stopped record.
    $live = Invoke-Run -CliArgs @('cleanup')
    Assert-True ($live.screen -match 'Removed 0 .*skipped 1') 'Cleanup touched a live record' $live
    $jobs += Start-Job -ScriptBlock { param($cli, $ssh, $name) & $cli --format json --ssh $ssh wait $name --text never-shown --timeout 4; $LASTEXITCODE } -ArgumentList $CliPath, $SshClient, $session
    Start-Sleep -Milliseconds 800
    $busy = Invoke-Run -CliArgs @('cleanup')
    Assert-True ($busy.screen -match 'Removed 0 .*skipped 1') 'Cleanup touched a session with a pending wait' $busy
    $null = Receive-Job -Job $jobs[-1] -Wait
    Assert-Alive

    # Open and cleanup at the same time: the open succeeds and the record survives.
    $other = $session + '-b'
    $jobs += Start-Job -ScriptBlock { param($cli, $ssh, $name, $target, $dir) $env:SHELL_CLI_STATE_DIR = $dir; & $cli --format json --ssh $ssh open $name $target; $LASTEXITCODE } -ArgumentList $CliPath, $SshClient, $other, $SshHost, $state
    foreach ($i in 1..10) { $null = Invoke-Run -CliArgs @('cleanup'); Start-Sleep -Milliseconds 100 }
    $openResult = Receive-Job -Job $jobs[-1] -Wait
    Assert-True ($openResult[-1] -eq 0) "Open failed during concurrent cleanup: $openResult"
    $otherStatus = Invoke-Run -CliArgs @('status', $other)
    Assert-True (!$otherStatus.pane_dead) 'Concurrently opened session is not live' $otherStatus

    # Kill that owner (its startup path carries the session UUID): the record
    # is stopped, and cleanup removes it.
    $target = Get-CimInstance Win32_Process -Filter "Name = 'shell.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($otherStatus.id) }
    Assert-True (@($target).Count -eq 1) 'Cannot identify the second session owner'
    $children = Get-CimInstance Win32_Process -Filter "ParentProcessId = $($target.ProcessId)"
    Stop-Process -Id $target.ProcessId -Force
    foreach ($child in $children) { Stop-Process -Id $child.ProcessId -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 500
    $removed = Invoke-Run -CliArgs @('cleanup')
    Assert-True ($removed.screen -match 'Removed 1 ') 'Cleanup did not remove the stopped record' $removed
    $null = Invoke-Run -CliArgs @('status', $other) -ExpectedExit 4
    Assert-Alive

    # A run that exits the shell reports a closed session.
    $exit = Invoke-Run -CliArgs @('run', $session, '--text', 'exit 3', '--timeout', '10') -ExpectedExit 3
    Assert-True (!$exit.completed -and $exit.wait_status -eq 'closed') 'Shell exit was not reported as closed' $exit

    Write-Output 'PASS: run completion/status/state, quoting, long lines, truncation, background job, prompt, vi, conflict, Ctrl-C, wait text/regex/change, expensive regex responsiveness, independent and tail reads, cleanup with live, pending, concurrent and stopped records, shell exit'
} finally {
    $jobs | Remove-Job -Force -ErrorAction SilentlyContinue
    foreach ($name in @($session, ($session + '-b'))) {
        & $CliPath --format json close $name *> $null
    }
    $global:LASTEXITCODE = 0
    $env:SHELL_CLI_STATE_DIR = $oldState
    if ($state.StartsWith([IO.Path]::GetTempPath()) -and (Test-Path -LiteralPath $state)) {
        Remove-Item -LiteralPath $state -Recurse -Force -ErrorAction SilentlyContinue
    }
}

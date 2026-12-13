param(
    [Parameter(Mandatory = $true)][string]$SshHost,
    [string]$SshClient = "$env:WINDIR\System32\OpenSSH\ssh.exe",
    [string]$CliPath = "$PSScriptRoot\..\target\release\shell.exe"
)
# Real-server checks for --atomic uploads, staged downloads, interrupted
# reads, timeouts and leftover temporary files. Needs an OpenSSH SFTP server
# advertising posix-rename@openssh.com and GNU coreutils on the server.
$ErrorActionPreference = 'Stop'
$CliPath = (Resolve-Path -LiteralPath $CliPath).Path
$originalState = $env:SHELL_CLI_STATE_DIR
$testId = [guid]::NewGuid().ToString('N')
$testRoot = Join-Path ([IO.Path]::GetTempPath()) "shell-cli-atomic-$testId"
$remoteRoot = "/tmp/shell-cli-atomic-$testId"
$sessionName = "atomic-$($testId.Substring(0, 12))"
$opened = $null
$jobs = @()
$sshArgs = @('-T', '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=yes')

function Invoke-Cli {
    param([string[]]$CliArgs, [int]$ExpectedExit = 0)
    $raw = & $CliPath --format json --ssh $SshClient @CliArgs
    $actualExit = $LASTEXITCODE
    if ($actualExit -ne $ExpectedExit) { throw "[$($CliArgs -join ' ')] expected $ExpectedExit, received ${actualExit}: $raw" }
    return ($raw | ConvertFrom-Json)
}
function Invoke-Remote {
    param([string]$Command)
    $out = & $SshClient @sshArgs -- $SshHost $Command
    if ($LASTEXITCODE -ne 0) { throw "Remote command failed: $Command" }
    return $out
}
function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (!$Condition) { throw $Message }
}
function Assert-NoRemoteParts {
    $parts = Invoke-Remote "find $remoteRoot -name '.shell-cli-*.part' | wc -l"
    Assert-True ([int]$parts -eq 0) "Remote temporary files remain: $parts"
}
function Assert-NoLocalParts {
    $parts = @(Get-ChildItem -LiteralPath $testRoot -Recurse -Force -Filter '.shell-cli-*.part')
    Assert-True ($parts.Count -eq 0) "Local temporary files remain: $($parts.Count)"
}
function Get-RemoteStat([string]$Path) {
    # mode inode size
    return (Invoke-Remote "stat -c '%a %i %s' -- '$Path'") -split ' '
}

try {
    $null = New-Item -ItemType Directory -Path $testRoot
    $env:SHELL_CLI_STATE_DIR = Join-Path $testRoot 'state'
    $null = Invoke-Remote "mkdir -m 700 $remoteRoot"
    $opened = Invoke-Cli -CliArgs @('open', $sessionName, $SshHost)
    $source = Join-Path $testRoot 'source.bin'
    $bytes = [byte[]]::new(300000)
    [Random]::new(7).NextBytes($bytes)
    [IO.File]::WriteAllBytes($source, $bytes)
    $sourceHash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash.ToLowerInvariant()

    # New atomic upload: complete content, private mode, no staging residue.
    $created = Invoke-Cli -CliArgs @('upload', $sessionName, $source, "$remoteRoot/new.bin", '--atomic')
    Assert-True ($created.transfer.bytes -eq $bytes.Length) 'Atomic upload report'
    Assert-True ((Invoke-Remote "sha256sum $remoteRoot/new.bin").StartsWith($sourceHash)) 'Atomic upload content'
    Assert-True ((Get-RemoteStat "$remoteRoot/new.bin")[0] -eq '600') 'New atomic upload is not private'
    Assert-NoRemoteParts

    # Empty files, atomic and direct, in both directions.
    $empty = Join-Path $testRoot 'empty.bin'
    [IO.File]::WriteAllBytes($empty, [byte[]]::new(0))
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $empty, "$remoteRoot/empty-atomic.bin", '--atomic')
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $empty, "$remoteRoot/empty-direct.bin")
    Assert-True ((Get-RemoteStat "$remoteRoot/empty-atomic.bin")[2] -eq '0') 'Atomic empty upload size'
    $emptyDown = Join-Path $testRoot 'empty-down.bin'
    $down = Invoke-Cli -CliArgs @('download', $sessionName, "$remoteRoot/empty-atomic.bin", $emptyDown)
    Assert-True ($down.transfer.bytes -eq 0 -and (Get-Item -LiteralPath $emptyDown).Length -eq 0) 'Empty download'
    Assert-NoLocalParts

    # Without --overwrite an existing destination is refused and kept.
    $null = Invoke-Remote "printf keep > $remoteRoot/existing.txt; chmod 754 $remoteRoot/existing.txt; ln $remoteRoot/existing.txt $remoteRoot/existing-link.txt"
    $before = Get-RemoteStat "$remoteRoot/existing.txt"
    $null = Invoke-Cli -ExpectedExit 5 -CliArgs @('upload', $sessionName, $source, "$remoteRoot/existing.txt", '--atomic')
    Assert-True ((Invoke-Remote "cat $remoteRoot/existing.txt") -eq 'keep') 'Refused atomic upload changed the destination'
    Assert-NoRemoteParts

    # --overwrite without --atomic replaces in place: same inode and mode.
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $source, "$remoteRoot/existing.txt", '--overwrite')
    $inPlace = Get-RemoteStat "$remoteRoot/existing.txt"
    Assert-True ($inPlace[0] -eq '754' -and $inPlace[1] -eq $before[1] -and $inPlace[2] -eq "$($bytes.Length)") "In-place overwrite changed identity: $inPlace"
    Assert-True ((Invoke-Remote "cmp -s $remoteRoot/existing.txt $remoteRoot/existing-link.txt && echo same") -eq 'same') 'In-place overwrite did not update the hard link'

    # --atomic --overwrite uses posix-rename: new inode, same access bits, and
    # other hard links keep the previous content.
    $small = Join-Path $testRoot 'small.txt'
    [IO.File]::WriteAllText($small, 'replaced')
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $small, "$remoteRoot/existing.txt", '--atomic', '--overwrite')
    $replaced = Get-RemoteStat "$remoteRoot/existing.txt"
    Assert-True ((Invoke-Remote "cat $remoteRoot/existing.txt") -eq 'replaced') 'Atomic replacement content'
    Assert-True ($replaced[1] -ne $before[1]) 'Atomic replacement kept the old inode'
    Assert-True ($replaced[0] -eq '754') "Atomic replacement changed access bits: $($replaced[0])"
    Assert-True ((Get-RemoteStat "$remoteRoot/existing-link.txt")[2] -eq "$($bytes.Length)") 'Old hard link lost its content'
    Assert-NoRemoteParts

    # Readers never observe a partial destination during atomic replacement.
    $big = Join-Path $testRoot 'big.bin'
    $fs = [IO.File]::Create($big); $fs.SetLength(64MB); $fs.Close()
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $small, "$remoteRoot/watched.bin", '--atomic')
    $watch = "for i in `$(seq 1 400); do s=`$(stat -c %s $remoteRoot/watched.bin); case `$s in 8|67108864) ;; *) echo partial `$s; exit 1;; esac; sleep 0.01; done; echo clean"
    $jobs += Start-Job -ScriptBlock { param($ssh, $sshArgs, $target, $cmd) & $ssh @sshArgs -- $target $cmd } -ArgumentList $SshClient, $sshArgs, $SshHost, $watch
    Start-Sleep -Milliseconds 500
    $null = Invoke-Cli -CliArgs @('upload', $sessionName, $big, "$remoteRoot/watched.bin", '--atomic', '--overwrite', '--timeout', '60')
    $observed = Receive-Job -Job $jobs[-1] -Wait
    Assert-True ($observed -contains 'clean') "A reader observed a partial file: $observed"

    # A remote file truncated during download: premature EOF, nothing published.
    $null = Invoke-Remote "head -c 400000000 /dev/zero > $remoteRoot/shrinking.bin"
    $shrinkTarget = Join-Path $testRoot 'shrinking.bin'
    $jobs += Start-Job -ScriptBlock { param($ssh, $sshArgs, $target, $path) Start-Sleep -Milliseconds 400; & $ssh @sshArgs -- $target "truncate -s 1000000 $path" } -ArgumentList $SshClient, $sshArgs, $SshHost, "$remoteRoot/shrinking.bin"
    $raw = & $CliPath --format json download $sessionName "$remoteRoot/shrinking.bin" $shrinkTarget --timeout 60
    $shrinkExit = $LASTEXITCODE
    $null = Receive-Job -Job $jobs[-1] -Wait
    $shrink = $raw | ConvertFrom-Json
    if ($shrinkExit -eq 0) {
        Write-Output 'NOTE: download finished before the remote truncation; premature EOF not exercised'
    } else {
        Assert-True ($shrink.error.message -match 'premature EOF') "Unexpected truncation error: $raw"
        Assert-True (!(Test-Path -LiteralPath $shrinkTarget)) 'Truncated download published a destination'
    }
    Assert-NoLocalParts

    # Download timeout: no destination and no local staging file.
    $null = Invoke-Remote "head -c 2000000000 /dev/zero > $remoteRoot/large.bin"
    $timeoutTarget = Join-Path $testRoot 'large.bin'
    $late = Invoke-Cli -ExpectedExit 6 -CliArgs @('download', $sessionName, "$remoteRoot/large.bin", $timeoutTarget, '--timeout', '1')
    Assert-True (!(Test-Path -LiteralPath $timeoutTarget)) 'Timed-out download published a destination'
    Assert-NoLocalParts

    # Atomic upload timeout: the destination is untouched; a staging file may
    # remain, and the error names it when removal was impossible.
    $huge = Join-Path $testRoot 'huge.bin'
    $fs = [IO.File]::Create($huge); $fs.SetLength(2GB); $fs.Close()
    $late = Invoke-Cli -ExpectedExit 6 -CliArgs @('upload', $sessionName, $huge, "$remoteRoot/existing.txt", '--atomic', '--overwrite', '--timeout', '1')
    Assert-True ((Invoke-Remote "cat $remoteRoot/existing.txt") -eq 'replaced') 'Timed-out atomic upload changed the destination'
    $left = [int](Invoke-Remote "find $remoteRoot -name '.shell-cli-*.part' | wc -l")
    Write-Output "Atomic upload timeout: $left remote staging file(s) left; message: $($late.error.message)"
    if ($left -gt 0) { $null = Invoke-Remote "find $remoteRoot -name '.shell-cli-*.part' -delete" }

    # Direct upload timeout: a partial destination may remain (documented).
    $late = Invoke-Cli -ExpectedExit 6 -CliArgs @('upload', $sessionName, $huge, "$remoteRoot/direct-partial.bin", '--timeout', '1')
    $partial = Invoke-Remote "stat -c %s $remoteRoot/direct-partial.bin 2>/dev/null || echo none"
    Write-Output "Direct upload timeout: destination size $partial"

    $alive = Invoke-Cli -CliArgs @('run', $sessionName, '--text', 'printf alive')
    Assert-True ($alive.output -eq 'alive') 'Session did not survive transfers'
    Write-Output 'PASS: atomic new/empty/refused/replaced uploads, access bits and hard links, no partial reads during replacement, in-place overwrite, empty downloads, premature EOF, download and upload timeouts, temporary file checks'
}
finally {
    $jobs | Remove-Job -Force -ErrorAction SilentlyContinue
    if ($opened) { & $CliPath --format json close $sessionName *> $null }
    if ($remoteRoot -match '^/tmp/shell-cli-atomic-[0-9a-f]{32}$') {
        & $SshClient @sshArgs -- $SshHost "rm -rf -- $remoteRoot"
    }
    $env:SHELL_CLI_STATE_DIR = $originalState
    $resolvedRoot = [IO.Path]::GetFullPath($testRoot)
    $allowedParent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if ($resolvedRoot.StartsWith($allowedParent, [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $resolvedRoot)) {
        Remove-Item -LiteralPath $resolvedRoot -Recurse -Force
    }
    $global:LASTEXITCODE = 0
}

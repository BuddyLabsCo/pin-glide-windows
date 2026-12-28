$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'production-policy.ps1')
. (Join-Path $PSScriptRoot 'package-info.ps1')
. (Join-Path $PSScriptRoot 'resource-check.ps1')

function Assert-Rejected([scriptblock] $action, [string] $message) {
    try {
        & $action | Out-Null
    } catch {
        if (!$_.Exception.Message.Contains($message)) { throw }
        return
    }
    throw "Expected rejection: $message"
}

function Get-FirstApplicationPath([string] $name) {
    (Get-Command $name -CommandType Application -TotalCount 1).Source
}

$repository = 'BuddyLabsCo/pin-glide-windows'
$pull = @{
    merged_at = '2026-12-26T15:35:38Z'
    head = @{ ref = 'auto-release'; repo = @{ full_name = $repository } }
    base = @{ ref = 'main'; repo = @{ full_name = $repository } }
}

function gh {
    $json = $pull | ConvertTo-Json -Depth 5 -Compress
    if ($args[1] -ceq "repos/$repository/commits/$head/pulls") { return "[[$json]]" }
    throw "Unexpected GitHub request: $args"
}

if ((Get-ProductionSigningMode '' '') -ne 'unsigned') { throw 'Expected unsigned packaging.' }
if ((Get-ProductionSigningMode ('a' * 40) 'https://timestamp.example.com') -ne 'signed') {
    throw 'Expected signed packaging.'
}
Assert-Rejected { Get-ProductionSigningMode ('a' * 40) '' } 'Both production signing variables'
Assert-Rejected { Get-ProductionSigningMode '' 'https://timestamp.example.com' } 'Both production signing variables'
Assert-Rejected { Get-ProductionSigningMode ' ' 'https://timestamp.example.com' } 'Invalid signing configuration'
Assert-Rejected { Get-ProductionSigningMode (('a' * 40) + "`n") 'https://timestamp.example.com' } 'Invalid signing configuration'
Assert-Rejected { Get-ProductionSigningMode ('a' * 40) 'not-a-url' } 'Invalid signing configuration'
Assert-Rejected { Get-ProductionSigningMode ('a' * 40) 'https://timestamp.example.com:99999' } 'Invalid signing configuration'

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$target = (New-Item -ItemType Directory -Force (Join-Path $root 'target')).FullName

$cargoConfigPath = Join-Path $root '.cargo/config.toml'
if (!(Test-Path -LiteralPath $cargoConfigPath -PathType Leaf)) {
    throw 'Missing repository Cargo configuration (.cargo/config.toml).'
}
$cargoConfig = [IO.File]::ReadAllText($cargoConfigPath)
$envMatches = [regex]::Matches($cargoConfig, '(?ms)^\[env\]\r?\n(.*?)(?=^\[|\z)')
if ($envMatches.Count -ne 1) {
    throw 'Expected one [env] section in .cargo/config.toml.'
}
$envBody = $envMatches[0].Groups[1].Value
if ([regex]::Matches($envBody, '(?m)^AWS_LC_SYS_PREBUILT_NASM(?:\s*=|\s*\.)').Count -ne 1 -or
    [regex]::Matches($envBody, '(?m)^AWS_LC_SYS_PREBUILT_NASM\s*=\s*"1"(?:\s*#[^\r\n]*)?\r?$').Count -ne 1) {
    throw 'Expected a single AWS_LC_SYS_PREBUILT_NASM = "1" entry under [env] in .cargo/config.toml.'
}

& {
    function cargo { throw 'cargo must not be invoked by Get-WindowsProductVersion.' }

    $manifestRoot = Join-Path $target "manifest-version-$([guid]::NewGuid().ToString('N'))"
    $manifestDir = Join-Path $manifestRoot 'crates/windows-app'
    $manifestPath = Join-Path $manifestDir 'Cargo.toml'
    try {
        New-Item -ItemType Directory -Force $manifestDir | Out-Null
        $lockText = [IO.File]::ReadAllText((Join-Path $root 'Cargo.lock'))
        $lockMatch = [regex]::Match($lockText, '(?m)^\[\[package\]\]\r?\nname = "windows-app"\r?\nversion = "([^"\r\n]+)"\r?$')
        if (!$lockMatch.Success) { throw 'Expected windows-app package entry in Cargo.lock.' }
        $repoVersion = Get-WindowsProductVersion $root
        if ($repoVersion -cne $lockMatch.Groups[1].Value) {
            throw "Repository windows-app version '$repoVersion' did not match Cargo.lock '$($lockMatch.Groups[1].Value)'."
        }

        $lfManifest = "[package]`nname = `"windows-app`"`nversion = `"1.2.3`"`n`n[dependencies]`nother = `"9.9.9`"`nversion = `"8.8.8`"`n"
        [IO.File]::WriteAllText($manifestPath, $lfManifest)
        if ((Get-WindowsProductVersion $manifestRoot) -cne '1.2.3') {
            throw 'Expected Get-WindowsProductVersion to parse LF manifest without Cargo workspace or .core/.'
        }

        $crlfManifest = "[package]`r`nname = `"windows-app`"`r`nversion = `"65535.65535.65535`"`r`n`r`n[[bin]]`r`nname = `"pin-glide`"`r`n"
        [IO.File]::WriteAllText($manifestPath, $crlfManifest)
        if ((Get-WindowsProductVersion $manifestRoot) -cne '65535.65535.65535') {
            throw 'Expected Get-WindowsProductVersion to parse CRLF manifest at Windows resource limit.'
        }

        $unicodeDigit = [char]0x0663
        $invalidManifests = @(
            @{ Content = "[dependencies]`nname = `"windows-app`"`nversion = `"1.2.3`"`n"; Error = 'windows-app' }
            @{ Content = "[package]`nname = `"other`"`nversion = `"1.2.3`"`n"; Error = 'windows-app' }
            @{ Content = "[package]`nname = `"windows-app`"`nname = `"windows-app`"`nversion = `"1.2.3`"`n"; Error = 'windows-app' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"1.2.3`"`n`n[package]`nname = `"windows-app`"`nversion = `"1.2.4`"`n"; Error = 'windows-app' }
            @{ Content = "[package]`nname = `"windows-app`"`n`n[dependencies]`nversion = `"1.2.3`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion.workspace = true`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"1.2.3`"`nversion = `"1.2.4`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"not-a-version`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"01.2.3`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"1.2`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"1.2.3-beta`"`n"; Error = 'version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"1.2.1$unicodeDigit`"`n"; Error = 'stable Cargo version' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"65536.0.0`"`n"; Error = 'Windows version resource' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"0.65536.0`"`n"; Error = 'Windows version resource' }
            @{ Content = "[package]`nname = `"windows-app`"`nversion = `"0.0.65536`"`n"; Error = 'Windows version resource' }
        )
        foreach ($case in $invalidManifests) {
            [IO.File]::WriteAllText($manifestPath, $case.Content)
            Assert-Rejected { Get-WindowsProductVersion $manifestRoot } $case.Error
        }

        Remove-Item -LiteralPath $manifestPath
        Assert-Rejected { Get-WindowsProductVersion $manifestRoot } 'manifest'
    } finally {
        Remove-Item -LiteralPath $manifestRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$workflowOutput = Join-Path $target "release-$([guid]::NewGuid()).output"
$head = & git -C $root rev-parse HEAD
if ($LASTEXITCODE -ne 0) { throw 'Git checkout is unavailable.' }
$pull.merge_commit_sha = $head
$previous = @{}
$environment = @{
    GITHUB_EVENT_NAME = 'push'
    GITHUB_REF = 'refs/heads/main'
    AUTHORIZED_COMMIT = $head
    GITHUB_REPOSITORY = $repository
    GITHUB_SHA = $head
    GITHUB_OUTPUT = $workflowOutput
    PINGLIDE_SERVICE_URL = 'http://localhost'
    PINGLIDE_SIGNING_THUMBPRINT = ''
    PINGLIDE_TIMESTAMP_URL = ''
}
try {
    foreach ($name in $environment.Keys) {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name)
        [Environment]::SetEnvironmentVariable($name, $environment[$name])
    }
    $eligibility = Join-Path $PSScriptRoot 'production-eligibility.ps1'
    function Assert-Eligibility([string] $expected) {
        [IO.File]::WriteAllText($workflowOutput, '')
        & $eligibility
        if ([IO.File]::ReadAllText($workflowOutput).Trim() -cne $expected) {
            throw "Expected release eligibility output: $expected"
        }
    }
    Assert-Eligibility "eligible=true`ncommit=$head"
    $pull.head.ref = 'Auto-Release'
    Assert-Eligibility 'eligible=false'
    $pull.head.ref = 'auto-release'
    $pull.head.repo.full_name = 'fork/pin-glide-windows'
    Assert-Eligibility 'eligible=false'
    $pull.head.repo.full_name = $repository
    $pull.base.ref = 'other'
    Assert-Eligibility 'eligible=false'
    $pull.base.ref = 'main'
    $pull.merge_commit_sha = 'a' * 40
    Assert-Eligibility 'eligible=false'
    $pull.merge_commit_sha = $head
    $pull.merged_at = $null
    Assert-Eligibility 'eligible=false'
    Assert-Rejected { Get-AuthorizedReleaseCommit ('b' * 40) } 'Merge SHA mismatch'
    $env:GITHUB_EVENT_NAME = 'pull_request'
    Assert-Rejected { & $eligibility } 'Unauthorized release event'
    Assert-Rejected { Get-AuthorizedReleaseCommit $head } 'Unauthorized release event'
    $env:GITHUB_EVENT_NAME = 'push'
    $env:GITHUB_REF = 'refs/heads/other'
    Assert-Rejected { & $eligibility } 'Unauthorized release event'
    Assert-Rejected { Get-AuthorizedReleaseCommit $head } 'Unauthorized release event'
    $env:GITHUB_REF = 'refs/heads/main'
    [IO.File]::WriteAllText($workflowOutput, '')
    $candidate = Join-Path $PSScriptRoot 'production-candidate.ps1'
    $PSDefaultParameterValues = @{ '*:DevelopmentTransport' = $true }
    Assert-Rejected { & $candidate } 'Set PINGLIDE_SERVICE_URL'
    $env:PINGLIDE_SERVICE_URL = 'https://localhost'
    $env:PINGLIDE_SIGNING_THUMBPRINT = 'a' * 40
    Assert-Rejected { & $candidate } 'Both production signing variables'
    $env:PINGLIDE_TIMESTAMP_URL = 'https://timestamp.example.com'
    $missingSignTool = "missing-sign-tool-$([guid]::NewGuid()).exe"
    $PSDefaultParameterValues['*:SignTool'] = $missingSignTool
    $artifacts = @('Pin-Glide-Setup-x64.exe', 'Pin-Glide-Setup-x64-unsigned.exe', 'release-candidate.json') |
        ForEach-Object { Join-Path $target "packaging/windows/$_" }
    $before = @{}
    foreach ($artifact in $artifacts) {
        $before[$artifact] = if (Test-Path -LiteralPath $artifact) {
            (Get-FileHash -LiteralPath $artifact).Hash
        }
    }
    Assert-Rejected { & $candidate } $missingSignTool
    foreach ($artifact in $artifacts) {
        $after = if (Test-Path -LiteralPath $artifact) { (Get-FileHash -LiteralPath $artifact).Hash }
        if ($after -ne $before[$artifact]) { throw "Signing failure changed $artifact." }
    }
    if ((Get-Item -LiteralPath $workflowOutput).Length -ne 0) {
        throw 'Signing failure emitted successful artifact output.'
    }
} finally {
    foreach ($name in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previous[$name])
    }
    Remove-Item -LiteralPath $workflowOutput -ErrorAction SilentlyContinue
}

# Verify build.ps1 Core sync --check guardrail ordering and offline rejection
& {
    $guardRoot = Join-Path $target "build-guard-$([guid]::NewGuid().ToString('N'))"
    $fakeBin = Join-Path $guardRoot 'fake-bin'
    $localCheckout = Join-Path $guardRoot 'local-core-checkout'
    $nodePath = Get-FirstApplicationPath 'node'
    $nodeDir = Split-Path -Parent $nodePath
    $system32 = [Environment]::GetFolderPath('System')
    $savedEnv = @{
        PATH = $env:PATH
        PINGLIDE_SERVICE_URL = $env:PINGLIDE_SERVICE_URL
        PINGLIDE_SIGNING_THUMBPRINT = $env:PINGLIDE_SIGNING_THUMBPRINT
        PINGLIDE_TIMESTAMP_URL = $env:PINGLIDE_TIMESTAMP_URL
    }
    try {
        foreach ($dir in @(
            'packaging/windows', 'scripts/core', 'crates/windows-app', 'fake-bin',
            'local-core-checkout/crates/receiver-core/src/service',
            'local-core-checkout/generated/http-client'
        )) {
            New-Item -ItemType Directory -Force (Join-Path $guardRoot $dir) | Out-Null
        }
        foreach ($file in @(
            'packaging/windows/build.ps1',
            'packaging/windows/package-info.ps1',
            'packaging/windows/production-policy.ps1',
            'scripts/core/sync.mjs',
            'core.lock.json',
            'rust-toolchain.toml',
            'crates/windows-app/Cargo.toml'
        )) {
            Copy-Item -LiteralPath (Join-Path $root $file) -Destination (Join-Path $guardRoot $file)
        }
        [IO.File]::WriteAllText((Join-Path $fakeBin 'cargo.cmd'), "@echo off`r`necho cargo must not be invoked 1>&2`r`nexit /b 99`r`n")
        [IO.File]::WriteAllBytes((Join-Path $fakeBin 'makensis.exe'), [byte[]]@())
        $env:PATH = "$fakeBin;$nodeDir;$system32;$system32\WindowsPowerShell\v1.0"

        function Invoke-IsolatedBuild([string[]] $ExtraArgs) {
            $script = Join-Path $guardRoot 'packaging/windows/build.ps1'
            $prevPref = $ErrorActionPreference
            try {
                $ErrorActionPreference = 'Continue'
                $out = & powershell.exe -NoProfile -File $script @ExtraArgs 2>&1 | Out-String
                $code = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = $prevPref
                $global:LASTEXITCODE = 0
            }
            [pscustomobject]@{ ExitCode = $code; Output = $out }
        }

        # 1. Invalid origin still fails with PowerShell origin diagnostic even when .core/ is missing.
        $env:PINGLIDE_SERVICE_URL = 'http://localhost'
        $env:PINGLIDE_SIGNING_THUMBPRINT = ''
        $env:PINGLIDE_TIMESTAMP_URL = ''
        $res = Invoke-IsolatedBuild @('-Unsigned')
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('Set PINGLIDE_SERVICE_URL') -or $res.Output.Contains('Core sync verification failed')) {
            throw "Expected origin validation before Core --check: $($res.Output)"
        }

        # 2. Invalid signing configuration still fails with PowerShell signing diagnostic even when .core/ is missing.
        $env:PINGLIDE_SERVICE_URL = 'https://service.example.com'
        $env:PINGLIDE_SIGNING_THUMBPRINT = 'a' * 40
        $env:PINGLIDE_TIMESTAMP_URL = ''
        $res = Invoke-IsolatedBuild @()
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('Both production signing variables') -or $res.Output.Contains('Core sync verification failed')) {
            throw "Expected signing validation before Core --check: $($res.Output)"
        }

        # 3. Missing .core/ fails Core --check before cargo build.
        $env:PINGLIDE_SIGNING_THUMBPRINT = ''
        $res = Invoke-IsolatedBuild @('-Unsigned')
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('.core/ is missing') -or $res.Output.Contains('cargo must not be invoked')) {
            throw "Expected missing .core/ rejection before cargo: $($res.Output)"
        }

        # 4. Valid hydrated .core/ passes --check and reaches cargo build.
        $lock = Get-Content -LiteralPath (Join-Path $root 'core.lock.json') -Raw | ConvertFrom-Json
        $coreDir = Join-Path $guardRoot '.core'
        foreach ($dir in @('crates/receiver-core', 'scripts/contracts')) {
            New-Item -ItemType Directory -Force (Join-Path $coreDir $dir) | Out-Null
        }
        [IO.File]::WriteAllText((Join-Path $coreDir 'Cargo.toml'), "[workspace.package]`nversion = `"$($lock.version)`"`n")
        [IO.File]::WriteAllText((Join-Path $coreDir 'crates/receiver-core/Cargo.toml'), "[package]`nname = `"receiver-core`"`nversion.workspace = true`n")
        [IO.File]::WriteAllText((Join-Path $coreDir 'scripts/contracts/service.lock.json'), ($lock.service_contract | ConvertTo-Json -Compress))
        $validState = [ordered]@{
            mode = 'release'
            repository = $lock.repository
            tag = $lock.tag
            version = $lock.version
            commit = $lock.commit
            asset = $lock.asset.filename
            sha256 = $lock.asset.sha256
            size = $lock.asset.size
        } | ConvertTo-Json
        [IO.File]::WriteAllText((Join-Path $coreDir '.sync-state.json'), $validState)
        $res = Invoke-IsolatedBuild @('-Unsigned')
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('cargo must not be invoked')) {
            throw "Expected valid .core/ to pass --check and invoke cargo: $($res.Output)"
        }

        # 5. Drifted .core/ (.sync-state.json mismatch) fails Core --check before cargo build.
        $driftedState = $validState.Replace($lock.commit, ('0' * 40))
        [IO.File]::WriteAllText((Join-Path $coreDir '.sync-state.json'), $driftedState)
        $res = Invoke-IsolatedBuild @('-Unsigned')
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('does not match core.lock.json') -or $res.Output.Contains('cargo must not be invoked')) {
            throw "Expected drifted .core/ rejection before cargo: $($res.Output)"
        }

        # 6. --local Windows directory junction .core fails Core --check before cargo build.
        Remove-Item -LiteralPath $coreDir -Recurse -Force
        [IO.File]::WriteAllText((Join-Path $localCheckout 'crates/receiver-core/Cargo.toml'), "[package]`nname = `"receiver-core`"`n")
        [IO.File]::WriteAllText((Join-Path $localCheckout 'crates/receiver-core/src/service/origin.rs'), "// fixture`n")
        [IO.File]::WriteAllText((Join-Path $localCheckout 'generated/http-client/Cargo.toml'), "[package]`nname = `"pin-glide-http`"`n")
        & $nodePath (Join-Path $guardRoot 'scripts/core/sync.mjs') --local $localCheckout | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'Failed to mount --local junction fixture.' }
        $res = Invoke-IsolatedBuild @('-Unsigned')
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('symlink or directory junction') -or $res.Output.Contains('cargo must not be invoked')) {
            throw "Expected --local junction rejection before cargo: $($res.Output)"
        }
    } finally {
        foreach ($name in $savedEnv.Keys) {
            [Environment]::SetEnvironmentVariable($name, $savedEnv[$name])
        }
        $coreLink = Join-Path $guardRoot '.core'
        if (Test-Path -LiteralPath $coreLink) {
            $item = Get-Item -LiteralPath $coreLink -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                [IO.Directory]::Delete($coreLink)
            }
        }
        Remove-Item -LiteralPath $guardRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# Verify build.ps1 and test harness resolve only the first PATH-precedence executable when duplicates exist and fail closed when missing
& {
    $dupRoot = Join-Path $target "dup-path-$([guid]::NewGuid().ToString('N'))"
    $firstBin = Join-Path $dupRoot 'first-bin'
    $secondBin = Join-Path $dupRoot 'second-bin'
    $cargoBin = Join-Path $dupRoot 'cargo-bin'
    $traceFile = Join-Path $dupRoot 'trace.log'
    $system32 = [Environment]::GetFolderPath('System')
    $realNode = Get-FirstApplicationPath 'node'
    $savedEnv = @{
        PATH = $env:PATH
        PINGLIDE_SERVICE_URL = $env:PINGLIDE_SERVICE_URL
        PINGLIDE_SIGNING_THUMBPRINT = $env:PINGLIDE_SIGNING_THUMBPRINT
        PINGLIDE_TIMESTAMP_URL = $env:PINGLIDE_TIMESTAMP_URL
        PINGLIDE_TEST_REAL_NODE = $env:PINGLIDE_TEST_REAL_NODE
        PINGLIDE_TEST_TRACE_FILE = $env:PINGLIDE_TEST_TRACE_FILE
        PINGLIDE_TEST_TARGET_DIR = $env:PINGLIDE_TEST_TARGET_DIR
    }
    try {
        foreach ($dir in @(
            'packaging/windows', 'scripts/core', 'crates/windows-app',
            '.core/crates/receiver-core', '.core/scripts/contracts',
            'first-bin', 'second-bin', 'cargo-bin'
        )) {
            New-Item -ItemType Directory -Force (Join-Path $dupRoot $dir) | Out-Null
        }
        foreach ($file in @(
            'packaging/windows/build.ps1',
            'packaging/windows/package-info.ps1',
            'packaging/windows/production-policy.ps1',
            'scripts/core/sync.mjs',
            'core.lock.json',
            'rust-toolchain.toml',
            'crates/windows-app/Cargo.toml'
        )) {
            Copy-Item -LiteralPath (Join-Path $root $file) -Destination (Join-Path $dupRoot $file)
        }
        [IO.File]::WriteAllText((Join-Path $dupRoot 'packaging/windows/resource-check.ps1'), "param([string]`$Executable, [string]`$Kind)`r`n")
        [IO.File]::WriteAllText((Join-Path $dupRoot 'packaging/windows/installer.nsi'), "; stub`r`n")

        $lock = Get-Content -LiteralPath (Join-Path $root 'core.lock.json') -Raw | ConvertFrom-Json
        [IO.File]::WriteAllText((Join-Path $dupRoot '.core/Cargo.toml'), "[workspace.package]`nversion = `"$($lock.version)`"`n")
        [IO.File]::WriteAllText((Join-Path $dupRoot '.core/crates/receiver-core/Cargo.toml'), "[package]`nname = `"receiver-core`"`nversion.workspace = true`n")
        [IO.File]::WriteAllText((Join-Path $dupRoot '.core/scripts/contracts/service.lock.json'), ($lock.service_contract | ConvertTo-Json -Compress))
        $validState = [ordered]@{
            mode = 'release'
            repository = $lock.repository
            tag = $lock.tag
            version = $lock.version
            commit = $lock.commit
            asset = $lock.asset.filename
            sha256 = $lock.asset.sha256
            size = $lock.asset.size
        } | ConvertTo-Json
        [IO.File]::WriteAllText((Join-Path $dupRoot '.core/.sync-state.json'), $validState)

        $shimExe = Join-Path $dupRoot 'tool-shim.exe'
        Add-Type -OutputType ConsoleApplication -OutputAssembly $shimExe -TypeDefinition @'
using System;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Text;

public static class PackagingToolShim {
    static string QuoteArg(string arg) {
        if (arg.Length == 0) return "\"\"";
        var sb = new StringBuilder("\"");
        int backslashes = 0;
        for (int i = 0; i < arg.Length; i++) {
            char c = arg[i];
            if (c == '\\') {
                backslashes++;
            } else if (c == '"') {
                sb.Append('\\', backslashes * 2 + 1).Append('"');
                backslashes = 0;
            } else {
                sb.Append('\\', backslashes).Append(c);
                backslashes = 0;
            }
        }
        sb.Append('\\', backslashes * 2).Append('"');
        return sb.ToString();
    }

    public static int Main(string[] args) {
        string exePath = Assembly.GetExecutingAssembly().Location;
        string dirName = Path.GetFileName(Path.GetDirectoryName(exePath)).ToLowerInvariant();
        string toolName = Path.GetFileNameWithoutExtension(exePath).ToLowerInvariant();
        if (dirName == "second-bin") {
            Console.Error.WriteLine("shadowed " + toolName + " must not be invoked: " + exePath);
            return 88;
        }
        string trace = Environment.GetEnvironmentVariable("PINGLIDE_TEST_TRACE_FILE");
        if (!string.IsNullOrEmpty(trace)) {
            File.AppendAllText(trace, toolName + "|" + exePath + "|" + string.Join(" ", args) + Environment.NewLine);
        }
        if (toolName == "node") {
            var quoted = new string[args.Length];
            for (int i = 0; i < args.Length; i++) quoted[i] = QuoteArg(args[i]);
            var start = new ProcessStartInfo {
                FileName = Environment.GetEnvironmentVariable("PINGLIDE_TEST_REAL_NODE"),
                Arguments = string.Join(" ", quoted),
                UseShellExecute = false
            };
            using (var proc = Process.Start(start)) {
                proc.WaitForExit();
                return proc.ExitCode;
            }
        }
        if (toolName == "makensis") {
            for (int i = 0; i < args.Length; i++) {
                if (args[i].StartsWith("/DOUTPUT=", StringComparison.OrdinalIgnoreCase)) {
                    string outputPath = args[i].Substring("/DOUTPUT=".Length);
                    File.WriteAllBytes(outputPath, new byte[] { 0x4D, 0x5A });
                }
            }
            return 0;
        }
        return 0;
    }
}
'@
        foreach ($bin in $firstBin, $secondBin) {
            foreach ($tool in 'node.exe', 'makensis.exe', 'signtool.exe') {
                Copy-Item -LiteralPath $shimExe -Destination (Join-Path $bin $tool)
            }
        }
        $cargoCmd = @"
@echo off
if defined PINGLIDE_TEST_TRACE_FILE echo cargo^|cargo.cmd^|%*>>"%PINGLIDE_TEST_TRACE_FILE%"
mkdir "%PINGLIDE_TEST_TARGET_DIR%\x86_64-pc-windows-msvc\release" 2>nul
echo stub>"%PINGLIDE_TEST_TARGET_DIR%\x86_64-pc-windows-msvc\release\pin-glide.exe"
exit /b 0
"@
        [IO.File]::WriteAllText((Join-Path $cargoBin 'cargo.cmd'), $cargoCmd)

        $env:PINGLIDE_TEST_REAL_NODE = $realNode
        $env:PINGLIDE_TEST_TRACE_FILE = $traceFile
        $env:PINGLIDE_TEST_TARGET_DIR = Join-Path $dupRoot 'target'
        $env:PINGLIDE_SERVICE_URL = 'https://service.example.com'
        $env:PINGLIDE_SIGNING_THUMBPRINT = ''
        $env:PINGLIDE_TIMESTAMP_URL = ''
        $baseSystemPath = "$cargoBin;$system32;$system32\WindowsPowerShell\v1.0"
        $dupScript = (Join-Path $dupRoot 'packaging/windows/build.ps1').Replace("'", "''")

        function Invoke-DupBuild([string] $Command) {
            $prevPref = $ErrorActionPreference
            try {
                $ErrorActionPreference = 'Continue'
                $out = & powershell.exe -NoProfile -Command $Command 2>&1 | Out-String
                $code = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = $prevPref
                $global:LASTEXITCODE = 0
            }
            [pscustomobject]@{ ExitCode = $code; Output = $out }
        }

        # 0. Test harness helper returns a scalar PATH-precedence string under duplicate PATH entries and fails closed when absent.
        $env:PATH = "$firstBin;$secondBin;$baseSystemPath"
        $firstNode = Join-Path $firstBin 'node.exe'
        $firstMakensis = Join-Path $firstBin 'makensis.exe'
        $firstSigntool = Join-Path $firstBin 'signtool.exe'
        $resolvedNode = Get-FirstApplicationPath 'node'
        if ($resolvedNode -isnot [string] -or $resolvedNode -ine $firstNode) {
            throw "Expected scalar first node path '$firstNode', got '$resolvedNode'."
        }
        $resolvedNodeDir = Split-Path -Parent $resolvedNode
        if ($resolvedNodeDir -isnot [string] -or $resolvedNodeDir -ine $firstBin) {
            throw "Expected scalar node directory '$firstBin', got '$resolvedNodeDir'."
        }
        $resolvedMakensis = Get-FirstApplicationPath 'makensis.exe'
        if ($resolvedMakensis -isnot [string] -or $resolvedMakensis -ine $firstMakensis) {
            throw "Expected scalar first makensis.exe path '$firstMakensis', got '$resolvedMakensis'."
        }
        Assert-Rejected { Get-FirstApplicationPath "missing-app-$([guid]::NewGuid().ToString('N')).exe" } 'not recognized'

        # 1. Unsigned build resolves first node.exe and makensis.exe when duplicates exist on PATH.
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        $res = Invoke-DupBuild "& '$dupScript' -Unsigned"
        if ($res.ExitCode -ne 0) {
            throw "Expected unsigned build to succeed with duplicate PATH executables: $($res.Output)"
        }
        $traceLines = @(Get-Content -LiteralPath $traceFile)
        if (!($traceLines | Where-Object { $_.StartsWith("node|$firstNode|", [StringComparison]::OrdinalIgnoreCase) })) {
            throw "Expected first node.exe to run Core --check. Trace: $($traceLines -join '; ')"
        }
        if (!($traceLines | Where-Object { $_.StartsWith("makensis|$firstMakensis|", [StringComparison]::OrdinalIgnoreCase) })) {
            throw "Expected first makensis.exe to run installer build. Trace: $($traceLines -join '; ')"
        }
        if ($res.Output.Contains('shadowed ')) {
            throw "Shadowed executable was invoked: $($res.Output)"
        }
        if (!(Test-Path -LiteralPath (Join-Path $dupRoot 'target/packaging/windows/Pin-Glide-Setup-x64-unsigned.exe') -PathType Leaf)) {
            throw 'Expected unsigned build with duplicate PATH executables to produce installer artifact.'
        }

        # 2. Signed build resolves first signtool.exe, makensis.exe, and node.exe as scalar strings.
        $thumbprint = 'a' * 40
        $env:PINGLIDE_SIGNING_THUMBPRINT = $thumbprint
        $env:PINGLIDE_TIMESTAMP_URL = 'https://timestamp.example.com'
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        $signedCmd = @"
`$ErrorActionPreference = 'Stop'
function Get-Item {
    param([string] `$LiteralPath)
    if (`$LiteralPath -eq 'Cert:\CurrentUser\My\$thumbprint') {
        return [pscustomobject]@{ HasPrivateKey = `$true }
    }
    Microsoft.PowerShell.Management\Get-Item -LiteralPath `$LiteralPath @args
}
& '$dupScript'
"@
        $res = Invoke-DupBuild $signedCmd
        if ($res.ExitCode -ne 0) {
            throw "Expected signed build to succeed with duplicate PATH executables: $($res.Output)"
        }
        $traceLines = @(Get-Content -LiteralPath $traceFile)
        if (!($traceLines | Where-Object { $_.StartsWith("node|$firstNode|", [StringComparison]::OrdinalIgnoreCase) })) {
            throw "Expected first node.exe to run Core --check during signed build. Trace: $($traceLines -join '; ')"
        }
        if (!($traceLines | Where-Object { $_.StartsWith("signtool|$firstSigntool|sign ", [StringComparison]::OrdinalIgnoreCase) })) {
            throw "Expected first signtool.exe to sign artifacts. Trace: $($traceLines -join '; ')"
        }
        if (!($traceLines | Where-Object { $_.StartsWith("signtool|$firstSigntool|verify ", [StringComparison]::OrdinalIgnoreCase) })) {
            throw "Expected first signtool.exe to verify artifacts. Trace: $($traceLines -join '; ')"
        }
        if (!($traceLines | Where-Object {
            $_.StartsWith("makensis|$firstMakensis|", [StringComparison]::OrdinalIgnoreCase) -and
            $_.Contains("/DSIGNTOOL=$firstSigntool /DSIGN_ARGS=") -and
            !$_.Contains($secondBin)
        })) {
            throw "Expected makensis.exe to receive scalar /DSIGNTOOL=$firstSigntool. Trace: $($traceLines -join '; ')"
        }
        if ($res.Output.Contains('shadowed ')) {
            throw "Shadowed executable was invoked during signed build: $($res.Output)"
        }
        if (!(Test-Path -LiteralPath (Join-Path $dupRoot 'target/packaging/windows/Pin-Glide-Setup-x64.exe') -PathType Leaf)) {
            throw 'Expected signed build with duplicate PATH executables to produce installer artifact.'
        }

        # 3. Missing signtool.exe, makensis.exe, or node still fails closed with CommandNotFoundException before cargo.
        $nodeOnlyBin = Join-Path $dupRoot 'node-only-bin'
        $nsisOnlyBin = Join-Path $dupRoot 'nsis-only-bin'
        New-Item -ItemType Directory -Force $nodeOnlyBin, $nsisOnlyBin | Out-Null
        Copy-Item -LiteralPath $shimExe -Destination (Join-Path $nodeOnlyBin 'node.exe')
        Copy-Item -LiteralPath $shimExe -Destination (Join-Path $nsisOnlyBin 'makensis.exe')

        $env:PATH = "$nodeOnlyBin;$nsisOnlyBin;$baseSystemPath"
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        $res = Invoke-DupBuild "& '$dupScript'"
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('signtool.exe') -or !$res.Output.Contains('CommandNotFoundException')) {
            throw "Expected missing signtool.exe to fail closed: $($res.Output)"
        }
        if (Test-Path -LiteralPath $traceFile) {
            throw 'Missing signtool.exe should fail before invoking node or cargo.'
        }

        $env:PINGLIDE_SIGNING_THUMBPRINT = ''
        $env:PINGLIDE_TIMESTAMP_URL = ''

        $env:PATH = "$nodeOnlyBin;$baseSystemPath"
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        $res = Invoke-DupBuild "& '$dupScript' -Unsigned"
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains('makensis.exe') -or !$res.Output.Contains('CommandNotFoundException')) {
            throw "Expected missing makensis.exe to fail closed: $($res.Output)"
        }
        if (Test-Path -LiteralPath $traceFile) {
            throw 'Missing makensis.exe should fail before invoking node or cargo.'
        }

        $env:PATH = "$nsisOnlyBin;$baseSystemPath"
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        $res = Invoke-DupBuild "& '$dupScript' -Unsigned"
        if ($res.ExitCode -eq 0 -or !$res.Output.Contains("'node'") -or !$res.Output.Contains('CommandNotFoundException')) {
            throw "Expected missing node to fail closed: $($res.Output)"
        }
        if (Test-Path -LiteralPath $traceFile) {
            throw 'Missing node should fail before invoking cargo.'
        }
    } finally {
        foreach ($name in $savedEnv.Keys) {
            [Environment]::SetEnvironmentVariable($name, $savedEnv[$name])
        }
        Remove-Item -LiteralPath $dupRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# Verify PE DLL import validator accepts static-CRT Windows imports and rejects dynamic CRT, OpenSSL, Core, and delay-load DLLs
& {
    function Write-SyntheticPe([string] $Path, [string[]] $Imports, [string[]] $DelayImports = @()) {
        $bytes = New-Object byte[] 0x600
        $w16 = { param($off, [uint16]$val) [Array]::Copy([BitConverter]::GetBytes($val), 0, $bytes, $off, 2) }
        $w32 = { param($off, [uint32]$val) [Array]::Copy([BitConverter]::GetBytes($val), 0, $bytes, $off, 4) }
        $w64 = { param($off, [uint64]$val) [Array]::Copy([BitConverter]::GetBytes($val), 0, $bytes, $off, 8) }

        # DOS header -> PE header at 0x80
        & $w16 0 0x5A4D
        & $w32 0x3C 0x80
        # PE signature + COFF header (1 section, 240-byte PE32+ optional header)
        & $w32 0x80 0x00004550
        & $w16 0x86 1
        & $w16 0x94 0xF0
        # Optional header at 0x98 (PE32+ magic 0x20B, ImageBase 0x140000000, 16 data directories)
        & $w16 0x98 0x20B
        & $w64 0xB0 0x140000000
        & $w32 0x104 16
        # Section header at 0x188: VirtualSize=0x400, VirtualAddress=0x1000, RawSize=0x400, RawPtr=0x200
        & $w32 0x190 0x400
        & $w32 0x194 0x1000
        & $w32 0x198 0x400
        & $w32 0x19C 0x200

        $cursor = 0x200
        $rvaOf = { param($fileOff) [uint32](0x1000 + ($fileOff - 0x200)) }
        $writeStr = {
            param([string]$text)
            $strOff = $cursor
            $ascii = [Text.Encoding]::ASCII.GetBytes($text)
            [Array]::Copy($ascii, 0, $bytes, $cursor, $ascii.Length)
            $cursor += $ascii.Length + 1
            return (& $rvaOf $strOff)
        }

        if ($Imports.Count -gt 0) {
            $impOff = $cursor
            $cursor += ($Imports.Count + 1) * 20
            & $w32 (0x108 + 8 * 1) (& $rvaOf $impOff)
            & $w32 (0x108 + 8 * 1 + 4) (($Imports.Count + 1) * 20)
            for ($i = 0; $i -lt $Imports.Count; $i++) {
                $nameRva = . $writeStr $Imports[$i]
                & $w32 ($impOff + $i * 20 + 12) $nameRva
            }
        }
        if ($DelayImports.Count -gt 0) {
            $delayOff = $cursor
            $cursor += ($DelayImports.Count + 1) * 32
            & $w32 (0x108 + 8 * 13) (& $rvaOf $delayOff)
            & $w32 (0x108 + 8 * 13 + 4) (($DelayImports.Count + 1) * 32)
            for ($i = 0; $i -lt $DelayImports.Count; $i++) {
                $nameRva = . $writeStr $DelayImports[$i]
                & $w32 ($delayOff + $i * 32) 1
                & $w32 ($delayOff + $i * 32 + 4) $nameRva
            }
        }
        [IO.File]::WriteAllBytes($Path, $bytes)
    }

    $peDir = Join-Path $target "pe-imports-$([guid]::NewGuid().ToString('N'))"
    try {
        New-Item -ItemType Directory -Force $peDir | Out-Null
        $pePath = Join-Path $peDir 'sample.exe'
        Write-SyntheticPe $pePath @('KERNEL32.dll', 'user32.dll', 'crypt32.dll', 'api-ms-win-core-synch-l1-2-0.dll')
        Assert-ReceiverImports $pePath

        foreach ($case in @(
            @{ Imports = @('kernel32.dll', 'VCRUNTIME140.dll'); Delay = @(); Error = 'dynamic MSVC/UCRT' }
            @{ Imports = @('kernel32.dll', 'api-ms-win-crt-runtime-l1-1-0.dll'); Delay = @(); Error = 'dynamic MSVC/UCRT' }
            @{ Imports = @('kernel32.dll', 'libcrypto-3-x64.dll'); Delay = @(); Error = 'OpenSSL' }
            @{ Imports = @('kernel32.dll', 'libssl-3-x64.dll'); Delay = @(); Error = 'OpenSSL' }
            @{ Imports = @('kernel32.dll', 'receiver_core.dll'); Delay = @(); Error = 'Core/app' }
            @{ Imports = @('kernel32.dll', 'extra-runtime.dll'); Delay = @(); Error = 'unexpected runtime DLL' }
            @{ Imports = @('kernel32.dll'); Delay = @('vcruntime140_1.dll'); Error = 'dynamic MSVC/UCRT' }
            @{ Imports = @(); Delay = @(); Error = 'import table is empty' }
        )) {
            Write-SyntheticPe $pePath $case.Imports $case.Delay
            Assert-Rejected { Assert-ReceiverImports $pePath } $case.Error
        }
    } finally {
        Remove-Item -LiteralPath $peDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Output 'Passed: production release authorization, exact checkout, signing policy, Core --check guardrail, PE DLL import checks, and fail-closed packaging.'

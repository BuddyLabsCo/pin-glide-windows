$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'production-policy.ps1')
. (Join-Path $PSScriptRoot 'package-info.ps1')

function Assert-Rejected([scriptblock] $action, [string] $message) {
    try {
        & $action | Out-Null
    } catch {
        if (!$_.Exception.Message.Contains($message)) { throw }
        return
    }
    throw "Expected rejection: $message"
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

Write-Output 'Passed: production release authorization, exact checkout, signing policy, and fail-closed packaging.'

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'production-policy.ps1')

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
    if ($args[1] -ceq "repos/$repository/pulls/50") { return $json }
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
$workflowOutput = Join-Path $target "release-$([guid]::NewGuid()).output"
$head = & git -C $root rev-parse HEAD
if ($LASTEXITCODE -ne 0) { throw 'Git checkout is unavailable.' }
$pull.merge_commit_sha = $head
$previous = @{}
$environment = @{
    GITHUB_EVENT_NAME = 'push'
    GITHUB_REF = 'refs/heads/main'
    AUTHORIZED_COMMIT = $head
    RELEASE_SOURCE = '.'
    RELEASE_PR = '50'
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
    $env:GITHUB_EVENT_NAME = 'workflow_dispatch'
    Assert-Rejected { & $eligibility } 'Expected a merged Release PR'
    $pull.merged_at = '2026-12-26T15:35:38Z'
    Assert-Eligibility "eligible=true`ncommit=$head"
    $env:RELEASE_PR = '50/commits'
    Assert-Rejected { & $eligibility } 'Expected a Release PR number'
    $env:GITHUB_REF = 'refs/heads/other'
    Assert-Rejected { & $eligibility } 'Expected the workflow commit on main'
    Assert-Rejected { Get-AuthorizedReleaseCommit $head } 'Unauthorized release event'
    $env:GITHUB_REF = 'refs/heads/main'
    $env:GITHUB_EVENT_NAME = 'push'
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

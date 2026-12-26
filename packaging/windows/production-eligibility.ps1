$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'production-policy.ps1')

if ($env:GITHUB_EVENT_NAME -cne 'push' -or $env:GITHUB_REF -cne 'refs/heads/main') {
    throw 'Unauthorized release event.'
}
$commit = & git -C (Join-Path $PSScriptRoot '../..') rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or $commit -cne $env:GITHUB_SHA) {
    throw 'Expected the workflow commit on main.'
}

$repository = $env:GITHUB_REPOSITORY
$pages = & gh api "repos/$repository/commits/$commit/pulls" --paginate --slurp | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'Cannot look up pull requests for the push.' }
$release = $pages | ForEach-Object { $_ } | Where-Object {
    $_.merge_commit_sha -ceq $commit -and (Test-ReleasePullRequest $_ $repository)
}
if (!$release) {
    [IO.File]::AppendAllText($env:GITHUB_OUTPUT, "eligible=false`n")
    return
}
[IO.File]::AppendAllText($env:GITHUB_OUTPUT, "eligible=true`ncommit=$commit`n")

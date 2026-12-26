$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'production-policy.ps1')

$root = Join-Path $PSScriptRoot '../..'
$checkout = & git -C $root rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or $checkout -cne $env:GITHUB_SHA -or $env:GITHUB_REF -cne 'refs/heads/main') {
    throw 'Expected the workflow commit on main.'
}

$repository = $env:GITHUB_REPOSITORY
if ($env:GITHUB_EVENT_NAME -ceq 'push') {
    $commit = $checkout
    $pages = & gh api "repos/$repository/commits/$commit/pulls" --paginate --slurp | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot look up pull requests for the push.' }
    $release = $pages | ForEach-Object { $_ } | Where-Object {
        $_.merge_commit_sha -ceq $commit -and (Test-ReleasePullRequest $_ $repository)
    }
    if (!$release) {
        [IO.File]::AppendAllText($env:GITHUB_OUTPUT, "eligible=false`n")
        return
    }
} elseif ($env:GITHUB_EVENT_NAME -ceq 'workflow_dispatch') {
    if ($env:RELEASE_PR -cnotmatch '\A[1-9][0-9]*\z') { throw 'Expected a Release PR number.' }
    $release = & gh api "repos/$repository/pulls/$env:RELEASE_PR" | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or !(Test-ReleasePullRequest $release $repository)) {
        throw 'Expected a merged Release PR.'
    }
    $commit = $release.merge_commit_sha
    if ($commit -cnotmatch '\A[0-9a-f]{40}\z') { throw 'Invalid merge SHA.' }
    & git -C $root merge-base --is-ancestor $commit $checkout
    if ($LASTEXITCODE -ne 0) { throw 'Release commit is outside the history of main.' }
} else {
    throw 'Unauthorized release event.'
}
[IO.File]::AppendAllText($env:GITHUB_OUTPUT, "eligible=true`ncommit=$commit`n")

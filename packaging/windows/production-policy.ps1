function Test-ReleasePullRequest($pr, [string] $repository) {
    return ($pr.merged_at -and
        $pr.head.ref -ceq 'auto-release' -and $pr.base.ref -ceq 'main' -and
        $repository -and $pr.head.repo.full_name -ceq $repository -and
        $pr.base.repo.full_name -ceq $repository)
}

function Get-AuthorizedReleaseCommit([string] $checkout) {
    if ($env:GITHUB_REF -cne 'refs/heads/main' -or
        $env:GITHUB_EVENT_NAME -cnotin @('push', 'workflow_dispatch')) {
        throw 'Unauthorized release event.'
    }
    $commit = $env:AUTHORIZED_COMMIT
    if ($commit -cnotmatch '\A[0-9a-f]{40}\z' -or $commit -cne $checkout -or
        ($env:GITHUB_EVENT_NAME -ceq 'push' -and $commit -cne $env:GITHUB_SHA)) {
        throw 'Merge SHA mismatch: expected the authorized release checkout.'
    }
    return $commit
}

function Get-ProductionSigningMode([string] $thumbprint, [string] $timestamp) {
    if (!$thumbprint -and !$timestamp) { return 'unsigned' }
    if (!$thumbprint -or !$timestamp) {
        throw 'Both production signing variables must be configured together.'
    }
    $uri = $null
    if ($thumbprint -notmatch '\A[0-9a-f]{40}\z' -or
        $timestamp -notmatch '\Ahttps?://[a-z0-9.-]+(?::[0-9]+)?(?:/[a-z0-9._/-]*)?\z' -or
        ![Uri]::TryCreate($timestamp, [UriKind]::Absolute, [ref] $uri) -or !$uri.Host) {
        throw 'Invalid signing configuration: check the certificate thumbprint and timestamp URL.'
    }
    return 'signed'
}

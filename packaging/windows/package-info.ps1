function Get-WindowsInstallerPath([string] $root, [switch] $Unsigned) {
    $name = if ($Unsigned) { 'Pin-Glide-Setup-x64-unsigned.exe' } else { 'Pin-Glide-Setup-x64.exe' }
    Join-Path $root "target/packaging/windows/$name"
}

function Get-WindowsProductVersion([string] $root) {
    $manifest = Join-Path $root 'crates/windows-app/Cargo.toml'
    if (!(Test-Path -LiteralPath $manifest -PathType Leaf)) {
        throw "Missing windows-app manifest: $manifest"
    }
    $text = [IO.File]::ReadAllText($manifest)
    $sections = [regex]::Split($text, '(?m)(?=^\[)')
    $packageSections = @($sections | Where-Object {
        $_.StartsWith("[package]`n", [StringComparison]::Ordinal) -or
        $_.StartsWith("[package]`r`n", [StringComparison]::Ordinal)
    })
    $matching = @($packageSections | Where-Object {
        [regex]::Matches($_, '(?m)^name\s*=').Count -eq 1 -and
        [regex]::Matches($_, '(?m)^name = "windows-app"\r?$').Count -eq 1
    })
    if ($packageSections.Count -ne 1 -or $matching.Count -ne 1) {
        throw 'Expected one windows-app [package] section in crates/windows-app/Cargo.toml.'
    }
    $section = $matching[0]
    $versionKeys = [regex]::Matches($section, '(?m)^version(?:\s*=|\s*\.)')
    $versionMatches = [regex]::Matches($section, '(?m)^version = "([^"\r\n]+)"\r?$')
    if ($versionKeys.Count -ne 1 -or $versionMatches.Count -ne 1) {
        throw 'Expected one version entry in the windows-app [package] section.'
    }
    $version = $versionMatches[0].Groups[1].Value
    if ($version -cnotmatch '\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z') {
        throw "Expected a stable Cargo version in crates/windows-app/Cargo.toml, found '$version'."
    }
    foreach ($part in $Matches[1], $Matches[2], $Matches[3]) {
        if ($part.Length -gt 5 -or [int]$part -gt 65535) {
            throw "Version $version must fit the Windows version resource (0-65535 per component)."
        }
    }
    return $version
}

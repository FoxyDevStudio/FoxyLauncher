$ErrorActionPreference = 'Stop'
$api = 'https://api.github.com/repos/FoxyDevStudio/FoxyLauncher/releases'
$public = 'https://github.com/FoxyDevStudio/FoxyLauncher/releases'
$stable = '^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$'
$headers = @{ Accept = 'application/vnd.github+json' }
if ($env:GH_TOKEN) { $headers.Authorization = "Bearer $env:GH_TOKEN" }

function Get-Installer($release) {
    $version = $release.tag_name.Substring(1)
    $name = "FoxyLauncher_$($version)_x64-setup.exe"
    $url = "$public/download/v$version/$name"
    $assets = @($release.assets | Where-Object name -CEQ $name)
    if ($assets.Count -ne 1 -or $assets[0].state -ne 'uploaded' -or
        $assets[0].browser_download_url -cne $url -or $assets[0].size -lt 1 -or $assets[0].size -gt 128MB -or
        $assets[0].digest -cnotmatch '^sha256:[a-f0-9]{64}$') {
        throw "Missing or invalid official installer for v$version"
    }
    return $assets[0]
}

# The launcher always checks releases/latest. Allow time for GitHub's public URLs to switch.
if ($env:EXPECTED_TAG -and $env:EXPECTED_TAG -cnotmatch $stable) { throw 'Expected a stable vX.Y.Z tag' }
for ($attempt = 1; ; $attempt++) {
    try {
        $latest = Invoke-RestMethod "$api/latest" -Headers $headers -TimeoutSec 15
        if ($latest.draft -or $latest.prerelease -or $latest.tag_name -cnotmatch $stable -or
            ($env:EXPECTED_TAG -and $latest.tag_name -cne $env:EXPECTED_TAG)) {
            throw "Expected $env:EXPECTED_TAG, latest is $($latest.tag_name)"
        }
        $target = $latest.tag_name.Substring(1)
        $installer = Get-Installer $latest
        $manifest = Invoke-RestMethod "$public/latest/download/latest-v2.json" -TimeoutSec 15
        $platform = $manifest.platforms.'windows-x86_64'
        if ($manifest.version -cne $target -or $platform.url -cne $installer.browser_download_url -or
            !$platform.signature -or $platform.size -ne $installer.size -or
            "sha256:$($platform.sha256)" -cne $installer.digest) {
            throw "Public update manifest does not match v$target"
        }
        break
    } catch {
        if ($attempt -ge 8) { throw }
        Write-Host "Waiting for the public release (attempt $attempt)"
        Start-Sleep -Seconds 10
    }
}

# Ignore drafts, prereleases and tags that never produced a release. Compare versions numerically.
$previous = $null
$page = 1
do {
    $items = Invoke-RestMethod "$($api)?per_page=100&page=$page" -Headers $headers -TimeoutSec 20
    foreach ($item in $items) {
        if ($item.draft -or $item.prerelease -or $item.tag_name -cnotmatch $stable) { continue }
        $version = [version]$item.tag_name.Substring(1)
        if ($version -lt [version]$target -and (!$previous -or $version -gt [version]$previous.tag_name.Substring(1))) {
            $previous = $item
        }
    }
    $page++
} while ($items.Count -eq 100)
if (!$previous) { throw "No earlier stable release for v$target" }
$old = Get-Installer $previous
Write-Host "Testing $($previous.tag_name) -> v$target"
@(
    "previous=$($previous.tag_name.Substring(1))"
    "previous_sha256=$($old.digest.Substring(7))"
    "target=$target"
    "target_sha256=$($installer.digest.Substring(7))"
) | Add-Content -LiteralPath $env:GITHUB_OUTPUT -Encoding utf8

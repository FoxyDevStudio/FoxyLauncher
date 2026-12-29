param(
    [Parameter(Mandatory, Position = 0)][string]$Path
)
$ErrorActionPreference = 'Stop'
$version = (Get-Content "$PSScriptRoot/../package.json" -Raw | ConvertFrom-Json).version
$file = Get-Item -LiteralPath $Path
if ($file.VersionInfo.ProductName -cne 'FoxyLauncher' -or
    $file.VersionInfo.ProductVersion -cne $version -or
    $file.VersionInfo.FileVersion -cne $version) {
    throw "Wrong product or version for $Path"
}
Write-Host "Verified $($file.Name) $version"

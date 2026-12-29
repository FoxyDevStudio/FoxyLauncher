$ErrorActionPreference = 'Stop'
$wf = Get-Content (Join-Path $PSScriptRoot '../.github/workflows/windows-release.yml') -Raw
$sign = ($wf -split '(?m)^  sign_update:')[1] -split '(?m)^  verify:' | Select-Object -First 1
if (!$sign -or $sign -match 'actions/checkout|npm |cargo test|node_modules' -or $sign -notmatch 'environment: updater-signing') { throw 'Signer isolation' }
if (($wf -split 'secrets.TAURI_SIGNING_PRIVATE_KEY').Length -ne 2 -or $sign -notmatch 'secrets.TAURI_SIGNING_PRIVATE_KEY') {throw 'Secret scope'}
if ($wf -notmatch 'attest-build-provenance@' -or $wf -notmatch 'Draft mismatch' -or $wf -notmatch 'Incomplete or unexpected') { throw 'Incomplete release validation' }
if ($wf -match 'signpath|Get-AuthenticodeSignature' -or $wf -notmatch 'verify_release_package') { throw 'Unexpected Windows signing policy' }
if ($sign -notmatch 'needs\.bundle\.outputs\.digest' -or $sign -notmatch 'Get-FileHash.*-Algorithm SHA256' -or $wf -notmatch 'SHA256SUMS\.txt') { throw 'Missing installer integrity check' }
$auto = Get-Content (Join-Path $PSScriptRoot '../.github/workflows/auto-update.yml') -Raw
if ($wf -notmatch 'needs: publish' -or $wf -notmatch 'uses: \./\.github/workflows/auto-update\.yml' -or
    $auto -notmatch 'types: \[published\]' -or $auto -notmatch 'workflow_call:' -or
    $auto -match 'secrets\.|: write') { throw 'Unexpected post-release test configuration' }
foreach ($line in ($wf + [char]10 + $auto).Split([char]10)) {
  # This local workflow runs from the same commit as its caller.
  if ($line.Trim() -ceq 'uses: ./.github/workflows/auto-update.yml') { continue }
  if ($line -match 'uses:' -and $line.Trim() -notmatch '@[0-9a-f]{40}$') { throw 'Action is not pinned' }
}
$tokens=$null
$errors=$null
[void][Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'sign-update.ps1'), [ref]$tokens, [ref]$errors)
if ($errors) {throw 'Signing script syntax'}
Write-Output 'OK release policy and signer syntax (static)'

param(
    [switch]$Check,
    [switch]$Sync,
    [string]$RepoUrl = "https://github.com/dlrmsah0603-rgb/rhwp-for-hanwordcraft"
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$revFile = Join-Path $repoRoot "rhwp-original.rev"
$targetDir = Join-Path $repoRoot "rhwp_original"
$sparsePaths = @("src", "crates", "vendor", "assets", "ttfs", "saved", "tools", "bindings")

if (-not (Test-Path $revFile)) {
    Write-Error "Missing revision pin file: $revFile"
    exit 1
}

$expected = (Get-Content -Raw $revFile).Trim().ToLowerInvariant()
if ($expected -notmatch '^[0-9a-f]{40}$') {
    Write-Error "Invalid commit SHA in ${revFile}: '$expected'"
    exit 1
}

function Invoke-Git {
    param([string[]]$ArgsList)
    & git @ArgsList
    if ($LASTEXITCODE -ne 0) {
        throw "git $($ArgsList -join ' ') failed with exit code $LASTEXITCODE"
    }
}

function Test-RequiredPaths {
    param([string]$Root)
    $missing = @()
    if (-not (Test-Path (Join-Path $Root "Cargo.toml"))) {
        $missing += "Cargo.toml"
    }
    foreach ($p in $sparsePaths) {
        if (-not (Test-Path (Join-Path $Root $p))) {
            $missing += $p
        }
    }
    return $missing
}

function Get-CurrentHead {
    param([string]$Root)
    $out = & git -C $Root rev-parse HEAD 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $out) {
        return $null
    }
    return $out.Trim().ToLowerInvariant()
}

if ($Check) {
    $gitDir = Join-Path $targetDir ".git"
    if (-not (Test-Path $gitDir)) {
        Write-Host "FAIL: rhwp_original is not a git checkout at $targetDir"
        Write-Host "Run: .\scripts\setup-rhwp.ps1"
        exit 1
    }
    $actual = Get-CurrentHead $targetDir
    if (-not $actual) {
        Write-Host "FAIL: could not read HEAD commit of $targetDir"
        exit 1
    }
    if ($actual -ne $expected) {
        Write-Host "FAIL: rhwp_original HEAD mismatch"
        Write-Host "  expected: $expected"
        Write-Host "  actual:   $actual"
        Write-Host "Run: .\scripts\setup-rhwp.ps1 -Sync"
        exit 1
    }
    $missing = Test-RequiredPaths $targetDir
    if ($missing.Count -gt 0) {
        Write-Host "FAIL: rhwp_original is missing required paths: $($missing -join ', ')"
        Write-Host "Run: .\scripts\setup-rhwp.ps1 -Sync"
        exit 1
    }
    Write-Host "PASS: rhwp_original matches pinned commit $expected"
    exit 0
}

$exists = Test-Path $targetDir
$gitExists = Test-Path (Join-Path $targetDir ".git")

if ($exists -and -not $gitExists) {
    $items = Get-ChildItem -Force $targetDir -ErrorAction SilentlyContinue
    if ($items -and $items.Count -gt 0) {
        Write-Error "rhwp_original exists and is non-empty without a .git directory; refusing to overwrite: $targetDir"
        exit 1
    }
    Remove-Item -Recurse -Force $targetDir
    $exists = $false
}

if (-not $exists) {
    Write-Host "Cloning pinned rhwp_original ($expected) from $RepoUrl ..."
    $cloneArgs = @("clone", "--filter=blob:none", "--no-checkout", "--sparse", $RepoUrl, $targetDir)
    Invoke-Git $cloneArgs
    $sparseArgs = @("-C", $targetDir, "sparse-checkout", "set", "--cone") + $sparsePaths
    Invoke-Git $sparseArgs
    Invoke-Git @("-C", $targetDir, "fetch", "--depth=1", "origin", $expected)
    Invoke-Git @("-C", $targetDir, "checkout", "--detach", $expected)
} else {
    $actual = Get-CurrentHead $targetDir
    $missing = Test-RequiredPaths $targetDir
    if ($actual -eq $expected -and $missing.Count -eq 0) {
        Write-Host "OK: rhwp_original already at pinned commit $expected"
        exit 0
    }
    if (-not $Sync) {
        Write-Host "FAIL: rhwp_original differs from pinned commit $expected (actual: $actual)"
        if ($missing.Count -gt 0) {
            Write-Host "  missing paths: $($missing -join ', ')"
        }
        Write-Host "Run with -Sync to fetch and check out the pinned commit."
        exit 1
    }
    $dirty = & git -C $targetDir status --porcelain
    if ($LASTEXITCODE -ne 0) {
        Write-Error "Failed to check git status of $targetDir"
        exit 1
    }
    if ($dirty) {
        Write-Error "rhwp_original has uncommitted changes; refusing to overwrite. Commit or stash them first."
        exit 1
    }
    $sparseArgs = @("-C", $targetDir, "sparse-checkout", "set", "--cone") + $sparsePaths
    Invoke-Git $sparseArgs
    Invoke-Git @("-C", $targetDir, "fetch", "--depth=1", "origin", $expected)
    Invoke-Git @("-C", $targetDir, "checkout", "--detach", $expected)
}

$finalHead = Get-CurrentHead $targetDir
$finalMissing = Test-RequiredPaths $targetDir
if ($finalHead -ne $expected -or $finalMissing.Count -gt 0) {
    Write-Error "Verification failed after setup. HEAD=$finalHead expected=$expected missing=$($finalMissing -join ', ')"
    exit 1
}

Write-Host "OK: rhwp_original synced to pinned commit $expected"
exit 0

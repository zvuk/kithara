$ErrorActionPreference = 'Stop'
$cacheRoot = 'C:\kithara-ci\cache'
$bin = 'C:\kithara-ci\bin'
New-Item -ItemType Directory -Force -Path $bin, "$cacheRoot\kache" | Out-Null
$archive = "$cacheRoot\kache.zip"
$extract = "$cacheRoot\kache-extract"
Get-Verified -Url $settings.kache_url -Sha256 $settings.kache_sha256 -Path $archive
if (Test-Path -LiteralPath $extract) {
    Remove-Item -LiteralPath $extract -Recurse -Force
}
Expand-Archive -LiteralPath $archive -DestinationPath $extract
$binaries = @('kache.exe', 'kache-engine.exe', 'kache-cl.exe', 'kache-clang-cl.exe')
foreach ($binary in $binaries) {
    Copy-Item -LiteralPath "$extract\$binary" -Destination "$bin\$binary" -Force
}
Remove-Item -LiteralPath $extract -Recurse -Force
Remove-Item -LiteralPath $archive -Force
foreach ($binary in $binaries) {
    if (-not (Test-Path -LiteralPath "$bin\$binary" -PathType Leaf)) {
        throw "compiler-cache binary missing: $binary"
    }
}
& "$bin\kache.exe" --version
if ($LASTEXITCODE -ne 0) { throw 'could not verify the compiler-cache binary pair' }
Copy-Item 'E:\kache-host.toml' "$cacheRoot\kache\host.toml" -Force
$cacheEnvironment = @{}
foreach ($line in Get-Content 'E:\cache.env') {
    if (-not $line) { continue }
    $key, $value = $line -split '=', 2
    if ($key -notmatch '^(AWS_ACCESS_KEY_ID|AWS_SECRET_ACCESS_KEY|AWS_EC2_METADATA_DISABLED|SCCACHE_BUCKET|SCCACHE_ENDPOINT|SCCACHE_REGION|SCCACHE_S3_USE_SSL|SCCACHE_S3_KEY_PREFIX)$' -or -not $value) {
        throw 'invalid scoped cache environment'
    }
    $cacheEnvironment[$key] = $value
}
$cacheEnvironment['KACHE_HOST_CONFIG'] = "$cacheRoot\kache\host.toml"
$cacheEnvironment['KITHARA_CI_COMPILER_CACHE_ROOT'] = $cacheRoot
$cacheEnvironment['RUSTC_WRAPPER'] = 'kache'
$cacheEnvironment['CMAKE_C_COMPILER_LAUNCHER'] = 'kache'
$cacheEnvironment['CMAKE_CXX_COMPILER_LAUNCHER'] = 'kache'
$cacheEnvironment['CARGO_INCREMENTAL'] = '0'
foreach ($entry in $cacheEnvironment.GetEnumerator()) {
    [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Machine')
    [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
}
$env:PATH = "$bin;$env:PATH"
[Environment]::SetEnvironmentVariable('PATH', "$bin;" + [Environment]::GetEnvironmentVariable('PATH', 'Machine'), 'Machine')
$stats = & "$bin\kache.exe" stats --json | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or -not $stats.daemon_connected -or $stats.daemon_remote_readonly -ne $false -or $stats.remote -notlike 's3://*') {
    throw 'Windows provisioning requires a connected writable RustFS cache'
}

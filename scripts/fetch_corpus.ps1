param(
    [string]$OutDir = (Join-Path $PSScriptRoot '..\out\corpus')
)
$ErrorActionPreference = 'Stop'
$manifestPath = Join-Path $PSScriptRoot 'corpus_manifest.json'
$items = Get-Content $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$ok = 0; $skip = 0
foreach ($it in $items) {
    $dst = Join-Path $OutDir $it.file
    if ((Test-Path $dst) -and ((Get-FileHash $dst -Algorithm SHA256).Hash.ToLower() -eq $it.sha256)) {
        $skip++
        continue
    }
    Write-Host "Fetching $($it.file) ($($it.license))..."
    curl.exe -4 -fL --retry 2 --connect-timeout 15 --max-time 60 -sS -o $dst $it.url
    if ($LASTEXITCODE -ne 0) { throw "Failed to download $($it.url)" }
    $actual = (Get-FileHash $dst -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $it.sha256) {
        Remove-Item -Force $dst
        throw "SHA-256 mismatch for $($it.file): expected $($it.sha256), got $actual"
    }
    $ok++
}
Write-Host "Corpus ready in ${OutDir}: downloaded=$ok, verified_cached=$skip, total=$($items.Count)"

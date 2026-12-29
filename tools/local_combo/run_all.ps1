# Re-run the full local OCR + local audio co-residency evidence set.
# Paths come from environment variables (see README): HR_LOCAL_AUDIO_CACHE and
# HR_AUDIO_CUDA_LIBS_DIR; optional HR_LOCAL_OCR_MODEL_DIR, HR_OCR_PYTHON, HR_AUDIO_PYTHON.
param(
    [int]$AltRounds = 20,
    [int]$ConcRounds = 30,
    [int]$Warmup = 1,
    [string]$Tag = '2026-12-29',
    [switch]$SkipUpstreamProbe
)
$ErrorActionPreference = 'Stop'
if (-not $env:HR_LOCAL_AUDIO_CACHE) { throw 'Set HR_LOCAL_AUDIO_CACHE to the external audio cache root.' }
if (-not $env:HR_AUDIO_CUDA_LIBS_DIR) { throw 'Set HR_AUDIO_CUDA_LIBS_DIR to the CUDA 12 cuBLAS/cuDNN DLL directory.' }
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Push-Location $repo
try {
    python tools/local_combo/combo_bench.py residency --alt-rounds $AltRounds --conc-rounds $ConcRounds --warmup $Warmup --tag $Tag
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    if (-not $SkipUpstreamProbe) {
        python tools/local_combo/upstream_serve_jsonl_probe.py --tag $Tag
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    python tools/local_combo/combo_bench.py refusals --tag $Tag
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    python tools/local_combo/token_estimate.py --tag $Tag
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}

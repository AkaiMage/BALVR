# Averages BALVR per-frame pipeline latency from the local dashboard.
# Dashboard and SteamVR must already be streaming, and the headset must stay on.
#   .\scripts\bench-latency.ps1
#   .\scripts\bench-latency.ps1 --seconds 20 --warmup 3
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Rest
)

$ErrorActionPreference = "Stop"
$python = (Get-Command python -ErrorAction SilentlyContinue).Source
if (-not $python) {
    $python = (Get-Command py -ErrorAction SilentlyContinue).Source
}
if (-not $python) {
    throw "Python was not found on PATH."
}

& $python (Join-Path $PSScriptRoot "bench_latency.py") @Rest
exit $LASTEXITCODE

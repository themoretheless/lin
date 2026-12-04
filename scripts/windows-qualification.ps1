# Windows qualification for the backlog items that need a Windows machine:
#   LIN-1279  mapped segment files replaced under a live reader (cold tier)
#   LIN-1155  DX12 GPU backend matches the CPU
#   LIN-1154  Vulkan GPU backend matches the CPU (needs a Vulkan driver)
# Run from the repository root:  powershell -ExecutionPolicy Bypass -File scripts\windows-qualification.ps1
# Send back the whole output, including the "== summary ==" block.

$ErrorActionPreference = "Continue"
$results = [ordered]@{}
$script:failed = $false

function Run-Step($name, [string[]]$cargoArgs) {
    Write-Host "`n== $name ==" -ForegroundColor Cyan
    & cargo @cargoArgs 2>&1 | Tee-Object -Variable out | Out-Host
    if ($LASTEXITCODE -eq 0) {
        $results[$name] = "PASS"
    } else {
        $results[$name] = "FAIL (exit $LASTEXITCODE)"
        $script:failed = $true
    }
}

Write-Host "rustc: $(rustc --version)"
Write-Host "os:    $([System.Environment]::OSVersion.VersionString)"
Get-CimInstance Win32_VideoController | ForEach-Object { Write-Host "gpu:   $($_.Name) driver $($_.DriverVersion)" }

Run-Step "LIN-1279 cold reader over replaced mmap segments" @("test", "--release", "--test", "cold_reader_qualification", "--test", "cli_path_qualification", "--test", "remote_network_failure_qualification")

# Every GPU backend the machine offers; set LIN_REQUIRE_GPU_BACKENDS to fail instead of skip.
$env:LIN_REQUIRE_GPU_BACKENDS = "dx12"
Run-Step "LIN-1155/LIN-1154 GPU backends (DX12 required, Vulkan if present)" @("test", "--release", "--features", "gpu", "--test", "gpu_backend_qualification", "--", "--ignored", "--nocapture")
Remove-Item Env:LIN_REQUIRE_GPU_BACKENDS

Run-Step "GPU parity suite (default backend)" @("test", "--release", "--features", "gpu", "--test", "gpu_parity_qualification", "--", "--ignored")

Write-Host "`n== summary ==" -ForegroundColor Cyan
$results.GetEnumerator() | ForEach-Object { Write-Host ("{0,-70} {1}" -f $_.Key, $_.Value) }
Write-Host "Lines starting with 'vulkan:' / 'dx12:' above name the adapter each backend used, or why it was skipped."
if ($script:failed) {
    exit 1
}

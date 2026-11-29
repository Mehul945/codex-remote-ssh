$ErrorActionPreference = 'Stop'
$plugin = Join-Path $PSScriptRoot 'plugins/remote-ssh'
Get-Command cargo -ErrorAction Stop | Out-Null
Get-Command ssh -ErrorAction Stop | Out-Null
Get-Command sftp -ErrorAction Stop | Out-Null
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot '.build' }
& cargo build --release --manifest-path (Join-Path $plugin 'Cargo.toml') --target-dir $target
if ($LASTEXITCODE -ne 0) { throw "Cargo build failed with exit code $LASTEXITCODE." }
$bin = Join-Path $plugin 'bin'
New-Item -ItemType Directory -Path $bin -Force | Out-Null
Copy-Item -LiteralPath (Join-Path $target 'release/remote-ssh.exe') -Destination $bin -Force
Write-Host "Built $bin\remote-ssh.exe"

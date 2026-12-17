# Spike S4: working-copy clones on Windows (Dev Drive / ReFS block cloning, NTFS copy). NEEDS A REAL WINDOWS MACHINE.
#
# Run in PowerShell on Windows 11 (Moment 5, KB5034848, or later) with a Dev Drive or ReFS volume:
#   scripts\spike-s4-windows.ps1 -Seed C:\path\to\seed -Scratch D:\scratch-on-dev-drive
# It reads -Seed only, writes only under -Scratch, and removes only what it created there.
param(
  [Parameter(Mandatory = $true)][string]$Seed,
  [Parameter(Mandatory = $true)][string]$Scratch
)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force -Path $Scratch | Out-Null
$run = Join-Path $Scratch "s4-$PID"
New-Item -ItemType Directory -Path $run | Out-Null

$drive = (Get-Item $Scratch).PSDrive.Name + ':'
Write-Output "volume $drive"
fsutil fsinfo volumeinfo $drive | Select-String 'File System Name'
fsutil devdrv query $drive
# Defender: Dev Drive performance mode scans asynchronously; record whether it is on.
try { (Get-MpPreference).PerformanceModeStatus } catch { Write-Output 'Defender preferences unavailable' }

cargo build --release -p loom-vcs-core --example clone_bench
& target\release\examples\clone_bench.exe $Seed (Join-Path $run 'out')

# The clone limit per block reported for Dev Drive (8,176) is unverified: clone one file repeatedly until it fails.
& target\release\examples\clone_bench.exe limit (Join-Path $run 'limit') 10000

Remove-Item -Recurse -Force $run

param(
  [string]$Exe,
  [string]$Img,
  [string]$Label,
  [int]$Runs = 3
)

function Get-Tree([int]$root) {
  $all = @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, WorkingSetSize)
  $set = @{}
  $set[$root] = $true
  do {
    $added = $false
    foreach ($p in $all) {
      $pp = [int]$p.ParentProcessId; $cp = [int]$p.ProcessId
      if ($set.ContainsKey($pp) -and -not $set.ContainsKey($cp)) { $set[$cp] = $true; $added = $true }
    }
  } while ($added)
  return @($all | Where-Object { $set.ContainsKey([int]$_.ProcessId) })
}

for ($r = 1; $r -le $Runs; $r++) {
  $argList = @()
  if ($Img) { $argList = @("`"$Img`"") }
  $p = Start-Process -FilePath $Exe -ArgumentList $argList -PassThru
  $rootPid = $p.Id
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $winMs = -1
  while ($sw.Elapsed.TotalSeconds -lt 20) {
    foreach ($t in (Get-Tree $rootPid)) {
      try {
        $proc = Get-Process -Id $t.ProcessId -ErrorAction Stop
        if ($proc.MainWindowHandle -ne 0) { $winMs = [math]::Round($sw.Elapsed.TotalMilliseconds); break }
      } catch {}
    }
    if ($winMs -ge 0) { break }
    Start-Sleep -Milliseconds 15
  }
  Start-Sleep -Milliseconds 2500
  $tree = Get-Tree $rootPid
  $sumWs = 0; $sumPv = 0
  foreach ($t in $tree) {
    try {
      $proc = Get-Process -Id $t.ProcessId -ErrorAction Stop
      $sumWs += $proc.WorkingSet64
      $sumPv += $proc.PrivateMemorySize64
    } catch {}
  }
  $nproc = $tree.Count
  foreach ($t in $tree) { try { Stop-Process -Id $t.ProcessId -Force -ErrorAction Stop } catch {} }
  Start-Sleep -Milliseconds 600

  [pscustomobject]@{
    App        = $Label
    Run        = $r
    WindowMs   = $winMs
    Procs      = $nproc
    WS_MB      = [math]::Round($sumWs / 1MB, 1)
    Private_MB = [math]::Round($sumPv / 1MB, 1)
  }
}

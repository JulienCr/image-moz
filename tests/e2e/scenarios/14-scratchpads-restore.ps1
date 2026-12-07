# The Scratchpads tab and folder tabs opened from a scratchpad come back with the session, titled with the
# session name; a scratchpad folder that vanished is dropped, an ordinary tab keeps its usual rule.
param([string]$Fix, [string]$Name)
$sb = New-AppEnv $Name
$temp = Join-Path $sb.Dir 'temp'
$kept = Join-Path $temp 'claude\s\111111111111\scratchpad'
$gone = Join-Path $temp 'claude\s\222222222222\scratchpad'
New-Item -ItemType Directory -Force $kept, (Join-Path $sb.Dir 'claude-home') | Out-Null
$key = { param($p) $p.ToLowerInvariant() }
$cfg = @{
  session = @{ windows = @(@{ tabs = @((Join-Path $Fix 'alpha'), '<scratchpads>', $kept, $gone); active = 2; bounds = (New-Bounds 100 80) }); active_window = 0 }
  target_size = 128.0
  scratchpads = @{ sources = 'windows' }
  scratchpad_tabs = @{ (& $key $kept) = 'Demo session'; (& $key $gone) = 'Vanished session' }
}
[IO.File]::WriteAllText((Join-Path $sb.ConfigDir 'config.json'), ($cfg | ConvertTo-Json -Depth 8), (New-Object Text.UTF8Encoding $false))
$old = @{}
foreach ($kv in @{ TEMP = $temp; TMP = $temp; CLAUDE_CONFIG_DIR = (Join-Path $sb.Dir 'claude-home') }.GetEnumerator()) {
  $old[$kv.Key] = [Environment]::GetEnvironmentVariable($kv.Key)
  [Environment]::SetEnvironmentVariable($kv.Key, $kv.Value)
}
try { $app = Start-App $sb } finally { foreach ($k in $old.Keys) { [Environment]::SetEnvironmentVariable($k, $old[$k]) } }
[void](Wait-AppWindows $app 1 25000)
Start-Sleep -Milliseconds 1500
$hwnd = @(Get-AppWindows $app)[0].Hwnd
Wait-TabNames (Get-WindowByHwnd $app $hwnd) 'alpha,Scratchpads,Demo session'
Save-Shot "$Name-restored"

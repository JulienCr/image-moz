# Ctrl+Shift+S opens the Scratchpads tab once, it names the window, and it is not kept in the saved session.
# The scan reads a fake temp and Claude folder, Windows only, so the real machine's scratchpads stay out of it.
param([string]$Fix, [string]$Name)
$sb = New-AppEnv $Name
$temp = Join-Path $sb.Dir 'temp'
$claudeHome = Join-Path $sb.Dir 'claude-home'
$uuid = '11111111-2222-3333-4444-555555555555'
$pad = Join-Path $temp 'claude\s\111111111111\scratchpad'
$project = Join-Path $claudeHome 'projects\-demo-project'
New-Item -ItemType Directory -Force $pad, $project | Out-Null
Set-Content (Join-Path $pad 'note.txt') 'hello'
$session = @(
  '{"type":"custom-title","customTitle":"Demo session","sessionId":"x"}',
  '{"type":"system","content":"dir: C:\Temp\claude\s\111111111111\scratchpad"}'
) -join "`n"
[IO.File]::WriteAllText((Join-Path $project "$uuid.jsonl"), $session, (New-Object Text.UTF8Encoding $false))

$cfg = @{
  session = @{ windows = @(New-WindowSpec -Fix $Fix -Tabs alpha -Bounds (New-Bounds 100 80)); active_window = 0 }
  target_size = 128.0
  scratchpads = @{ sources = 'windows' }
}
[IO.File]::WriteAllText((Join-Path $sb.ConfigDir 'config.json'), ($cfg | ConvertTo-Json -Depth 8), (New-Object Text.UTF8Encoding $false))
$old = @{}
foreach ($kv in @{ TEMP = $temp; TMP = $temp; CLAUDE_CONFIG_DIR = $claudeHome }.GetEnumerator()) {
  $old[$kv.Key] = [Environment]::GetEnvironmentVariable($kv.Key)
  [Environment]::SetEnvironmentVariable($kv.Key, $kv.Value)
}
try { $app = Start-App $sb } finally { foreach ($k in $old.Keys) { [Environment]::SetEnvironmentVariable($k, $old[$k]) } }
[void](Wait-AppWindows $app 1 25000)
Start-Sleep -Milliseconds 1500
$hwnd = @(Get-AppWindows $app)[0].Hwnd
function Win { Get-WindowByHwnd $app $hwnd }
Wait-TabNames (Win) 'alpha'

$CTRL = 0x11; $SHIFT = 0x10; $S = 0x53; $W = 0x57
Focus-Window (Win)
Send-Chord @($CTRL, $SHIFT, $S)
Wait-TabNames (Win) 'alpha,Scratchpads'
[void](Wait-Until { (Get-ActiveFolder (Win)) -eq 'Scratchpads' } 4000 'the window titled Scratchpads')
[void](Wait-Log $app 'scratchpad scan: 1 rows')
Save-Shot "$Name-open"

Send-Chord @($CTRL, $SHIFT, $S)
Assert-Equal (Get-TabNames (Win)) 'alpha,Scratchpads' 'a second shortcut press opened another tab'
[void](Wait-SavedConfig $sb { param($c) @($c.session.windows[0].tabs).Count -eq 1 } 'the session without the Scratchpads tab')

Send-Chord @($CTRL, $W)
Wait-TabNames (Win) 'alpha'

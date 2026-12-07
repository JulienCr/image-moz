# Ctrl+Space opens independent viewer windows; they outlive the grid and are not restored.
param([string]$Fix, [string]$Name)
$sb = New-AppEnv $Name
$app = Start-Session $sb @(New-WindowSpec -Fix $Fix -Tabs alpha -Bounds (New-Bounds 40 10 900 600))
$grid = Find-Window $app 'alpha'
$CTRL = 0x11; $SPACE = 0x20; $RIGHT = 0x27; $ESC = 0x1B

Focus-Window $grid
Send-Chord @($RIGHT)
Send-Chord @($CTRL, $SPACE)
$two = @(Wait-AppWindows $app 2)
$viewer = $two | Where-Object { $_.Hwnd -ne $grid.Hwnd }
Assert-That ($viewer.Title -match '^alpha_\d\d\.png ') "viewer title is the file name: $($viewer.Title)"

# A second one cascades off the first.
Focus-Window (Get-WindowByHwnd $app $grid.Hwnd)
Send-Chord @($CTRL, $SPACE)
$three = @(Wait-AppWindows $app 3)
$second = $three | Where-Object { $_.Hwnd -ne $grid.Hwnd -and $_.Hwnd -ne $viewer.Hwnd }
Start-Sleep -Milliseconds 800
$second = Get-WindowByHwnd $app $second.Hwnd
$viewer = Get-WindowByHwnd $app $viewer.Hwnd
Assert-That (($second.L -ne $viewer.L) -or ($second.T -ne $viewer.T)) 'the second viewer is not stacked on the first'

# Arrows change its file, Escape closes it.
Focus-Window $second
$before = (Get-WindowByHwnd $app $second.Hwnd).Title
Send-Chord @($RIGHT)
[void](Wait-Until { (Get-WindowByHwnd $app $second.Hwnd).Title -ne $before } 4000 'the arrow to change the file')
Send-Chord @($ESC)
[void](Wait-AppWindows $app 2)

# Closing the grid leaves the viewer, and the grid's tabs stay in the session.
Close-Window (Get-WindowByHwnd $app $grid.Hwnd)
$left = @(Wait-AppWindows $app 1)
Assert-That ($left[0].Title -match '\.png ') "the viewer survives the grid: $($left[0].Title)"
Assert-That (Test-AppAlive $app) 'the app is still running'
Close-Window $left[0]
Assert-That ($app.Process.WaitForExit(8000)) 'the process did not exit after the last viewer closed'
$c = Get-SavedConfig $sb
Assert-Equal @($c.session.windows).Count 1 'stored windows'
Assert-Equal (@($c.session.windows[0].tabs) | ForEach-Object { Split-Path $_ -Leaf }) 'alpha' 'saved tabs'
Assert-That ($null -ne $c.viewer_bounds) 'the viewer position was saved'

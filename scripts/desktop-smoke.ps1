# 通过 Windows 界面自动化读取安装后真实界面的文字并截图：版本、更新状态、后台服务状态。
# 用法：desktop-smoke.ps1 -ProcessId <PID> -Version <版本> -OutDir <截图目录>
param([int]$ProcessId, [string]$Version, [string]$OutDir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
New-Item -ItemType Directory -Force $OutDir | Out-Null

function Save-Shot($name) {
  $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = [Drawing.Bitmap]::new($b.Width, $b.Height)
  $g = [Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size)
  $bmp.Save((Join-Path (Resolve-Path $OutDir) "$name.png"))
  $g.Dispose(); $bmp.Dispose()
}
$root = [Windows.Automation.AutomationElement]::FromHandle((Get-Process -Id $ProcessId).MainWindowHandle)
function Get-Elements { $root.FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition) }
function Wait-Element($what, $seconds, [scriptblock]$match) {
  $end = (Get-Date).AddSeconds($seconds)
  do {
    $hit = Get-Elements | Where-Object { & $match $_.Current.Name } | Select-Object -First 1
    if ($hit) { return $hit }
    Start-Sleep -Milliseconds 700
  } while ((Get-Date) -lt $end)
  $names = (Get-Elements | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique) -join ' | '
  throw "没有等到$what。界面上有：$names"
}

try {
  Wait-Element '后台服务就绪' 30 { param($n) $n -like '*后台服务正常*' } | Out-Null
  $button = Wait-Element '更新检查结果' 45 { param($n) $n -like "v$Version · *" -and $n -notlike '*正在检查*' }
  $label = $button.Current.Name
  "状态栏：$label"
  Save-Shot 'main'
  # 状态栏在窗口最下面，屏幕小时不能被任务栏挡住。
  $rect = $button.Current.BoundingRectangle
  $area = [Windows.Forms.Screen]::PrimaryScreen.WorkingArea
  "更新状态位置：$rect，屏幕可用范围：$area"
  if ($rect.Bottom -gt $area.Bottom -or $rect.Right -gt $area.Right) { throw '更新状态超出了屏幕可见范围' }
  $button.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
  Wait-Element '更新页面' 10 { param($n) $n -eq '检查更新' } | Out-Null
  Start-Sleep 1
  Save-Shot 'update'
  # 更新服务器暂时不可用不应挡住构建。
  if ($label -like '*检查更新失败*') { '::warning::真实桌面界面没能检查更新' }
} catch {
  Save-Shot 'failed'
  throw
}

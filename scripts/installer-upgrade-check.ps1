# 像用户一样逐页点完安装程序，确认升级时默认直接覆盖、没有先卸载旧版。
# 用法：installer-upgrade-check.ps1 -Setup <安装包> -Dir <已安装目录> -Version <版本> -OutDir <截图目录>
param([string]$Setup, [string]$Dir, [string]$Version, [string]$OutDir)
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

# 装成旧版本的样子。卸载程序会删掉整个注册表项，留个记号就能看出有没有卸载过。
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ProbeDock'
Set-ItemProperty $key DisplayVersion '0.0.1'
Set-ItemProperty $key UpgradeCheck 'kept'
Set-Content (Join-Path $Dir 'ProbeDock.html') 'old'

$automation = [Windows.Automation.AutomationElement]
$p = Start-Process $Setup -PassThru
$checked = $false
$end = (Get-Date).AddSeconds(120)
try {
  while (-not $p.HasExited) {
    if ((Get-Date) -gt $end) { throw '安装没有在 120 秒内完成' }
    Start-Sleep -Milliseconds 800
    $p.Refresh()
    if ($p.HasExited -or $p.MainWindowHandle -eq 0) { continue }
    try { $all = @($automation::FromHandle($p.MainWindowHandle).FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition)) } catch { continue }
    $radio = $all | Where-Object { $_.Current.Name -eq '直接覆盖安装' } | Select-Object -First 1
    if ($radio -and -not $checked) {
      Save-Shot 'installer'
      "升级页面：$(($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique) -join ' | ')"
      if (-not $radio.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected) { throw '默认没有选中直接覆盖安装' }
      $checked = $true
    }
    # 每一页的“下一步 / 安装 / 完成”都是 1 号按钮，安装过程中不可点。
    $next = $all | Where-Object { $_.Current.AutomationId -eq '1' -and $_.Current.IsEnabled } | Select-Object -First 1
    if ($next) { try { $next.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke() } catch {} }
  }
} catch {
  Save-Shot 'installer-failed'
  Stop-Process -Id $p.Id -Force -ErrorAction Ignore
  throw
}
if (-not $checked) { throw '没有出现升级选择页面' }
$now = Get-ItemProperty $key
if ($now.UpgradeCheck -ne 'kept') { throw '升级过程中卸载了旧版' }
if ($now.DisplayVersion -ne $Version) { throw "注册的版本应为 $Version，实际 $($now.DisplayVersion)" }
if ((Get-Item (Join-Path $Dir 'ProbeDock.html')).Length -lt 1000) { throw '新版文件没有装上' }
Remove-ItemProperty $key UpgradeCheck
'手动升级：直接覆盖，没有卸载旧版'

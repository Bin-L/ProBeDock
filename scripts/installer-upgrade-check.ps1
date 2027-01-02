# 像用户一样逐页点完安装程序，确认升级时默认直接覆盖、没有先卸载旧版。
# 用法：installer-upgrade-check.ps1 -Setup <安装包> -Dir <已安装目录> -Version <版本> -OutDir <截图目录>
param([string]$Setup, [string]$Dir, [string]$Version, [string]$OutDir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class Win {
  delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr h, EnumProc f, IntPtr p);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageTimeoutW(IntPtr h, uint m, IntPtr w, StringBuilder l, uint f, uint ms, out IntPtr r);
  [DllImport("user32.dll")] static extern IntPtr SendMessageTimeoutW(IntPtr h, uint m, IntPtr w, IntPtr l, uint f, uint ms, out IntPtr r);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr h, int id);
  [DllImport("user32.dll")] public static extern bool IsHungAppWindow(IntPtr h);
  [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr h);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  // 窗口里可见控件的文字。
  public static Dictionary<IntPtr, string> Texts(IntPtr top) {
    var found = new Dictionary<IntPtr, string>();
    EnumChildWindows(top, (h, p) => {
      var text = new StringBuilder(1024);
      IntPtr r;
      if (IsWindowVisible(h)) SendMessageTimeoutW(h, 0x000D, (IntPtr)text.Capacity, text, 2, 1000, out r);
      if (text.Length > 0) found[h] = text.ToString();
      return true;
    }, IntPtr.Zero);
    return found;
  }
  public static bool Checked(IntPtr h) {
    IntPtr r;
    SendMessageTimeoutW(h, 0x00F0, IntPtr.Zero, IntPtr.Zero, 2, 1000, out r);
    return r == (IntPtr)1;
  }
  // 每一页的“下一步 / 安装 / 完成”都是 1 号按钮，安装过程中不可点。
  public static bool ClickNext(IntPtr top) {
    var b = GetDlgItem(top, 1);
    return b != IntPtr.Zero && IsWindowEnabled(b) && IsWindowVisible(b) && PostMessageW(b, 0x00F5, IntPtr.Zero, IntPtr.Zero);
  }
}
'@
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

$p = Start-Process $Setup -PassThru
$checked = $false
$last = ''
$state = ''
$hwnd = [IntPtr]::Zero
$end = (Get-Date).AddSeconds(90)
try {
  while (-not $p.HasExited) {
    if ((Get-Date) -gt $end) { throw "安装没有在 90 秒内完成，停在：$last" }
    Start-Sleep -Milliseconds 800
    $p.Refresh()
    if ($p.HasExited) { break }
    if ($hwnd -eq 0) { $hwnd = $p.MainWindowHandle }
    if ($hwnd -eq 0) { continue }
    $now = "无响应=$([Win]::IsHungAppWindow($hwnd)) 软件进程=$(@(Get-Process ProbeDock -ErrorAction Ignore).Count)"
    if ($now -ne $state) { "$(Get-Date -Format HH:mm:ss) $now"; $state = $now }
    $texts = [Win]::Texts($hwnd)
    $page = ($texts.Values | Select-Object -Unique) -join ' | '
    # 页面刚切换时控件还没建完，等内容稳定了再操作。
    if ($page -ne $last) { "页面：$page"; $last = $page; continue }
    $radio = $texts.Keys | Where-Object { $texts[$_] -eq '直接覆盖安装' } | Select-Object -First 1
    if ($radio -and -not $checked) {
      Save-Shot 'installer'
      if (-not [Win]::Checked($radio)) { throw '默认没有选中直接覆盖安装' }
      $checked = $true
    }
    [Win]::ClickNext($hwnd) | Out-Null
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

Add-Type @"
using System;using System.Runtime.InteropServices;using System.Text;
public class W{[DllImport("user32.dll")]public static extern bool SetWindowPos(IntPtr h,IntPtr a,int x,int y,int w,int hh,uint f);
[DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern int GetWindowText(IntPtr h,StringBuilder s,int n);}
"@
$chrome="C:\Program Files\Google\Chrome\Application\chrome.exe"
if(-not (Test-Path $chrome)){$chrome="C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"}
$p=Start-Process $chrome -ArgumentList "--user-data-dir=C:\Users\rmand\AppData\Local\Temp\occ-prof","--new-window","--app=file:///C:/Users/rmand/AppData/Local/Temp/occ/anim.html" -PassThru
Start-Sleep 4
$h=(Get-Process chrome | ? {$_.MainWindowTitle -like "n*"} | select -First 1).MainWindowHandle
function T{$s=New-Object Text.StringBuilder 64;[W]::GetWindowText($h,$s,64)|Out-Null;[int]($s.ToString().Substring(1))}
[W]::SetWindowPos($h,[IntPtr]::Zero,100,100,800,600,0x40)|Out-Null
Start-Sleep 1;$a=T;Start-Sleep 2;$b=T;"onscreen: $($b-$a) frames/2s"
Add-Type -AssemblyName System.Windows.Forms
$R=([Windows.Forms.Screen]::AllScreens | % {$_.Bounds.Right} | Measure-Object -Max).Maximum
"right edge $R"
foreach($off in 1,3,6){
  [W]::SetWindowPos($h,[IntPtr]::Zero,$R-$off,100,800,600,0x14)|Out-Null
  Start-Sleep 3;$a=T;Start-Sleep 2;$b=T;"overlap ${off}px: $($b-$a) frames/2s"
}
[W]::SetWindowPos($h,[IntPtr]::Zero,$R+1024,100,800,600,0x14)|Out-Null
Start-Sleep 3;$a=T;Start-Sleep 2;$b=T;"far: $($b-$a) frames/2s"
Get-Process chrome | ? {$_.MainWindowTitle -like "n*"} | Stop-Process -Force

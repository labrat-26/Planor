param([string]$browser,[string]$mode)
Add-Type @"
using System;using System.Runtime.InteropServices;using System.Text;
public class W{[DllImport("user32.dll")]public static extern bool SetWindowPos(IntPtr h,IntPtr a,int x,int y,int w,int hh,uint f);
[DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern int GetWindowText(IntPtr h,StringBuilder s,int n);
[DllImport("user32.dll")]public static extern int GetWindowLong(IntPtr h,int i);
[DllImport("user32.dll")]public static extern int SetWindowLong(IntPtr h,int i,int v);
[DllImport("user32.dll")]public static extern bool SetWindowRgn(IntPtr h,IntPtr r,bool redraw);
[DllImport("gdi32.dll")]public static extern IntPtr CreateRectRgn(int a,int b,int c,int d);
[DllImport("user32.dll")]public static extern bool SetLayeredWindowAttributes(IntPtr h,uint k,byte a,uint f);}
"@
Add-Type -AssemblyName System.Windows.Forms
$url="file:///C:/Users/rmand/AppData/Local/Temp/occ/anim.html"
$prof="C:\Users\rmand\AppData\Local\Temp\occ-$browser-$mode"
switch($browser){
 "chrome"{$exe="C:\Program Files\Google\Chrome\Application\chrome.exe";$a=@("--user-data-dir=$prof","--new-window","--app=$url");$pn="chrome"}
 "edge"{$exe="C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";$a=@("--user-data-dir=$prof","--new-window","--app=$url");$pn="msedge"}
 "firefox"{$exe="C:\Program Files\Mozilla Firefox\firefox.exe";New-Item -ItemType Directory -Force $prof|Out-Null;$a=@("-no-remote","-profile",$prof,"-new-window",$url);$pn="firefox"}
}
Start-Process $exe -ArgumentList $a | Out-Null
Start-Sleep 6
$h=(Get-Process $pn | ? {$_.MainWindowTitle -match "^n\d+"} | select -First 1).MainWindowHandle
if(-not $h){"$browser $mode : no window";Get-Process $pn|Stop-Process -Force;exit}
function T{$s=New-Object Text.StringBuilder 64;[W]::GetWindowText($h,$s,64)|Out-Null;[int]([regex]::Match($s.ToString(),'^n(\d+)').Groups[1].Value)}
$R=([Windows.Forms.Screen]::AllScreens | % {$_.Bounds.Right} | Measure-Object -Max).Maximum
[W]::SetWindowPos($h,[IntPtr]::Zero,100,100,800,600,0x44)|Out-Null
Start-Sleep 2
$ex=[W]::GetWindowLong($h,-20)
if($mode -eq "layered0"){[W]::SetWindowLong($h,-20,$ex -bor 0x80000 -bor 0x20)|Out-Null;[W]::SetLayeredWindowAttributes($h,0,0,2)|Out-Null;Start-Sleep 1}
if($mode -eq "emptyrgn"){[W]::SetWindowRgn($h,[W]::CreateRectRgn(0,0,0,0),$true)|Out-Null}
$x=$R+1024; if($mode -eq "sliver"){$x=$R-1}
if($mode -eq "slivrgn"){[W]::SetWindowRgn($h,[W]::CreateRectRgn(3,0,800,600),$true)|Out-Null;$x=$R-1}
if($mode -eq "onscreenrgn"){[W]::SetWindowRgn($h,[W]::CreateRectRgn(0,0,0,0),$true)|Out-Null;$x=100}
[W]::SetWindowPos($h,[IntPtr]::Zero,$x,100,800,600,0x14)|Out-Null
Start-Sleep 4;$s1=T;Start-Sleep 2;$s2=T;"$browser $mode : $($s2-$s1) frames/2s"
Get-Process $pn | ? {$_.MainWindowTitle -match "^n\d+"} | Stop-Process -Force

# Bring the Paseo window to the foreground (used after live desktop tests).
Add-Type -Namespace W -Name Fg -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h,int c); [DllImport("user32.dll")] public static extern void keybd_event(byte v,byte s,uint f,UIntPtr e);'
$h = (Get-Process Paseo -ErrorAction SilentlyContinue | Where-Object MainWindowHandle -ne 0 | Select-Object -First 1).MainWindowHandle
if ($h) { [W.Fg]::keybd_event(0x12,0,0,[UIntPtr]::Zero); [W.Fg]::ShowWindow($h,9) | Out-Null; [W.Fg]::SetForegroundWindow($h) | Out-Null; [W.Fg]::keybd_event(0x12,0,2,[UIntPtr]::Zero) }

# Native Windows helpers shared by the Release UI acceptance scripts.
# These operate only on the explicitly supplied, process-owned window.
Add-Type -AssemblyName System.Drawing
$drawingReferences = @([System.Drawing.Bitmap].Assembly.Location, [System.Drawing.Rectangle].Assembly.Location) | Select-Object -Unique
if ($PSVersionTable.PSEdition -eq 'Core') {
    $framework = Split-Path -Parent ([System.Drawing.Bitmap].Assembly.Location)
    $drawingReferences = @($drawingReferences) + @('System.Threading.Thread') + @(
        Get-ChildItem -LiteralPath $framework -Filter 'System.Private.Windows.*.dll' |
            Select-Object -ExpandProperty FullName
    )
}
Add-Type -ReferencedAssemblies $drawingReferences -TypeDefinition @'
using System; using System.Drawing; using System.Drawing.Imaging; using System.Runtime.InteropServices;
public static class UiSmoke {
  public static double LogicalScale;
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int x,y; }
  [StructLayout(LayoutKind.Sequential)] struct MSG { public IntPtr window; public uint message; public UIntPtr wparam; public IntPtr lparam; public uint time; public POINT point; public uint extra; }
  [DllImport("user32.dll")] static extern bool PeekMessage(ref MSG message,IntPtr window,uint min,uint max,uint remove);
  [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr h,ref POINT point);
  [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int width,int height,uint flags);
  [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(POINT point);
  [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr h,uint flags);
  [DllImport("user32.dll")] static extern int GetSystemMetrics(int index);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern uint MapVirtualKey(uint code, uint type);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a,uint b,bool attach);
  [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
  [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public INPUTDATA data; }
  [StructLayout(LayoutKind.Explicit)] struct INPUTDATA { [FieldOffset(0)] public KEYBDINPUT keyboard; [FieldOffset(0)] public MOUSEINPUT mouse; }
  [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort key,scan; public uint flags,time; public UIntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int x,y; public uint data,flags,time; public UIntPtr extra; }
  [DllImport("user32.dll",SetLastError=true)] static extern uint SendInput(uint n,INPUT[] input,int size);
  [DllImport("user32.dll", EntryPoint="GetWindowThreadProcessId")] public static extern uint Pid(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowTextLength(IntPtr h);
  delegate bool MonitorProc(IntPtr monitor,IntPtr dc,IntPtr bounds,IntPtr data);
  [DllImport("user32.dll")] static extern bool EnumDisplayMonitors(IntPtr dc,IntPtr clip,MonitorProc callback,IntPtr data);
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  public static int CaptureChoiceIndex(IntPtr target) {
    int index=1; bool found=false;
    if(!EnumDisplayMonitors(IntPtr.Zero,IntPtr.Zero,(m,d,r,l)=>{index++;return true;},IntPtr.Zero)) throw new InvalidOperationException("Monitor enumeration failed");
    EnumWindows((h,l)=>{
      int length=GetWindowTextLength(h); uint owner;
      if(!IsWindowVisible(h)||length<=0||length>4096||Pid(h,out owner)==0) return true;
      var title=new System.Text.StringBuilder(length+1); if(GetWindowText(h,title,length+1)<=0) return true;
      if(h==target){found=true;return false;}
      index++; return true;
    },IntPtr.Zero);
    if(!found&&target!=IntPtr.Zero)throw new InvalidOperationException("Owned source window missing from catalog");
    return index;
  }
  public static int CaptureChoiceCount(){return CaptureChoiceIndex(IntPtr.Zero);}
  public static void Init(){ SetProcessDpiAwarenessContext((IntPtr)(-4)); }
  public static double Scale(IntPtr h){ return LogicalScale > 0 ? LogicalScale : GetDpiForWindow(h)/96.0; }
  public static string Size(IntPtr h){ RECT r; GetWindowRect(h,out r); return (r.Right-r.Left) + "x" + (r.Bottom-r.Top); }
  public static string Title(IntPtr h){ var s=new System.Text.StringBuilder(256); GetWindowText(h,s,256); return s.ToString(); }
  public static void Cap(IntPtr h, string p){
    RECT r; GetWindowRect(h,out r);
    using(var b=new Bitmap(r.Right-r.Left,r.Bottom-r.Top,PixelFormat.Format32bppArgb))
    using(var g=Graphics.FromImage(b)){ var dc=g.GetHdc(); PrintWindow(h,dc,2); g.ReleaseHdc(dc); b.Save(p,ImageFormat.Png); }
  }
  // Window messages carry client-area pixels, so logical coordinates only need
  // the DPI scale; the window's screen position is irrelevant.
  public static void Click(IntPtr h, double lx, double ly){
    double s = Scale(h);
    int x = (int)Math.Round(lx*s), y = (int)Math.Round(ly*s);
    IntPtr lp = (IntPtr)((y << 16) | (x & 0xFFFF));
    SendMessage(h, 0x0200, IntPtr.Zero, lp);          // WM_MOUSEMOVE: hover state
    System.Threading.Thread.Sleep(80);
    SendMessage(h, 0x0201, (IntPtr)1, lp);            // WM_LBUTTONDOWN
    System.Threading.Thread.Sleep(60);
    SendMessage(h, 0x0202, IntPtr.Zero, lp);          // WM_LBUTTONUP
    System.Threading.Thread.Sleep(600);
  }
  public static void ClickRecovery(IntPtr h){
    RECT r;
    if (!GetClientRect(h, out r)) throw new InvalidOperationException("Recovery window client area unavailable");
    double scale = Scale(h);
    Click(h, r.Right / scale - 80, r.Bottom / scale - 32);
  }
  public static void Wheel(IntPtr h,double lx,double ly,int delta){
    double s=Scale(h);
    var point=new POINT { x=(int)Math.Round(lx*s), y=(int)Math.Round(ly*s) };
    SendMessage(h,0x0200,IntPtr.Zero,(IntPtr)((point.y<<16)|(point.x&0xffff)));
    if(!ClientToScreen(h,ref point)) throw new InvalidOperationException("Owned window coordinates unavailable");
    SendMessage(h,0x020a,(IntPtr)(delta<<16),(IntPtr)((point.y<<16)|(point.x&0xffff)));
    System.Threading.Thread.Sleep(400);
  }
  public static void Key(IntPtr h, uint key){
    int scan = (int)MapVirtualKey(key, 0) << 16;
    SendMessage(h, 0x0100, (IntPtr)key, (IntPtr)(scan | 1));
    SendMessage(h, 0x0101, (IntPtr)key, (IntPtr)(scan | unchecked((int)0xc0000001)));
    System.Threading.Thread.Sleep(500);
  }
  public static void Text(IntPtr h, string text){
    // These owned fixture fields contain at most 128 characters. Home/Delete
    // avoids modifying the user's global keyboard/clipboard state.
    SendMessage(h, 0x0100, (IntPtr)0x24, (IntPtr)1);
    SendMessage(h, 0x0101, (IntPtr)0x24, (IntPtr)unchecked((int)0xc0000001));
    for(int i=0;i<128;i++){
      SendMessage(h, 0x0100, (IntPtr)0x2e, (IntPtr)1);
      SendMessage(h, 0x0101, (IntPtr)0x2e, (IntPtr)unchecked((int)0xc0000001));
    }
    uint pid;
    uint foregroundThread=Pid(GetForegroundWindow(),out pid), current=GetCurrentThreadId();
    // USER creates a calling-thread message queue lazily. Without it the
    // foreground queue attachment fails on a fresh PowerShell worker.
    var queued=new MSG();PeekMessage(ref queued,IntPtr.Zero,0,0,0);
    bool attached=foregroundThread!=0 && foregroundThread!=current && AttachThreadInput(current,foregroundThread,true);
    bool activated;
    try { activated=SetForegroundWindow(h); } finally { if(attached) AttachThreadInput(current,foregroundThread,false); }
    if(!activated && GetForegroundWindow()!=h){
      // A foreground application at a higher integrity level may reject queue
      // attachment. Activate the owned client with a verified real title click.
      // No input is sent until the screen point resolves to this exact HWND.
      SetWindowPos(h,(IntPtr)(-1),0,0,0,0,0x13);
      try {
        var point=new POINT { x=(int)(300*Scale(h)), y=(int)(16*Scale(h)) };
        if(!ClientToScreen(h,ref point) || GetAncestor(WindowFromPoint(point),2)!=h)
          throw new InvalidOperationException("Owned client title is not exposed; refusing activation input");
        int x=(int)(((long)(point.x-GetSystemMetrics(76))*65536+32768)/GetSystemMetrics(78));
        int y=(int)(((long)(point.y-GetSystemMetrics(77))*65536+32768)/GetSystemMetrics(79));
        var click=new INPUT[3];
        for(int i=0;i<3;i++){click[i].type=0;click[i].data.mouse.x=x;click[i].data.mouse.y=y;}
        click[0].data.mouse.flags=0xc001;click[1].data.mouse.flags=2;click[2].data.mouse.flags=4;
        if(SendInput(3,click,Marshal.SizeOf(typeof(INPUT)))!=3)
          throw new InvalidOperationException("Owned client activation input failed");
      } finally { SetWindowPos(h,(IntPtr)(-2),0,0,0,0,0x13); }
    }
    for(int i=0;i<50 && GetForegroundWindow()!=h;i++) System.Threading.Thread.Sleep(10);
    if(GetForegroundWindow()!=h) throw new InvalidOperationException("Owned client is not the foreground typing target: target="+h+", foreground="+GetForegroundWindow()+", thread="+current+", foregroundThread="+foregroundThread+", attached="+attached+", activated="+activated);
    var input=new INPUT[text.Length*2];
    for(int i=0;i<text.Length;i++) {
      input[i*2].type=1;input[i*2].data.keyboard.scan=text[i];input[i*2].data.keyboard.flags=4;
      input[i*2+1]=input[i*2];input[i*2+1].data.keyboard.flags=6;
    }
    if(SendInput((uint)input.Length,input,Marshal.SizeOf(typeof(INPUT)))!=input.Length)
      throw new InvalidOperationException("Owned client Unicode input failed");
    System.Threading.Thread.Sleep(200);
  }
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern uint RegisterWindowMessage(string name);
  public static IntPtr Tray(uint pid){
    IntPtr found=IntPtr.Zero;
    EnumWindows((h,l)=>{uint owner;Pid(h,out owner);var name=new System.Text.StringBuilder(128);GetClassName(h,name,128);if(owner==pid && name.ToString()=="FoldviaTray"){found=h;return false;}return true;},IntPtr.Zero);
    return found;
  }
  public static IntPtr Find(uint pid){ return Find(pid,true); }
  public static IntPtr Find(uint pid,bool requireVisible){
    IntPtr found = IntPtr.Zero;
    EnumWindows((h,l) => {
      uint p; Pid(h, out p);
      if (p != pid || (requireVisible && !IsWindowVisible(h))) return true;
      RECT r; if (!GetWindowRect(h, out r)) return true;
      if (r.Right-r.Left < 400 || r.Bottom-r.Top < 300) return true;
      var cls = new System.Text.StringBuilder(256); GetClassName(h, cls, 256);
      var title = new System.Text.StringBuilder(256); GetWindowText(h, title, 256);
      if (cls.ToString().Contains("Slint") || title.ToString().Contains("Foldvia")) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
'@
[UiSmoke]::Init()

function Close-UiClient($Client, [IntPtr]$Window) {
    $Client.Refresh()
    if (-not $Client.HasExited) {
        $windowOwner = [uint32]0
        [UiSmoke]::Pid($Window, [ref]$windowOwner) | Out-Null
        if ($windowOwner -ne $Client.Id) { throw 'Cannot close a window not owned by the test client' }
        if (-not [UiSmoke]::PostMessage($Window, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) { throw 'Cannot request client close' }
        # The app budgets 3 seconds for actor shutdown and 2 for its runtime.
        if (-not $Client.WaitForExit(10000)) { throw 'Client did not exit normally within 10 seconds' }
    }
    if ($Client.ExitCode -ne 0) { throw "Client exited with code $($Client.ExitCode)" }
    Write-Output 'ok: client closed normally with exit code 0'
}

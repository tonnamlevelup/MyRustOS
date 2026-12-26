# run.ps1 - start My Rust OS in QEMU with the disk that keeps your files
#   -cdrom os.iso      : boot from the OS image (build it with .\build.ps1)
#   -drive disk.img    : the hard disk where files are saved
#   -smp N             : N CPU cores (up to 4 of the ones this PC has)
#   -m 4096M           : 4 GB of RAM (files you use stay in RAM), or half of what this PC has if that is less
#   -nic user,...      : a network card (RTL8139) connected to the internet through Windows
#                        (QEMU "user networking": router 10.0.2.2, DNS 10.0.2.3, we get 10.0.2.15)
#                        hostfwd: http://localhost:8080 in Windows goes to port 8080 of the OS (try "webserver")
#                        127.0.0.1 = only this PC can use it, not the rest of your network
#   -audiodev / hda    : a sound card (Intel HD Audio) that plays through Windows
#                        (timer-period=1000: QEMU skips 43 ms of sound now and then; this makes it rarer)
#   -device virtio-vga-gl : the graphics card. The OS talks to it with commands, and QEMU lets the real graphics card of
#                        this PC do the work (OpenGL). Two displays: choose "Extend" in Settings > Display
#   -device virtio-tablet : a mouse that tells where it is, one for each display: it moves in and out of the window freely
#   -display sdl,gl=on : the window. Drag its edge to make it bigger or smaller; Ctrl+Alt+F = full screen, sharp 1:1 on a
#                        1920x1080 monitor (again = back). The picture is as big as the window, if you did not
#                        choose a size in Settings > Display
#                        (the GTK window of QEMU, used before, made the OS start 4 times slower on Windows and lost key presses)
#   -accel whpx -accel tcg : use the real CPU (Windows Hypervisor Platform, about 3x faster);
#                        if Windows does not have it, fall back to the slow software CPU
#
#   .\run.ps1 -Simple  : the old graphics card and mouse, if the new ones do not work on this PC (Ctrl+Alt+G lets the mouse go)
param([switch]$Simple)
$ErrorActionPreference = "Stop"
$qemu = "C:\Program Files\qemu\qemu-system-x86_64.exe"
$iso = Join-Path $PSScriptRoot "os.iso"
$disk = Join-Path $PSScriptRoot "disk.img"
if (-not (Test-Path $disk)) {
    $stream = [System.IO.File]::Create($disk)
    $stream.SetLength(4GB)
    $stream.Close()
}
# A disk of an older version is changed to ext4 (the file system of Linux) by the OS when it starts. First keep a copy
# of your files here, in the old format: disk-before-ext4.img. It is only as big as your files need.
function Backup-OldDisk([string]$Path) {
    try { $in = [IO.File]::Open($Path, "Open", "Read", "Read") } catch { return } # another copy of the OS is using it
    try {
        $head = [byte[]]::new(512)
        [void]$in.Read($head, 0, 512)
        if ([Text.Encoding]::ASCII.GetString($head, 0, 8) -ne "MYRUSTFS") { return }
        $active = [BitConverter]::ToUInt32($head, 12)
        $half = [Math]::Floor(($in.Length / 512 - 1) / 2) * 512
        $stem = Join-Path (Split-Path $Path) ([IO.Path]::GetFileNameWithoutExtension($Path) + "-before-ext4")
        $backup = "$stem.img"
        for ($i = 2; Test-Path $backup; $i++) { $backup = "$stem-$i.img" } # never write over an older backup
        Write-Host "Keeping a copy of your files in $backup ..."
        $length = [long][BitConverter]::ToUInt32($head, 20 + 8 * $active)
        if ($active -gt 1 -or $length -eq 0 -or $length -gt $half) { throw "The disk looks damaged. Nothing was changed; ask for help before you start the OS." }
        # the copy: a small disk of the old format whose half A holds the newest files
        $sum = [BitConverter]::ToUInt32($head, 24 + 8 * $active)
        [BitConverter]::GetBytes([uint32]0).CopyTo($head, 12)
        [BitConverter]::GetBytes([uint32]$length).CopyTo($head, 20)
        [BitConverter]::GetBytes([uint32]$sum).CopyTo($head, 24)
        [Array]::Clear($head, 28, 8)
        $out = [IO.File]::Create("$backup.part")
        try {
            $out.SetLength(512 + 2 * ([Math]::Ceiling($length / 1MB) + 8) * 1MB)
            $out.Write($head, 0, 512)
            $buffer = [byte[]]::new(4MB)
            $in.Position = 512 + $active * $half
            for ($left = $length; $left -gt 0; $left -= $n) {
                $n = $in.Read($buffer, 0, [Math]::Min($left, $buffer.Length))
                if ($n -eq 0) { throw "The disk ends too early. Nothing was changed." }
                $out.Write($buffer, 0, $n)
            }
            $out.Flush($true)
        } finally { $out.Close() }
        Move-Item "$backup.part" $backup
    } finally { $in.Close() }
}
Backup-OldDisk $disk
# a very small disk of an older version has no room for ext4 next to the old files: make it 4 GB, like a new one
if ((Get-Item $disk).Length -lt 128MB) { & (Join-Path $PSScriptRoot "grow-disk.ps1") -SizeMB 4096 -Disk $disk }
$memory = [Math]::Min(4096, [Math]::Floor((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 2MB))
$cores = [Math]::Min(4, [Environment]::ProcessorCount)
# QEMU refuses to start when port 8080 is taken (a second copy of the OS, another web server): then go without
$forward = ""
try {
    $probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 8080)
    $probe.ExclusiveAddressUse = $true
    $probe.Start()
    $probe.Stop()
    $forward = ",hostfwd=tcp:127.0.0.1:8080-:8080"
} catch {
    Write-Host "Port 8080 of Windows is in use: http://localhost:8080 will not reach this copy of the OS."
}
$common = @("-smp", $cores, "-accel", "whpx", "-accel", "tcg", "-cdrom", $iso,
    "-drive", "file=$disk,format=raw,index=0,media=disk", "-m", "$($memory)M", "-nic", "user,model=rtl8139$forward",
    "-audiodev", "dsound,id=snd0,timer-period=1000", "-device", "intel-hda", "-device", "hda-output,audiodev=snd0")
$card = @("-display", "sdl,gl=on", "-vga", "none", "-device", "virtio-vga-gl,id=card,max_outputs=2,xres=1920,yres=1080",
    "-device", "virtio-tablet-pci,display=card,head=0", "-device", "virtio-tablet-pci,display=card,head=1",
    "-chardev", "wctablet,id=first", "-monitor", "stdio",
    # QEMU shows the text of the serial port in a hidden window of its own, drawn with OpenGL by another thread. That spoils
    # the 3D card ("vrend_check_no_error ... Unknown 1281", then the CPU has to draw the desktop) or freezes QEMU: throw it away
    "-serial", "null")
if (-not $Simple) {
    $start = Get-Date
    $info = New-Object Diagnostics.ProcessStartInfo $qemu
    $info.Arguments = (($card + $common) | ForEach-Object { "`"$_`"" }) -join " "
    $info.UseShellExecute = $false
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $process = [Diagnostics.Process]::Start($info)
    # QEMU can freeze when the OS switches the mouse from "moved by" to "is at" while the real mouse is in the window: the
    # thread that plays the CPU then waits for the thread of the window, and that one waits for the first.
    # So switch before the OS starts: an unused drawing tablet (wctablet), chosen through the monitor of QEMU.
    # (first an empty line: the monitor loses the first letter)
    $process.StandardInput.Write("`n")
    $process.StandardInput.WriteLine("mouse_set 1")
    $process.StandardInput.Flush()
    # QEMU opens its window partly outside of the screen: fill the screen instead
    # (a PowerShell window keeps the types of earlier runs: change the name when the code below changes, or the old one stays)
    if (-not ("MyOS.DisplayWindows1" -as [type])) { Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
namespace MyOS {
    public static class DisplayWindows1 {
        struct Box { public int Left, Top, Right, Bottom; }
        delegate bool Each(IntPtr window, IntPtr unused);
        [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr window, int how);
        [DllImport("user32.dll")] static extern bool ShowWindowAsync(IntPtr window, int how);
        [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr unused);
        [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
        [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr window, out Box box);
        [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
        static readonly List<IntPtr> hidden = new List<IntPtr>();

        // The OS cannot take away the window of its second display (QEMU stops with an error if it tries), so it makes that
        // window very small: 480 x 120, four times as wide as high (NOTE in src/virtio_gpu.rs). Hide it until it is used again.
        public static void HideUnused(int process) {
            EnumWindows(delegate(IntPtr window, IntPtr unused) {
                uint owner;
                Box box;
                GetWindowThreadProcessId(window, out owner);
                if (owner != process || !GetClientRect(window, out box)) return true;
                bool small = box.Bottom > 0 && box.Right <= 1440 && Math.Abs(box.Right - 4 * box.Bottom) <= 8;
                if (small && IsWindowVisible(window)) {
                    hidden.Add(window);
                    ShowWindowAsync(window, 0);
                } else if (!small && hidden.Remove(window)) {
                    ShowWindowAsync(window, 4); // show it, but leave the keyboard where it is
                }
                return true;
            }, IntPtr.Zero);
        }
    }
}
'@ }
    while (-not $process.HasExited -and $process.MainWindowHandle -eq 0) { Start-Sleep -Milliseconds 100; $process.Refresh() }
    if (-not $process.HasExited) { [void][MyOS.DisplayWindows1]::ShowWindow($process.MainWindowHandle, 3) }
    while (-not $process.WaitForExit(250)) { [MyOS.DisplayWindows1]::HideUnused($process.Id) }
    # it could not even start (no OpenGL on this PC): use the old card
    if ($process.ExitCode -eq 0 -or ((Get-Date) - $start).TotalSeconds -gt 8) { exit $process.ExitCode }
    Write-Host "The 3D graphics card did not start; trying the simple one."
}
& $qemu -display sdl @common

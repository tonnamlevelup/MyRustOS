# My Rust OS

ระบบปฏิบัติการแนว Unix สำหรับ x86_64 เขียนด้วย Rust ตั้งแต่ศูนย์ ทำเพื่อเรียนรู้ว่า OS ทำงานยังไง
A Unix-like x86_64 operating system written from scratch in Rust, as a learning project.

- Kernel: preemptive multitasking, own heap, ring-3 programs with system calls, ATA/AHCI/NVMe/USB (xHCI) drivers with USB hubs, ext4 with a journal and whole-disk encryption (LUKS; Linux can open the disk), FAT32 and exFAT, signed updates of the OS itself
- Linux programs: unmodified x86-64 Linux binaries run on our own system calls; `sudo debian install` adds a real Debian (from its makers) with `apt`, so `sudo apt install gcc` or `tmux` works, and programs with windows (GTK, Qt) such as `mousepad` open on the desktop through our own Wayland compositor. Brave and Chromium run unmodified, with sound, video and their sandbox (our own user, pid and network namespaces and seccomp); install them from the App Store or with `sudo debian get brave-browser`. `sudo debian get claude-code` installs Claude Code from Anthropic's own package source; type `claude` in the Terminal
- Users: login screen, Linux-style accounts, groups and file permissions, sudo
- Desktop: windows, Dock, Files, Terminal, Text Editor, Task Manager, Settings, App Store (signed apps), Bluetooth keyboards, mice and headphones, sound (HD Audio, mixer, WAV/FLAC/MP3/AAC music player, MP4 video player (H.264)), zip files, web downloads, Thai font and keyboard
- Network: own TCP/IP stack, HTTPS (rustls), text browser, NetSurf with modern CSS and JavaScript (QuickJS), IPv6
- Boots from BIOS (GRUB) and UEFI (own loader)

## Build (Windows)

Needs Rust stable with the targets `x86_64-unknown-linux-gnu` and `x86_64-unknown-uefi`, LLVM in `C:\Program Files\LLVM`,
Python 3, Git for Windows (perl) and QEMU in `C:\Program Files\qemu`.

```powershell
.\build.ps1
.\run.ps1
```

`build.ps1` makes `os.iso` (BIOS) and `os-uefi.img` (USB stick). In the terminal inside the OS, type `help`, or `netsurf example.com`.
Trying it on a real PC: [docs/real-hardware.md](docs/real-hardware.md) (Thai). Details of every part: [CLAUDE.md](CLAUDE.md) (Thai).

## Third-party parts

| Part | Licence |
|---|---|
| `third_party/netsurf` (NetSurf 3.11 and its libraries, nsgenbind) | NetSurf GPL v2, the rest MIT, see [its README](third_party/netsurf/README.md) |
| `third_party/quickjs` (QuickJS-ng) | MIT, see [its README](third_party/quickjs/README.md) |
| `src/webp_tables.rs` (numbers of the VP8 and WebP standards, taken from the crate image 0.24.9) | MIT, text in the file |
| `user/lua` (Lua 5.4.7) | MIT |
| `src/aac_tables.rs` (numbers of the AAC standard, taken from Symphonia) | MPL 2.0, notice in the file |
| `src/h264_tables.rs` (numbers of the H.264 standard, taken from openh264, Cisco) | BSD 2-clause, notice in the file |
| `third_party/netsurf/myos/brotli.bin` (word list of RFC 7932, from Google's brotli) | MIT, notice in [its README](third_party/netsurf/README.md) |
| `store/linux-tools-*.pkg` (BusyBox 1.38.0 and musl 1.2.6, built by Alpine Linux) | GPL v2 and MIT, see [the notices](third_party/linux-tools/LICENSES.txt) |
| `src/font_thai.rs` (GNU Unifont) | GPL v2+ with font exception / OFL |
| `src/font.rs` (SeaBIOS VGA font) | public domain |
| `base.iso` (GRUB 2 boot image, used as a template) | GPL v3+, source: https://ftp.gnu.org/gnu/grub/ |

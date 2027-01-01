# AetherVM

AetherVM is an Android emulator for Windows, written in Rust. Its goal is to feel as smooth as
BlueStacks, LDPlayer or MuMu, with Android's OpenGL and Vulkan running on the PC's own graphics card.

It also has a second window, in the style of VirtualBox, for virtual machines that run Linux or Windows.

AetherVM is its own virtual machine monitor. It is not based on QEMU or VirtualBox: it runs guests
through the Windows Hypervisor Platform and emulates the devices itself.

> **Status:** in active development. Android is the main focus and works day to
> day. Linux machines work well, and Windows machines are newer and less tested. See
> [Known limits](#known-limits).

## Contents

- [What it can do](#what-it-can-do)
- [Requirements](#requirements)
- [Installing](#installing)
- [Getting started](#getting-started)
- [Using Android](#using-android)
- [Virtual machines for Linux and Windows](#virtual-machines-for-linux-and-windows)
- [Command line](#command-line)
- [Where things are kept](#where-things-are-kept)
- [How it works](#how-it-works)
- [Development](#development)
- [Known limits](#known-limits)
- [Roadmap](#roadmap)
- [Other people's work](#other-peoples-work)

## What it can do

**Android**

- Runs a 64-bit Cuttlefish image (Android 17) on several processor cores
- Draws on the PC's graphics card and shows frames without copying them through the processor
- Installs `.apk`, `.xapk`, `.apks` and `.apkm` files that you drop on the window
- Runs 64-bit ARM apps through a translator
- Maps keyboard, mouse and gamepad to touches, separately for each app, with mouse aiming for shooters
- Shares text and files with Windows
- Turns the window when an app turns the screen
- Reports itself as one of seven phone models, for games that unlock settings by model
- Keeps several Androids side by side, each with its own settings

**Linux and Windows machines**

- Starts Linux directly from its disc or disk, without firmware, in a few seconds
- Starts other systems with UEFI firmware, from a disc, a disk or the network (PXE)
- Starts older and 32-bit systems with a BIOS on a board like those of the late 1990s
- Offers 3D acceleration
- Has up to four network adapters, shared with Windows or bridged to your network
- Changes discs and network connections while the machine runs
- Tells you when a system crashes, gets stuck or cannot start, with its last message and its log

## Requirements

| | |
|---|---|
| System | 64-bit Windows. Development and testing happen on Windows 11. |
| Processor | x86-64 with virtualization switched on in the PC's firmware settings |
| Windows feature | Windows Hypervisor Platform |
| Memory | Android takes 3 GB by default, from 2 to 8 GB. 16 GB in the PC is comfortable. |
| To build | [Rust](https://rustup.rs/) (stable, MSVC toolchain) with the Visual Studio C++ build tools |
| For Android on the graphics card | The emulator from the Android SDK, which contains the gfxstream renderer |
| For bridged networking | [Npcap](https://npcap.com/) (optional) |

To switch on the Windows feature, run this in PowerShell as administrator, then restart the PC:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
```

AetherVM looks for the renderer in `sdk` beside its programs, then for the Android SDK in `ANDROID_HOME`, `ANDROID_SDK_ROOT`,
`%LOCALAPPDATA%\Android\Sdk` and `\Android\Sdk` on every drive from C to Z. Without it, Android still
runs, but draws on the processor, which is much slower.

## Installing

The installer is made for people who only want to use AetherVM. It needs no administrator rights, except
for switching on the Windows feature. It offers to download:

- Android, from Google's build server
- Teto, for ARM apps, from GitHub
- The graphics renderer, from Google's Android SDK. Its licence is shown first and must be accepted.
- iPXE, for starting virtual machines from the network with the Intel and AMD cards, from Ubuntu

The firmware, the BIOS and the TPM for virtual machines are included, with their licences in
`images\firmware` beside the programs.

Uninstalling asks before it deletes Androids and virtual machines.

To make the installer, [add the files for `images/firmware`](#2-add-the-images), install
[Inno Setup 6.7](https://jrsoftware.org/isinfo.php) and run:

```powershell
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

It ends up in `target\installer`. It is not signed, so Windows may warn about it.

**Updates (new):** once a day, AetherVM looks at its newest release on GitHub. If that is newer, it
downloads the installer, checks it and asks. The update is installed once AetherVM's windows are closed and
all Androids and machines are off; they stay as they are. The round arrows in the two managers, and "Updates"
in Android's settings, look at once and can turn the daily look off. Copies that were not installed with the
installer only point to the website.

To publish an update, raise the `version` in `apps\aethervm-player\Cargo.toml`, run the build above, and
attach both `AetherVM-<version>-setup.exe` and `update.txt` to a new release on GitHub. Drafts and
pre-releases do not count.

## Getting started

### 1. Build

```powershell
cargo build --release
```

Build the whole workspace like this rather than a single package, because Linux machines with 3D need
`aethervm_vulkan.dll` beside the programs.

### 2. Add the images

The `images` folder is not in Git: its files are large and belong to other projects. A fresh clone
needs them put in by hand.

| Folder | What goes in | Needed for |
|---|---|---|
| `images/cuttlefish/image` | An unpacked Cuttlefish x86_64 phone image | Android |
| `images/cuttlefish/translator` | An unpacked build of Teto | 64-bit ARM apps |
| `images/firmware` | `OVMF_CODE_4M.fd`, `OVMF_VARS_4M.fd` | Machines that start with firmware, such as Windows |
| `images/firmware` | `aethervm-uefi.fd`, `OVMF_VARS_4M.ms.fd` | Secure Boot, and AetherVM's logo at the start |
| `images/firmware` | `aethervm_tpm.dll` | A TPM 2.0 |
| `images/firmware` | `bios-256k.bin`, `vgabios-stdvga.bin`, `vgabios-vmware.bin`, `vgabios-virtio.bin` | Machines that start with a BIOS, such as Windows XP |
| `images/firmware` | `efi-e1000e.rom`, `efi-e1000.rom`, `efi-pcnet.rom` | Network start with the Intel and AMD cards |

- **Android image:** the one in use is
  [build 17174557](https://ci.android.com/builds/submitted/17174557/aosp_cf_x86_64_only_phone-userdebug/latest)
  of `aosp_cf_x86_64_only_phone-userdebug` from Android's build server. Download
  `aosp_cf_x86_64_only_phone-img-17174557.zip` and unpack it, so that `super.img` lies directly in
  the folder. Other builds may need changes in AetherVM.
- **ARM translator:** [Teto's builds](https://denialwm.github.io/droidloom/teto/). Its `system` folder
  must lie directly in `translator`. Without it, AetherVM refuses apps that are only made for ARM.
  The [translator](translator/README.md) folder has changes that make it faster, to build yourself.
- **Firmware:** the files come from Ubuntu's packages `ovmf`, `seabios` and `ipxe-qemu`. Only
  `aethervm-uefi.fd` is our own build of EDK II: `wsl -d Ubuntu -- bash firmware/build.sh` in Ubuntu
  24.04 downloads about 23 MB and makes it in some minutes. Without it, machines start with Ubuntu's.
- **TPM:** `crates\aethervm-tpm\build.ps1` builds it from
  [Microsoft's TPM 2.0](https://github.com/microsoft/ms-tpm-20-ref) and OpenSSL, and puts it there. Only
  this needs a [Perl for Windows](https://strawberryperl.com) such as Strawberry Perl; the one that comes
  with Git will not do.

### 3. Start

| Program in `target\release` | What it opens |
|---|---|
| `AetherVM.exe` | Android, or the list of Androids if there are several |
| `AetherVMManager.exe` | The virtual machines for Linux and Windows |
| `aethervm-player.exe` | The program behind both, with a console and [options](#command-line) |

## Using Android

### Toolbar and shortcuts

The toolbar beside the screen has buttons for full screen, volume, turning the screen, screenshots,
pausing, installing apps, copying files from Android, key mapping, the list of Androids, settings, and
Android's own Back, Home and Recent apps.

| Input | Action |
|---|---|
| Alt+Enter | Full screen |
| F11 / F12 | Volume down / up |
| F9 | Pause key mapping |
| Esc or right click | Back |
| Middle click | Home |

Pausing stands still completely: apps, sound and Android's own time wait until you go on.

Closing the window shuts Android down properly, which takes a few seconds. Closing it a second time
stops it at once.

### Apps and files

- Drop app files on the window to install them. Any other file goes to Android's Downloads folder.
- The toolbar copies new files from Android's Downloads back to Windows.
- Text copied on one side can be pasted on the other.

### Settings

| Tab | What it holds |
|---|---|
| Performance | Processor cores, memory, graphics card, phone model |
| Display | Screen size, text and icon size |
| Controls | Key mapping, and the editor for keys and gamepad |
| Integration | Folders for files and screenshots, clipboard |

The phone model is there for compatibility with games. It is not meant to get past anti-cheat systems
or Google's device checks, and does not try to.

### Keys, mouse and gamepad

Open the app, then the key button in the toolbar, and place keys on the picture where they should
touch. Each app keeps its own layout. An aim spot lets the mouse, or the right stick of a gamepad,
turn the camera in shooters.

### Several Androids

The list of Androids makes new ones, and copies or deletes them. The main one cannot be deleted. A copy
keeps the original's accounts and Android ID. Memory is what limits how many can run at once.

### Snapshots

A snapshot keeps the disk and the settings of an Android or another virtual machine, so that you can go
back later. Shut it down first, then choose **Snapshots** in its menu in the list.

Nothing is copied. The disk's file is frozen and moves to `layers`, and a new `disk.img` only takes what
changes from then on. Going back is immediate and loses what changed since the last snapshot. Deleting a
snapshot joins the files where that is possible, which takes longer the more has changed. What a running
machine has in memory is not kept. Copying a machine makes one complete disk without snapshots.

## Virtual machines for Linux and Windows

Start `AetherVMManager.exe` and choose **New**. **Made for** under General picks fitting devices, and
**Custom** leaves them all to you:

| | Linux | Windows | Windows XP |
|---|---|---|---|
| Start | Fast start if possible, otherwise firmware | Firmware | BIOS |
| Disk | Virtio | SATA | IDE |
| Network card | Virtio | Intel 82574L | AMD PCnet |
| Graphics card | Virtio | Basic | Basic (VGA) |
| Sound card | Virtio | USB | USB |

Every choice can also be made by hand.

- **Fast start** reads the boot menu on the disc or disk and loads the Linux kernel itself. It needs an
  ext2, ext3 or ext4 disk without encryption or LVM. Everything else uses the firmware.
- **32-bit systems** need the BIOS, because the UEFI firmware is only for 64-bit ones.
- **USB version:** Automatic means USB 1.1 with the BIOS and USB 3.0 otherwise. Windows 7 and Vista have
  no driver for USB 3.0, so choose USB 1.1 for them if they start with the firmware.
- **Real USB devices (new):** a machine with USB 3.0 can have one USB device of your PC, such as a stick.
  Install [usbipd-win](https://github.com/dorssel/usbipd-win), then choose the device in the machine's
  Devices menu. The first time, Windows asks for permission to share it. The menu also takes the device
  away again; eject a stick in the machine first. A device that you unplug comes back by itself when you
  plug it in again. With the fast start for Linux, the first choice only counts from the next start.

  Windows cannot use the device while the machine has it. Webcams and headsets do not work yet, and
  two devices of the same model cannot be told apart.
- **Older sound cards:** Intel AC'97 is for Windows 2000 and XP. Sound Blaster 16 is for even older
  systems and needs the BIOS (port 220, interrupt 5, DMA 1 and 5). It has no music synthesizer (FM).
- **BIOS:** all graphics cards work with it. Windows XP has no driver of its own for the Virtio card, so
  it only gets a simple picture there.
- **Screen:** Linux can follow the size of the window, and so can Windows with AetherVM Tools.
  The View menu decides whether a small picture is stretched. Ctrl+Alt+Enter switches to full screen.
- **Shortcuts:** Alt+Tab, the Windows key and the like go to the machine while its window is in front.
  "Windows shortcuts go to the machine" in the Input menu turns that off. Click outside the window to
  leave it. Windows always keeps Ctrl+Alt+Delete, which the Input menu can send.
- **AetherVM Tools for Windows (new):** shares copied text with the machine in both directions. Choose
  "Insert AetherVM Tools" in the Devices menu, then open the disc in the machine and confirm. Text goes
  to the machine when you click into its window, and comes back when you copy something there. "Share
  copied text" in the Devices menu turns it off. Files and folders that you drag into the window are put
  on the machine's desktop. A small card in the corner shows how far that is and can stop it, and you
  can go on working in the machine meanwhile. The other direction does not work yet. The
  machine's screen follows the size of the window: it takes the largest size that fits and that its
  graphics driver offers, and the window then fits itself to that.
  In Windows Vista and newer with VMware's graphics driver, it gets exactly the window's size (tested in
  Vista and 11). In older versions of Windows, that needs VMware's own Tools in the machine too, and is
  untested. AetherVM Tools needs a start with the firmware or BIOS. It is made for Windows 95 and newer,
  but has only been tested in Windows Vista so far, apart from the screen's size.
- **Shared folder for Windows (new):** choose a folder under Sharing in the machine's settings, and
  AetherVM Tools connects it as a network drive, such as Z:. Both sides see each other's changes. "Read
  only" keeps the machine from changing anything. The machine reaches nothing outside the folder, and
  both settings can change while it runs. It is made for Windows XP and newer and uses Windows' own
  client for web folders (WebDAV), which the installer of AetherVM Tools switches on. Programs that run
  as administrator do not see the drive. Files up to 4 GB. So far it has been
  tested in Windows Vista.
- **Shared folder for Linux (new):** the same setting works without any tools, as Linux has a driver
  for it (9P). With a folder chosen before the start, it appears in `/mnt/shared` by itself: with the
  fast start in most Debian and Ubuntu relatives, and with systemd 254 or newer also elsewhere and with
  the firmware. Otherwise "Open the folder in Linux" in the Devices menu shows the command for it. Both
  sides see each other's changes, and "Read only" and another folder count at once. The machine needs
  the Virtio graphics card or disk, and not the BIOS. Links cannot be created in the folder, and the few
  programs that write to files through memory (shared `mmap`) cannot do that there. Tested in Bodhi 7
  and Q4OS 6.
- **TPM 2.0 (new):** a switch under System gives a machine that starts with firmware a TPM of its own, which
  Windows 11 asks for. It is Microsoft's TPM in software, and its keys are in the file `tpm.bin` in the
  machine's folder. So it is there for compatibility and to try things such as BitLocker, and does not
  protect the keys from anyone who can read your files. Without that file, BitLocker asks for its recovery key. Snapshots and copies include it.
- **Secure Boot (new):** a switch under System lets the firmware start only systems with a signature
  that Microsoft's keys fit. It is off by default. AetherVM's switch counts, not the one in the
  firmware's own menu. It is there for compatibility: Windows' hypervisor offers no SMM, which on other
  PCs protects the keys from a system that has been taken over.
- **Nested virtualisation (new):** a switch under System lets the machine run virtual machines itself. It
  is off by default. It needs a processor and a Windows that allow it, and has only been tested with a
  tiny machine inside Linux on an AMD processor.
- **Pause:** the Machine menu stops the machine and lets it go on. Its clock is behind afterwards, until
  the system sets it from the network.
- **Without a window or screen (new):** "Run without a window" in the Machine menu hides the window, and
  the list of machines shows it again. "Unplug the screen" in the View menu takes the monitor away from
  the machine, which only works with the Virtio graphics card. Under General, **When it starts** does
  either one from the start.
- **Taking out a disk** never deletes it. Its file stays in the machine's folder.
- **Crashes:** a message appears when the system can no longer go on, or when AetherVM itself crashes.
  You can start again from there. The same goes for Android.

### Network

| Connection | Meaning |
|---|---|
| Shared with Windows | Internet through Windows. Other devices cannot reach the machine. |
| Bridged | A device of its own on your network. Needs Npcap. |
| Not connected | The adapter is there, but its cable is unplugged. |

For older systems there is also an Intel 82540EM card.

### 3D acceleration

**3D acceleration** under Display works in two ways, depending on the graphics card:

- **Virtio:** Linux draws with Vulkan through gfxstream, which needs the Android SDK's emulator.
  "Accelerate OpenGL and the desktop" needs Mesa 25.2 or newer in Linux. With an older one the screen
  stays black.
- **VMware (new):** AetherVM's own implementation of VMware's SVGA II card, drawn with Direct3D 9.
  Linux's built-in driver gives OpenGL 2.1. It has also run a Windows 11 desktop, for which Windows
  needs VMware's display driver. That driver is not part of AetherVM.

## Command line

```text
aethervm-player
aethervm-player --manager
aethervm-player --machines
aethervm-player [--cpus <n>] <vmlinuz> [initramfs] [disk.img ...]
aethervm-player [--cpus <n>] [--no-gpu] --android <system-image-dir> [data-dir]
```

| Option | Effect |
|---|---|
| *(none)* | Starts Android with its saved settings, or shows the list if there are several |
| `--manager` | Always shows the list of Androids |
| `--machines` | Shows the machines for Linux and Windows |
| `--cpus <n>` | Number of processor cores, from 1 to 16 |
| `--no-gpu` | Draws on the processor |
| `--android <dir>` | Starts a Cuttlefish or Android SDK x86_64 image from another folder |

A Linux kernel can be started directly in the console, which is handy for testing:

```powershell
cargo run --release -p aethervm-player -- images\vmlinuz-virt images\initramfs-virt images\disk.img
```

## Where things are kept

| Path | Contents |
|---|---|
| `images/cuttlefish/image` | The Android image, which is never changed |
| `images/cuttlefish/data` | The main Android: its disk, `settings.txt`, `logcat.txt` and key layouts in `keys` |
| `images/cuttlefish/androids/<n>` | Further Androids |
| `images/machines/<n>` | One Linux or Windows machine: `machine.txt`, `disk.img`, `log.txt` |
| `snapshots` and `layers` in any of these folders | Its snapshots, and the frozen parts of its disk. `disk.img` is useless without `layers`. |

To back up an Android or a machine, shut it down and copy its folder.

## How it works

Each running Android or machine is a process of its own. The Windows Hypervisor Platform runs the
guest's code on the real processor. When the guest touches a device, control returns to AetherVM, which
plays the part of that device.

```mermaid
flowchart TD
    A[AetherVM.exe] --> P[aethervm-player.exe]
    M[AetherVMManager.exe] --> P
    P --> C["aethervm-core<br>processors, memory, devices"]
    C --> H[Windows Hypervisor Platform]
    C --> G["gfxstream renderer<br>Android, Linux"]
    C --> D["Own VMware 3D<br>Linux, Windows"]
    G --> V[Graphics card]
    D --> V
```

| Package | Purpose |
|---|---|
| [`crates/aethervm-core`](crates/aethervm-core) | The virtual machine itself: processors, memory, start tables, network, sound output and all devices |
| [`crates/aethervm-vulkan`](crates/aethervm-vulkan) | A Vulkan layer that lets Linux's gfxstream driver work with Windows' graphics drivers |
| [`apps/aethervm-player`](apps/aethervm-player) | Windows, toolbars and settings, starting Android and the machines, app installing, key mapping |

### Emulated hardware

| Kind | Devices |
|---|---|
| Graphics | virtio-gpu (2D and gfxstream), VMware SVGA II, basic display, VGA |
| Disks | virtio-blk, SATA (AHCI) and IDE (PIIX3), both with hard disk and disc drive |
| Network | virtio-net, Intel 82574L, Intel 82540EM, AMD PCnet-PCI II |
| Sound | virtio-snd, USB sound card, Intel AC'97, Sound Blaster 16 |
| Input | virtio-input, PS/2 keyboard, USB tablet mouse |
| Other | virtio console and random numbers, USB controllers (xHCI, UHCI), serial port, clock, timer, interrupt controllers (I/O APIC, 8259), firmware flash |

The shared network needs no driver and no administrator rights. AetherVM contains a small router that
ends the guest's connections and continues them with ordinary Windows sockets.

## Development

Run all tests:

```powershell
cargo test
```

- Windows locks a running program. Shut AetherVM down before a release build, or build into another
  folder with `--target-dir`.
- `cargo test` does not rebuild the programs in `target\release`.
- Android's log is in `logcat.txt`, and that of a Linux or Windows machine in its `log.txt`.

### Unfinished: newer VMware graphics

The VMware card can take command buffers and share graphics memory with the guest, which DirectX 10 and
11 will need. This is off by default. To try it with a Linux machine that uses the VMware card and 3D
acceleration, add this line to its `machine.txt`:

```text
newer_vmware = on
```

It adds no new 3D features yet and has not been tried with Windows.

With `directx` instead of `on`, the guest is also told of DirectX 10 and 11. Its textures and buffers then
live in Direct3D 11, and are drawn into with the guest's own shaders. The window shows them straight
from the graphics card, without a copy through the processor.
Tessellation and compute shaders work too. Linux gets OpenGL 4.3 with a recent system (tested with q4OS 6.11) and
OpenGL 4.1 with an older one (Bodhi 7), and browsers have WebGL 2. OpenGL 4.3 needs a graphics card with DirectX
11.1. Tested on one AMD card only, and not in Windows yet. Two rare instructions for double precision are missing.

## Known limits

**Android**

- No Google Play, microphone, mobile network, Bluetooth or Wi-Fi. Android uses a wired
  connection.
- No 32-bit ARM apps. Only a few 64-bit ARM apps have been tried.
- Sound arrives about 150 ms late, because of a fixed buffer in Android's driver.
- Gamepads were only tested with simulated input.
- Graphics were only tested on one card, an AMD Radeon RX 550.

**Linux and Windows machines**

- No TPM or Secure Boot, which an unmodified Windows 11 Setup asks for.
- 3D in Windows stops at DirectX 9. It is new and has seen little testing.
- The BIOS and IDE disks are new. Windows XP can be installed, but nothing older has been tried.
- Snapshots only while shut down, as for Android. Copied text and dragged files only
  work with Windows, through AetherVM Tools, and files can only be dragged into the machine.
- At most 8 GB of memory and 16 cores for each machine.
- The shared network only has IPv4. Bridging over Wi-Fi does too.

## Roadmap

1. DirectX 10 and 11 for Windows on the VMware card. Its first two parts, command buffers and shared
   graphics memory, are done. A Direct3D 11 renderer is next.
2. TPM and Secure Boot
3. Older systems: Windows 98
4. A live shared folder, microphone and native gamepad for Android
5. A custom Android image
6. An own renderer for Android as an alternative. gfxstream stays as the stable choice.

## Other people's work

AetherVM uses these projects. This repository contains none of their files, only the changes to Teto:

- [Android Cuttlefish](https://github.com/google/android-cuttlefish), the Android image
- [gfxstream](https://github.com/google/gfxstream), the renderer, loaded from the installed Android SDK
- [Teto](https://github.com/denialwm/teto), the translator for ARM apps
- [EDK II / OVMF](https://github.com/tianocore/edk2), the firmware
- [SeaBIOS](https://www.seabios.org/), the BIOS
- [iPXE](https://ipxe.org/), network start for the Intel and AMD cards
- [Npcap](https://npcap.com/), bridged networking

Each has its own licence, which must be checked before passing any of its files on. AetherVM itself has
no licence yet. Names of products and companies belong to their owners.

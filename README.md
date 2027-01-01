# AetherVM

An Android emulator for Windows that draws with your PC's own graphics card. A second window runs
virtual machines with Linux or Windows.

AetherVM is written in Rust and is its own virtual machine monitor, not based on QEMU or VirtualBox. It
runs guests through the Windows Hypervisor Platform and emulates the devices itself.

> **Status:** early version, in active development. Android is the main focus. See
> [Known limits](#known-limits).

**[Download the newest version](https://github.com/rhuda21/AetherVM/releases/latest)**

- [Installing](#installing)
- [Android](#android)
- [Linux and Windows machines](#linux-and-windows-machines)
- [Files and backups](#files-and-backups)
- [Building it yourself](#building-it-yourself)
- [How it works](#how-it-works)
- [Known limits](#known-limits)
- [Roadmap](#roadmap)
- [Other people's work](#other-peoples-work)

## Installing

| You need | |
|---|---|
| System | 64-bit Windows 10 (version 2004) or newer. Developed and tested on Windows 11. |
| Processor | x86-64, with virtualization switched on in the PC's firmware settings |
| Memory | 16 GB is comfortable. Android takes 3 GB by default. |

Run the installer from the [download page](https://github.com/rhuda21/AetherVM/releases/latest). It is
not signed, so Windows may warn about it. It can switch on the Windows Hypervisor Platform, which needs
a restart, and offers to download:

| Download | For | From |
|---|---|---|
| Android 17 | Android | Google |
| Teto | Apps made for ARM phones | GitHub |
| gfxstream renderer | Android and Linux on the graphics card, after you accept Google's licence | Google |
| iPXE | Starting machines from the network with Intel and AMD cards | Ubuntu |

For bridged networking, also install [Npcap](https://npcap.com/).

AetherVM looks for updates once a day and asks before it installs one. Uninstalling asks before it
deletes your Androids and machines.

## Android

- Runs Android 17, several side by side if you like, each with its own settings
- Installs `.apk`, `.xapk`, `.apks` and `.apkm` files that you drop on the window. Other files go to
  Android's Downloads.
- Runs 64-bit ARM apps through a translator
- Maps keys, mouse and gamepad to touches, separately for each app. An **aim spot** lets the mouse or the
  right stick turn the camera in shooters.
- Shares copied text and files with Windows
- Turns the window when an app turns the screen
- Can report itself as another phone model, for games that unlock settings by model. This is not meant to
  get past anti-cheat systems or Google's device checks.

| Input | Action |
|---|---|
| Alt+Enter | Full screen |
| F11 / F12 | Volume down / up |
| F9 | Pause key mapping |
| Esc or right click | Back |
| Middle click | Home |

Everything else is in the toolbar beside the screen. Closing the window shuts Android down properly,
which takes a few seconds; closing it again stops it at once.

## Linux and Windows machines

Open **AetherVM Manager** and choose **New**. **Made for** picks fitting devices, and **Custom** leaves
them all to you:

| | Linux | Windows | Windows XP |
|---|---|---|---|
| Start | Fast start if possible, otherwise firmware | Firmware | BIOS |
| Disk | Virtio | SATA | IDE |
| Network card | Virtio | Intel 82574L | AMD PCnet |
| Graphics card | Virtio | Basic | Basic (VGA) |
| Sound card | Virtio | USB | USB |

### Starting

- **Fast start** loads the Linux kernel itself, in a few seconds. It needs an ext2, ext3 or ext4 disk
  without encryption or LVM.
- **Firmware** (UEFI) is for 64-bit systems, **BIOS** for 32-bit and older ones. Both can start from a
  disc, a disk or the network (PXE).
- **TPM 2.0** and **Secure Boot** are switches under System, for machines that start with firmware. Both
  are there for compatibility and protect less than on a real PC: the TPM's keys are in `tpm.bin` in the
  machine's folder, readable for anyone who can read your files. Have BitLocker's recovery key ready
  before you change either.
- **When it starts**, under General, can hide the window or unplug the screen.

### Graphics

| Card | 3D in Linux | 3D in Windows |
|---|---|---|
| Virtio | Vulkan, with the gfxstream renderer. **Accelerate OpenGL and the desktop** needs Mesa 25.2 or newer in Linux; with an older one the screen stays black. | No |
| VMware | OpenGL 2.1, without further files | DirectX 9, with VMware's own display driver, which is not part of AetherVM |
| Basic | No | No |

DirectX 10 and 11 on the VMware card are still being tested. They also give Linux up to OpenGL 4.3. To
try them, turn on 3D acceleration, shut the machine down and add this line to its `machine.txt`:

```text
newer_vmware = directx
```

### Sharing with the machine

| | Windows | Linux |
|---|---|---|
| Needs | AetherVM Tools: **Devices > Insert AetherVM Tools**, then open the disc in the machine | Nothing |
| Copied text | Both directions | No |
| Dragging files in | To the desktop | No |
| Shared folder | A network drive, Windows XP and newer, files up to 4 GB | `/mnt/shared`, or the command from **Devices > Open the folder in Linux** |
| Screen follows the window | Yes. Exactly the window's size in Vista and newer with VMware's display driver, otherwise the closest one. | Yes |

AetherVM Tools is made for Windows 95 and newer. Apart from the screen's size, which was also tested in
Windows 11, it has only been tested in Vista. Linux's shared folder needs the Virtio graphics card or
disk, and no BIOS.

### Devices

- **Network:** up to four adapters, each shared with Windows or bridged to your network as a device of its
  own. They can be changed while the machine runs.
- **USB:** Windows 7 and Vista have no driver for USB 3.0. Choose USB 1.1 for them if they start with the
  firmware.
- **Real USB devices:** with USB 3.0 and [usbipd-win](https://github.com/dorssel/usbipd-win), the Devices
  menu gives one USB device of your PC to the machine, such as a stick. Webcams and headsets do not work
  yet.
- **Older sound cards:** Intel AC'97 for Windows 2000 and XP, Sound Blaster 16 for even older systems.
- **Nested virtualisation** lets a machine run others inside. It has hardly been tested.
- **Shortcuts** such as Alt+Tab go to the machine while its window is in front. The Input menu turns that
  off, and can send Ctrl+Alt+Delete.

## Files and backups

Everything is in the `images` folder beside the programs:

| Path | Contents |
|---|---|
| `cuttlefish/data` | The main Android, with its settings and key layouts |
| `cuttlefish/androids/<n>` | Further Androids |
| `machines/<n>` | One Linux or Windows machine, with its settings in `machine.txt` and its `log.txt` |
| `snapshots` and `layers` in these folders | Snapshots, and the frozen parts of the disk |

**To keep machines elsewhere**, click the folder button at the bottom of AetherVM Manager. New machines and
copies then go there. **More > Move** takes an existing machine to another folder or drive, with its
snapshots. The system in it does not notice, as its network address and ID stay the same. On drives that
are not NTFS, disks take their full size and snapshots may not fit.

**To back up** an Android or a machine, shut it down and copy its whole folder. `disk.img` is useless
without `layers`.

**Snapshots** keep the disk and the settings, without copying the disk. Shut the machine or Android down,
then choose **Snapshots** in its menu in the list. Going back loses what changed since the last one.

## Building it yourself

You need [Rust](https://rustup.rs/) (stable, MSVC toolchain) with the Visual Studio C++ build tools, and
the Windows Hypervisor Platform. To switch that on, run this as administrator, then restart:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
```

Build the whole workspace, not a single package:

```powershell
cargo build --release
```

The programs are then in `target\release`: `AetherVM.exe` for Android, `AetherVMManager.exe` for the other
machines, and `aethervm-player.exe`, which is behind both and has a console.

### Add the images

The `images` folder is not in Git, as its files are large and belong to other projects:

| Folder | Files | For |
|---|---|---|
| `images/cuttlefish/image` | An unpacked Cuttlefish image | Android |
| `images/cuttlefish/translator` | An unpacked build of Teto | ARM apps |
| `images/firmware` | `aethervm-uefi.fd`, `OVMF_VARS_4M.fd`, `OVMF_VARS_4M.ms.fd` | Firmware and Secure Boot |
| | `aethervm_tpm.dll` | TPM 2.0 |
| | `bios-256k.bin`, `vgabios-stdvga.bin`, `vgabios-vmware.bin`, `vgabios-virtio.bin` | BIOS |
| | `efi-e1000e.rom`, `efi-e1000.rom`, `efi-pcnet.rom` | Network start with Intel and AMD cards |

- **Android:** unpack `aosp_cf_x86_64_only_phone-img-17174557.zip` from
  [Android's build server](https://ci.android.com/builds/submitted/17174557/aosp_cf_x86_64_only_phone-userdebug/latest).
  Other builds may need changes in AetherVM.
- **Teto:** take one of [its builds](https://denialwm.github.io/droidloom/teto/), so that `system` lies
  directly in `translator`. The [translator](translator/README.md) folder has our changes that make it
  faster. The installer does not use them yet.
- **Renderer:** comes with the Android SDK's emulator. AetherVM looks in `sdk` beside its programs,
  `ANDROID_HOME`, `ANDROID_SDK_ROOT`, `%LOCALAPPDATA%\Android\Sdk` and `\Android\Sdk` on every drive.
  Without it, Android draws on the processor, which is much slower.
- **Firmware:** `wsl -d Ubuntu -- bash firmware/build.sh` makes `aethervm-uefi.fd` in Ubuntu 24.04. The
  other files come from Ubuntu's packages `ovmf`, `seabios` and `ipxe-qemu`.
- **TPM:** `crates\aethervm-tpm\build.ps1` builds it. This needs a Perl for Windows, such as
  [Strawberry Perl](https://strawberryperl.com).

### Test

```powershell
cargo test
```

Windows locks running programs, so shut AetherVM down before a release build, or use another
`--target-dir`.

### Make a release

Raise the `version` in `apps\aethervm-player\Cargo.toml`, install
[Inno Setup 6.7](https://jrsoftware.org/isinfo.php) and run:

```powershell
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

Attach both files from `target\installer`, the setup and `update.txt`, to a new release on GitHub. Drafts
and pre-releases do not count as updates.

### Command line

| `aethervm-player` with | Effect |
|---|---|
| *(nothing)* | Starts Android, or shows the list if there are several |
| `--manager` | Always shows the list of Androids |
| `--machines` | Shows the Linux and Windows machines |
| `[--cpus <n>] [--no-gpu] --android <image folder> [data folder]` | Starts another Android image. `--no-gpu` draws on the processor. |
| `[--cpus <n>] <vmlinuz> [initramfs] [disk.img ...]` | Starts a Linux kernel in the console |

## How it works

Each running Android or machine is a process of its own. Windows' hypervisor runs the guest's code on the
real processor. When the guest touches a device, control returns to AetherVM, which plays the part of that
device.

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

| Folder | Purpose |
|---|---|
| [`crates/aethervm-core`](crates/aethervm-core) | The virtual machine: processors, memory, network, sound and all devices |
| [`crates/aethervm-vulkan`](crates/aethervm-vulkan) | A Vulkan layer between Linux's gfxstream driver and Windows' graphics drivers |
| [`crates/aethervm-tpm`](crates/aethervm-tpm) | Microsoft's TPM 2.0 as a library |
| [`apps/aethervm-player`](apps/aethervm-player) | Windows, settings, starting Android and the machines, key mapping |
| [`firmware`](firmware), [`installer`](installer), [`translator`](translator) | Scripts for the firmware, the installer and a faster Teto |

**Emulated hardware**

| Kind | Devices |
|---|---|
| Graphics | virtio-gpu, VMware SVGA II, basic display, VGA |
| Disks | virtio-blk, SATA (AHCI), IDE (PIIX3) |
| Network | virtio-net, Intel 82574L, Intel 82540EM, AMD PCnet-PCI II |
| Sound | virtio-snd, USB, Intel AC'97, Sound Blaster 16 |
| Input | virtio-input, PS/2 keyboard, USB tablet mouse |
| Other | USB controllers (xHCI, UHCI), TPM 2.0, virtio console, random numbers and shared folder, serial port, firmware flash |

## Known limits

**Android**

- No Google Play, microphone, Wi-Fi, Bluetooth or mobile network. The internet works through a wired
  connection.
- No 32-bit ARM apps, and only a few 64-bit ones have been tried.
- Sound arrives about 150 ms late.
- Gamepads were only tested with simulated input.

**Linux and Windows machines**

- At most 8 GB of memory and 16 cores each
- Windows XP is the oldest system that has been installed.
- Files can only be dragged into a machine, not out.
- The TPM has not been tried with BitLocker, and Secure Boot not with an installed Windows.
- The shared network, and bridging over Wi-Fi, only have IPv4.

Graphics were only tested on one card, an AMD Radeon RX 550.

## Roadmap

1. DirectX 10 and 11 for Windows machines without editing a file
2. Our faster Teto in the installer
3. Dragging files out of machines
4. Older systems: Windows 98
5. A live shared folder and a microphone for Android
6. A custom Android image
7. An own renderer for Android beside gfxstream

## Other people's work

AetherVM uses these projects:

- [Android Cuttlefish](https://github.com/google/android-cuttlefish), the Android image
- [gfxstream](https://github.com/google/gfxstream), the renderer
- [Teto](https://github.com/denialwm/teto), the translator for ARM apps
- [EDK II / OVMF](https://github.com/tianocore/edk2), the firmware
- [SeaBIOS](https://www.seabios.org/), the BIOS
- [iPXE](https://ipxe.org/), network start
- [Microsoft's TPM 2.0](https://github.com/microsoft/ms-tpm-20-ref) and
  [OpenSSL](https://www.openssl.org/), the TPM
- [Npcap](https://npcap.com/) and [usbipd-win](https://github.com/dorssel/usbipd-win), if you install them

Each has its own licence. For those in the installer, the licences are in `images\firmware` beside the
programs. AetherVM itself has no licence yet. Names of products and companies belong to their owners.

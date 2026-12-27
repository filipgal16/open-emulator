# Our own emulator: the plan

Today Android runs in Google's emulator, and our app shows its picture. This is the plan for
replacing it with one of our own, written from the ground up in this repository.

Written 22 December 2026, from research into each part and from measurements on the development PC
(Ryzen 7 6800H, RTX 3060, Windows 11).

## What "ours" means

An emulator is two things: the **machine** (a virtual PC) and the **Android** that runs in it.

- **The machine is ours, all of it.** The virtual processor loop, memory, disks, network, touch
  screen, sound and snapshots are our Rust code in `crates/oe-vmm` and `crates/oe-whp`.
- **Two things under it are not worth rewriting.** Windows runs the virtual processor (the Windows
  Hypervisor Platform, as today). Google's open-source `gfxstream` (Apache-2.0) turns Android's
  drawing commands into the PC's; it is what Google's own emulator uses, and we build it ourselves.
- **Android stays Google's image at first**, the one the app already downloads and builds our ROM
  from. Our own Android, built from source, is a separate step that comes last (milestone 9).

## What it gives

- **Nothing of Google's emulator to download, agree to or work around.** An engine we may ship in our
  installer, brand and sell.
- **Faults we can fix.** The snapshot that loses an interrupt, the limit of six cores, the window that
  cannot change its size: each one is a workaround in our code today.
- **Android's picture as part of our window.** Today every frame is copied out of the graphics card,
  through a network socket and back: up to 885 MB a second at 60 frames. Ours stays on the card.

## What it does not give

- **ARM games still need a translator.** Google's is in the Google APIs image, and stays there. No open
  one exists: AOSP's `berberis` translates RISC-V only. The one on sale is Intel's (Bridge Technology).
- **Google Play still needs Google's image,** or an agreement with Google.
- **It will not be faster than Google's emulator for a long time.** Both use the same Windows
  hypervisor. The gain is in starts, input and picture, and only once milestones 4 to 7 are done.

---

## What we know

### Which Android it runs first: 14, not 11

We booted both of Google's images and listed what they talk to (`emulator-data/engine-lab/census`).

| | Android 14 (`google_apis`) | Android 11 (`default`) |
|---|---|---|
| Kernel | 6.1.23, Android's common kernel; drivers are modules | 5.4.86, the same kind |
| Disk, network, touch, keyboard, random numbers | Standard `virtio` | Standard `virtio` |
| Sound | `virtio-snd` | An Intel HD Audio card |
| Picture | Google's own "goldfish" pipe by default. The image also holds a `virtio-gpu` driver and a graphics library that can draw through it | The same, with an older library |
| Sensors, battery, phone, clipboard, camera | Goldfish devices | Goldfish devices |
| How it takes its settings | `androidboot.*`, appended to the ramdisk ("bootconfig") | Kernel command line |
| Runs ARM apps | 64-bit ones (`libndk_translation`); no 32-bit apps of any kind | No |

So: **Android 14 first, `virtio` for everything that is used often, and one small goldfish pipe.**

- `virtio` is a standard, and Google's next emulator (preview, for Android 17 images) moves to it too.
- The pipe cannot be left out while the image is Google's: every program that draws asks it for a number
  (`GLProcessPipe`), and every buffer for a picture opens it (`refcount`). It is a simple device: a
  program in Android opens a named channel, and our side answers.
- Android 14's other services, the sensors among them, call us over `vsock` instead. The sensor service
  stops if nobody answers.
- Android 11 is what the app installs by default today, and the only one here with the Play Store. It has
  to run too, or be replaced, before Google's emulator can go (milestone 6).

### What an exit costs

Whenever Android touches a device, the processor leaves the guest and wakes our program. Measured here:

| | |
|---|---|
| Android reads or writes a device register, and our code answers | about 20 µs |
| Android rings a "doorbell" that Windows handles by itself | about 3 µs |

At 60 frames a second a frame has 16.7 ms, so a few hundred register accesses per frame would eat it.
Three rules follow:

1. Every device that is used often is `virtio`, which works through shared memory.
2. "Look, there is work" goes through a doorbell, never through a register.
3. Interrupt controllers and timers that run all the time stay inside Windows (its virtual APIC).

### Why snapshots hang today

Google's emulator saves the interrupt controller but not the interrupt that is on its way into the
processor. We save both together: stop every processor first, then save its pending event, its pending
interruption and its interrupt shadow along with the APIC.

---

## The design

```text
 open-emulator.exe  (the app)              open-vmm.exe  (one per Android)
 ┌─────────────────────────────┐           ┌──────────────────────────────────────────┐
 │ iced window                 │  control  │ machine: memory, processors, boot        │
 │ Android's picture           │◄─────────►│ PC parts: clock, serial port, interrupts │
 │ key mapping, macros, store  │ named pipe│ virtio: disk, net, vsock, input, sound   │
 │ oe-engine: AndroidEngine    │           │ drawing ─► gfxstream ─► graphics card    │
 └─────────────────────────────┘◄──────────┤                                          │
          shared texture                   └─────────────────┬────────────────────────┘
          adb on 127.0.0.1                    oe-whp: Windows Hypervisor Platform
```

- **Its own process.** As today, closing the app leaves Android running, and a crash of one does not
  take the other with it. More than one Android means more than one process.
- **`oe-whp`**, new: safe Rust over the Windows Hypervisor Platform, and nothing else. It is the second
  crate allowed to call Windows directly, after `oe-win`.
- **`oe-vmm`**, rebuilt: the machine and its devices. The devices are plain Rust with no Windows in
  them, so CI tests them on Windows and Linux without a hypervisor. The old contents (a toy 16-bit
  interpreter, a KVM backend and their C-style command line) go.
- **Boot:** straight into the kernel, no BIOS. We write the ACPI tables, the memory map and the boot
  settings that Google's emulator writes today.
- **Time:** we answer as a KVM host does, so the kernel reads its clock from a shared page (`kvmclock`)
  instead of measuring it. Its frequency is then exact and reading it costs no exit.
- **Disks:** Google's images stay read-only. Android writes only to partitions of its own, which are
  sparse files of ours: they take the space of what is in them. (The plan had an overlay over Google's
  images here. Android never writes to those, so there is none.)
- **Network:** a translator in our process, with no driver to install.
- **adb:** over `vsock`, offered on an odd local port from 5555 to 5585. adb looks there by itself and
  names it after the port below (5555 is `emulator-5554`), so the store, installs and settings keep
  working unchanged.
- **Input:** a touch screen with ten fingers and a keyboard, named as the emulator names them, so that
  Android's own settings files for them apply. A second keyboard has what those files leave out.
- **Picture:** Android writes its drawing commands into memory it shares with `gfxstream`, through
  Google's shared-memory device, which we write. The picture is first copied once on the graphics card into a
  texture both processes can open; directly shared later. Changing the window's size should
  change the virtual screen itself. Google's image does not listen for that as shipped, so today's
  `wm size` and cropping stay until it does.
- **Snapshots:** memory is a file from the start, so saving writes only the rest, and starting maps
  the file and reads pages as Android touches them.

### What we write and what we take

| Part | Choice | Why |
|---|---|---|
| Hypervisor layer, boot, PC parts, PCI, virtio | Write | Small, and the heart of it. Microsoft's OpenVMM (MIT) and Google's crosvm (BSD-3) are the references to read |
| Android's drawing commands | `gfxstream`, Apache-2.0, built by us | Years of work, and it is what the image speaks |
| OpenGL and Vulkan on Windows | The PC's drivers, ANGLE (BSD-3) as a fallback | ANGLE through Vulkan: its Direct3D 11 half stops at OpenGL ES 3.0, and we need 3.1. Untested here |
| Network translator | Write (done: `net` in `oe-vmm`) | `libslirp` would bring an LGPL library with it |
| QEMU, VirtualBox, Google's emulator | Read how they behave, copy nothing | GPL |

Taking a whole VMM instead was considered. OpenVMM has no graphics, touch or sound and is aimed at
servers. crosvm has the right devices, but its Windows support is not tested in public.

---

## Milestones

Each one ends in something that can be run, is pushed on its own, and leaves the app on Google's
emulator until milestone 8.

### 1. The machine boots Linux (done, 22 December 2026)

- **What:** `oe-whp`; guest memory; processors on their own threads; serial port, interrupt
  controller, timers, clock; ACPI; loading a kernel and ramdisk.
- **Done when** Google's unmodified Android 14 kernel boots on four processors, finds all of them,
  keeps the right time, and starts a program of ours that prints to the serial port and turns the
  machine off.
- **Result:** it does, with one to sixteen processors, 60 starts out of 60, about a second each.

### 2. Android starts (done, 22 December 2026)

- **What:** PCI with message interrupts; `virtio` disk, console, random numbers; an empty file system
  for the user's data; Android's boot settings.
- **Done when** Android 14's own `init` mounts its partitions and starts its services, from the image
  as Google ships it, and what it writes is still there after a restart.
- **Result:** it does, also when the restart is a power cut. The display service starts after 5.4
  seconds and stops there for want of a display. The user's partition writes 217 MB/s, encrypted.

### 3. We can talk to it (done, 22 December 2026)

- **What:** `virtio` vsock and the bridge to adb; `virtio` network and the translator.
- **Done when** `adb shell` and `adb push` work, and a transfer over the network device runs at no less
  than 50 MB/s. (Installing an app has to wait: Android starts its package manager only once it has a
  display.)
- **Result:** adb answers 6.4 seconds after the start, pushes 172 MB/s and pulls 356 MB/s. Over the
  network device, Android takes 430 MB/s from this PC and sends it 700 MB/s. Not there yet: IPv6.

### 4. It has a picture (done, 22 December 2026)

- **What:** the goldfish pipe, the shared-memory device and the fence device beside it; answers for the
  sensor service; `gfxstream` behind the picture; first through the copy that Google's emulator already put
  on the development PC, then through our own build.
- **Done when** Android reaches its home screen, `sys.boot_completed` is 1, the picture matches what
  Android itself captures, `adb install` installs an app, and Android downloads a 1 GB file.
- **Result:** all of it. The home screen is there after 21 seconds, 50 on the very first start, with OpenGL
  ES 3.1 on the PC's own graphics card. Our picture is the one Android takes of itself, to the last bit. Android is
  online: the image joins a Wi-Fi by itself if there is one, so we play the access point. 1 GB came in at
  64 MB/s and undamaged. At rest it all takes a tenth of one processor.
- **How it draws:** through shared memory (`androidboot.hardware.gltransport=asg`), not through
  `virtio-gpu`: the image has no picture memory for that. The library's plain C interface serves it: a
  question and its answer take 17 µs, against 290 µs through the pipe.
- **Reading a finished picture** takes 2 ms if it may be the one before the newest, and 9 ms if it must be the
  newest. So while things move we take the first kind, and when they stop, the second.
- **Left for later:** our own build of `gfxstream`. The parts we need that are only on its C++ side (shared
  pixels, fences, freeing a picture, the screen) are found in Google's copy by their place in a table; our
  build will export them. Installing 160 MB over adb takes 16 seconds, which is too long (solved since).
- **Still open:**
  1. Can memory from the graphics driver be mapped into the guest? Vulkan needs it.
  2. Can `gfxstream` save and restore a running app's pictures on that path? It can: see milestone 7.
  3. Can the screen change its size while Android runs?

### 5. It works in the app (done, 24 December 2026)

- **What:** a second `AndroidEngine` behind a setting; picture, touch and keys over our own channel;
  the window's size.
- **Done when** key mapping, macros, the store and installs work on it, and a touch shows on screen
  within 50 ms.
- **Result:** all of it, with Android 14, behind the switch "open-emulator's own engine" in Settings. A phone on
  it starts in 14 seconds, 25 the first time. From a press in the app to the new picture in the app it takes
  20 ms in the middle and 46 at most, of 30. Closing the app leaves Android running, and it is found again.
- **A lesson about milestone 4:** Android showed no text at all, and "our picture is the one Android takes of
  itself" did not tell, because both lacked it. Letters reach `gfxstream` through the guest's ordinary memory,
  where we did not look. The test now opens Settings and looks for the text too.
- **The window's size:** Android is told a size within its square panel, as on Google's emulator. The panel's own
  size cannot change while it runs.
- **Left for later:** Polish letters and others that a US keyboard does not have. (Large installs took far too long then.
  They do not any more: see milestone 8.)

### 6. It is complete

- **What:** sound; the pipe's other channels: battery, rotation sensor, clipboard with Windows, phone
  and location stubs. Then Android 11: its Intel sound card, its older pipe, its settings on the command
  line; or, if the owner decides so, Android 14 in its place and a way to carry people's data over.
- **Done when** a list of twenty popular apps and games behaves as on Google's emulator, and every
  Android version the app offers runs on ours.
- **So far (25 December 2026):** everything but the list of apps. Sound, videos, the shared clipboard, the time
  zone, key mapping and macros work, and so do all five Androids that the app offers. An app that needs a camera
  finds one with a test picture. Twenty popular apps need a Google account in the Store, which only the owner can
  sign in to.

### 7. It starts at once

- **What:** saving and restoring everything; the first boot done during setup.
- **Done when** a start from the saved state takes 5 s or less, and 1,000 saves under load come back
  without one hang.
- **Result (25 December 2026):** Stop saves Android in about 2 seconds, and Start shows it 2 seconds later as it
  was, also in the middle of a 3D game. A small Linux with all its processors busy came back 1,000 times in a row
  without a hang, and Android under load more than 100 times. A thousand times with Android would write more than a
  terabyte to the disk, so that was left out.
- **What it rests on:** the saved state is good for one start, on the same PC, with the same settings, files and
  graphics driver. Whatever does not fit or is damaged leads to an ordinary start. A machine that cannot be saved
  (full disk, a program that does not stop drawing) goes on, and Android is shut down the ordinary way instead.
- **Drawing was the hard part.** Google's library saves pictures and contexts, but forgets a good deal of what
  OpenGL ES programs have set, and crashes with NVIDIA's driver on things that any app may do. A layer of ours
  before and behind it remembers and says it again (`oe-gfxstream`). It was tested with 125 small drawings in
  Chrome and with programs of our own.
- **What is still lost:** what a program has drawn into a renderbuffer or a multisampled texture and shows only
  later; a buffer that it has deleted but still draws from; and at most one half-drawn picture of a window. Network
  connections end, and apps are told so at once.
- **In the app:** beside "Start device" there is "Restart Android", for an app that is stuck where it was left.

### 8. It is fast, and it is the default

- **What:** frames shared without a copy, tuning against real games.
- **Done when** an ARM Unity game holds 60 frames a second as it does on Google's emulator, on an
  Intel, an AMD and an NVIDIA graphics card. Then new installs get our engine and the emulator is no
  longer downloaded. The old one stays selectable for one release.
- **The steps** (26 December 2026: 1, 2 and 4 are done):
  1. **Measure** (done). The same Android 14 and the same scenes on Google's emulator and on ours, on the development
     PC. "Processors" is in percent of a single one, for the machine and the app together.

     | | Google's | ours |
     |---|---|---|
     | Processors, Android at rest | 35 | 4 |
     | Processors, scrolling through a list | 295 | 84 |
     | Processors, a web page with 1,000 cubes in 3D | 380 | 156 |
     | Processors, a film | 102 | 53 |
     | Processors, a Unity game for ARM at its 30 pictures a second | 177 | 80 |
     | Watts of the PC's processor, at rest | 17.9 | 9.5 |
     | Settings, Chrome are open after | 625, 583 ms | 292, 316 ms |
     | From a press to the new picture | 27 ms | 14 ms |
     | A file to Android, and back | 75, 102 MB/s | 170, 397 MB/s |
     | Installing that game, 2.8 GB | 51 s | 36 s |

     More doorbells are not worth it: waking the drawing threads makes a processor stop 800 to 1,300 times a second, and
     that costs 1 to 1.5 % of a single one.
  2. **Fewer copies** (done). A picture was copied four times on its way from the graphics card back to the graphics card.
     For an upright phone that was 46 MB, because Android draws on a square panel, and the app's window waited for the
     last copy. Two of the four went without a new library.
  3. **Our own build of `gfxstream`,** at first with nothing changed. It needs a Clang compiler, and ANGLE's shader
     translator, which the public build leaves out: without it no app draws anything.
  4. **Pictures that stay on the graphics card** (done, with Google's library). OpenGL draws each picture into a Direct3D 11
     texture that only the machine has, the card copies it into one of five that have names, and the app opens those with
     Direct3D 12. It chooses that instead of Vulkan when our engine is switched on. Against the way through memory this
     saves 1.1 watts in the processor and 3.5 in the graphics card. Before the first picture, the machine draws four
     coloured corners and looks whether Direct3D sees them. Where that or anything else fails, pictures go through memory
     as before. So far this ran on an NVIDIA card only.
  5. **Saving, repaired at the root.** What the library forgets is added in the library. Most of our layer around it
     can go then, and so can the places in Google's copy that it looks for.
  6. **Films** could be decoded by the PC and not by Android. Not now: they cost half of what they cost on Google's
     emulator, where the PC does decode them.

### 9. The Android is ours too

- **What:** Track B of the openemu OS plan (branch `claude/openemu-os-phase1`): our image from
  Android's source, for this machine. Needs a rented Linux machine (400 GB of disk, 64 GB of memory).
- **Done when** the app runs with nothing downloaded from Google.

Milestones 1 to 3 are well understood. 4, 7 and 8 carry the risk. 6 is long.

---

## Risks

| Risk | What we do about it |
|---|---|
| Saving Android's pictures: Google's own emulator sometimes comes back with black ones | Solved in milestone 7 with a layer of ours around Google's library. Our own build of it (milestone 8) can close the last gaps |
| Laptops with two graphics cards: `gfxstream` and the app pick different ones | Choose the card once and tell both |
| Windows 10 lacks newer hypervisor calls | Use only what version 20H2 has, or check at start and fall back |
| Games that refuse emulators | No worse than today. The device identities carry over |
| Antivirus programs distrust a new, unsigned hypervisor program | Same answer as for the app: a signing certificate |
| It takes over everything else | Google's emulator stays the default until milestone 8, and every milestone is usable alone |

## How it is tested

- **Devices** have unit tests with no hypervisor. They run in CI on Windows and Linux.
- **The machine** has tests that boot a small guest and the real kernel. They need the hypervisor and
  Google's image, so they skip themselves where either is missing, and run on the development PC.
- **Every later milestone** adds its own measurement to `cargo xtask bench`, next to the numbers of
  Google's emulator on the same PC.

## Decisions that are not engineering's

1. **ARM games in a product that is sold.** Ask Intel what Bridge Technology costs and whether it runs
   on AMD. It decides whether milestone 9 can carry ARM games.
2. **Google's image under our engine.** The licence allows its use "solely to develop applications"
   (3.1) and forbids modifying it (3.4). That question exists today and this plan does not remove it
   before milestone 9. Ask a lawyer before selling.
3. **Android 11 or 14 as the default** (milestone 6). 14 needs fewer devices from us and runs ARM apps,
   but has no 32-bit apps and, in the image we use, no Play Store.
4. **The Linux machine for milestone 9.**

# open-emulator: Documentation

The complete reference. [`README.md`](README.md) is the short version; this is everything.

---

## Contents

- [What this is](#what-this-is)
- [Architecture](#architecture)
- [Installing](#installing)
- [The app](#the-app)
- [The Android runtime](#the-android-runtime)
- [The ROM](#the-rom)
- [open-vmm](#open-vmm)
- [Building from source](#building-from-source)
- [Packaging and shipping](#packaging-and-shipping)
- [Licensing and monetization](#licensing-and-monetization)
- [Configuration reference](#configuration-reference)
- [Repository layout](#repository-layout)
- [Testing](#testing)
- [Troubleshooting](#troubleshooting)

---

## What this is

open-emulator runs a real Android guest on a Windows PC and puts a consumer-grade GUI in front of
it. It is aimed at the same job LDPlayer and BlueStacks do: install an Android app on your desktop
and use it, with the difference that the runtime is assembled from parts you can inspect, and the
project is working toward a stack it can ship commercially.

Three layers:

1. **The app** (`crates/oe-ui`, `oe-core`, `oe-store`), a native Rust GUI built with iced: the
   emulator's window embedded in ours, an app library, a three-source store, a device-wide account,
   settings, and a Windows installer.
2. **The Android runtime** (`crates/oe-engine`, `oe-win`, `oe-formats`, and the data in `android/`),
   which is Google's SDK emulator driven natively on Windows, with our own ROM built from Google's stock
   image.
3. **`open-vmm`** (`crates/oe-vmm`, `oe-whp`, `oe-gfxstream`): our own virtual PC, meant to replace
   Google's emulator. The app runs Android on it, if that is switched on in Settings.

The app was an Electron/TypeScript program that drove the emulator through WSL until version 0.2.
Version 0.3.0 is a rewrite in Rust. The WSL engine was dropped; only the native Windows engine
remains.

---

## Architecture

```
  open-emulator.exe  (oe-ui: iced)
        │
        ▼
  oe-core ─ Core API + event stream: setup runner, settings, account, updater
        │
        ├─ oe-engine ─ SDK download, AVDs, adb client, guest shell, SDK engine ─► emulator.exe ─► guest
        ├─ oe-store ── Google Play listings, F-Droid, local files, installer, Play via intents, image cache
        ├─ oe-formats  ext4 · AVB · GPT · LP · build.prop · ROM builder · cpio/iso9660/initrd · zip
        └─ oe-win ──── SetParent, process lookup, UAC, registry, services, WMI, DPAPI
```

The app starts `emulator.exe` from the Android SDK as an ordinary Windows process and reparents its
GPU-rendered window into the app's window with `SetParent`. All Win32 calls live in `oe-win`, so the
other crates stay portable and testable.

The engine talks to the guest through an adb client that speaks adb's socket protocol directly.
`adb.exe` is used only to start the server and for installs and pushes. A persistent guest shell
carries taps and key events without a process spawn per input.

`oe-core` is the app without a window. The UI holds a `Core`, sends it commands and receives an event
stream, which is what lets the same logic be tested and driven without a GUI.

**Trust boundaries**

| Piece | Network access |
|---|---|
| The app | Yes; it is the only thing that fetches: the SDK, Google Play's listings, the F-Droid catalogue and APKs, icons, update checks |
| Android guest | Isolated VM; reaches the network through the emulator's NAT |

---

## Installing

### System requirements

| | |
|---|---|
| **OS** | Windows 10 or 11, x64. PCs with an ARM processor cannot run it, and setup says so before it downloads anything |
| **Virtualization** | Enabled in BIOS, and the Windows Hypervisor Platform turned on in Windows Features |
| **Disk** | About 20 GB free. Installer is small; the SDK and system image are roughly 1.1 GB to download (up to 1.9 GB for a version that includes Google software) and grow with use |
| **RAM** | 8 GB workable, 16 GB comfortable |
| **Network** | First run only; after setup the app works offline, except for the store |

No WSL, JDK or Android Studio is needed.

### The installer

`open-emulator-Setup-<version>.exe`, built with NSIS by `cargo xtask dist`. One click, per user, no
UAC prompt, installed to `%LOCALAPPDATA%\Programs\open-emulator`. It is unsigned: SmartScreen shows
*"Windows protected your PC"* and the user clicks **More info → Run anyway**. See
[`PACKAGING.md`](PACKAGING.md).

It takes over from an installed Electron version (0.2.x and older) in the same folder: it removes
that version's files and its Apps & features entry and keeps the shortcuts and the data.

### First run and the setup wizard

The setup runner (in `oe-core`) is resumable, and unattended but for one question. It works out what
the machine already has, then:

1. Checks acceleration (Windows Hypervisor Platform).
2. Shows Google's licence for the SDK pieces it has to download, taken from the list that names them,
   and waits until the user agrees to it. What was agreed to is noted in the SDK's `licenses/` folder
   the way Google's `sdkmanager` does it, by the hash of the words, so each licence is asked about
   once, and again when Google changes it. The download itself refuses to start without that note.
3. Downloads the SDK pieces (the emulator, platform tools and the system image) resumably, checking
   each against Google's published SHA digests, and extracts them.
4. Creates the AVD from `android/config/avd_config.ini` and the chosen profile and device.
5. Builds the open-emulator ROM from the stock image (see [The ROM](#the-rom)), for the profiles
   that use it.
6. Provisions: a first cold boot, guest tuning, then a snapshot so later starts are quick.

The provision step runs in the background after the download is banked, so the app is usable at
once. The Device tab shows "Starting Android" until the guest is up. Afterwards a start resumes from
the snapshot in about five seconds.

On failure the setup screen names the failed step and offers **Try again**; **Details** shows the
step list and the full log. Nothing already downloaded is fetched twice.

`OPEN_EMULATOR_SETUP=check` makes setup only check; `skip` goes straight to the app. Both avoid the
multi-gigabyte download during development.

---

## The app

### Window and tools

The title bar holds the **Device / Apps / Store / Settings** tabs, the account chip, the Android
version menu, and start and stop. While Android starts, the button gives the start up; one that was coming back from its
saved state is saved again. A tool rail beside the screen holds back, home and recents,
fullscreen, rotate, screenshot, key mapping, macros, volume and power. The key mapping and macros
buttons sit on a tile while what they control is at work.

**One at a time.** `oe-ui/src/only_one.rs`. The first open-emulator makes a named pipe whose name comes
from its folder of settings; only one program can. A second one finds it there, writes the name of the
app that it was started for (`--launch <package>`, which is what a desktop icon runs) or an empty line,
and ends when the answer is `yes`. The first one comes to the front and opens that app, starting Android
if it has to. While it is closing it answers `no`, and the new one waits for its turn, up to a minute.

**Closing.** The window asks once whether to stop Android (which saves it) or to keep it running, and can
keep the answer (`stopOnClose` in `settings.json`). Minimised, the app stops drawing and leaves Android's
pictures alone.

**When Android ends by itself**, the device state says so, with what the virtual PC gave as the reason. A
restart from Android's own power menu ends our virtual PC too, and the app starts it again. When less than
1 GB is free on the drive with Android, the title bar says that as well.

### Device

The emulator's own window, embedded. It keeps its own aspect ratio and is centred rather than
stretched: the emulator's Qt window corrects any other size, and when it does it can misplace a child
window by its parent's origin. The window is handed back to the emulator when the app closes, rather
than being destroyed with the app's window. Where there is no window to embed, the engine's screen
mirror shows the guest frame by frame instead, and clicks are sent as taps.

**Display.** `oe-core/src/display.rs`. The panel (`hw.lcd.*`) is fixed while the guest runs, so what
follows the window is the logical display: `wm size` and `wm density`, set to the pane's shape in
device pixels once it has kept its size for 250 ms, at the density that keeps the device's smallest
width in dp, between 360 and 2560 px a side and no wider than 2.4:1. SurfaceFlinger draws a display
of another shape as a band centred on the panel, so the panel is square (`square_panel` in
`oe-engine/src/sdk/avd_config.rs`: the device's long edge, capped at 1920, with the density raised to
match) and every shape spans its full width or height. Each gRPC frame is the whole panel; the core
cuts it down to the band as the UI takes it, and adds the band's offset to every touch on its way to
the emulator, which takes touches on the panel. A display left in a snapshot is read back as where
Android is. The emulator's own window gets the whole panel back.

Android shows each change itself, and badly for us: the window manager freezes the screen on a
snapshot of the old picture scaled to the new shape, so stretched, until the status bar, navigation
bar, wallpaper and apps have drawn again (up to its 2 s freeze timeout), then cross-fades. On API 30
that is 0.6 to 2.6 s. So the change command waits in the guest until SurfaceFlinger's `RotationLayer`
and `BackColorSurface` layers are gone (`SETTLED`), and `GuestDisplay::holding` is true from before
the command until then: the core hands the UI no frames meanwhile, and the last picture stays at its
own shape. The screen widget fades a frame of a new size in over the last one, in 200 ms.

Android 11 also undoes the change by itself at the end of every boot from scratch: a tenth of a
second after `sys.boot_completed` it puts the display back to its whole panel, and keeps only the
density. Cut to the band it should have had, the picture then lost its status bar and its buttons.
So the guest is asked nothing before it has booted, a second after each change it is asked where it
is, and a change it undid is made again, three times at most. An Android seen booting inside a
running emulator, restarted from its own power menu, is asked again after that boot.

A phone also turns its screen for an app that only works upright, or only lying down, and the person
turns the phone. Nobody turns a window: such an app lay on its side. So Android is told never to turn
its screen (`wm fixed-to-user-rotation`), each time it is asked where it is, and the display takes the
other shape instead, with black beside it in the pane. What the app in front asks for comes from
`WATCH`, a command that stays open in the guest: it waits for Android's own log of windows that come
to the front, then lists the windows, of which the topmost that covers the screen decides
(`asked_shape`). That takes about 0.15 s, so an app that is being started has not drawn yet and starts
in its shape. The Rotate button does the same to apps that work either way.

**Input.** Everything the app sends the guest goes through one queue in `oe-core` (`input.rs`), in
order, over a gRPC connection of its own, so input outlives the screen stream when the Device tab is
left. Touches are `sendTouch` events with an identifier per finger: the mouse is finger 0, mapped
taps take 1 to 8, movement sticks 9 and 10, and a playing macro its own range from 20 up, so all of
them can be down at once. A finger stays down at least 50 ms, so a quick key tap is still seen by a
game that reads the screen once a frame; fingers held for minutes are sent again every 60 s, before
the emulator's 120 s expiry would lift them. A press on the bars beside the picture is not a touch.

**Gamepads.** `oe-win/src/gamepad.rs` reads the PC's gamepad with XInput. `oe-core/src/gamepad.rs` gives
Android one of its own through the `hid` command that Android's own tests use: it hands the kernel the
description of a USB gamepad and its reports. It is only made while a gamepad is there, and stays still
while the app's key map uses the gamepad's buttons.

**Sharpness.** `pictureEdge` in `settings.json` limits the short side of the display to 1080 or 720 pixels
(`Size::no_sharper_than`), with the density lowered to match, so that everything keeps its size.

**Files.** `Core::send_files` pushes to `/sdcard/Download` and has Android's media index look at each one;
`Core::fetch_files` pulls the folders that hold something into `Downloads\open-emulator`.

### Key mapping

`oe-core/src/keymap.rs`. A map is a list of controls per app, keyed by package name, with places
stored as fractions of the display so a map survives another panel size:

| Control | Keys | Touches |
|---|---|---|
| Tap | Any one key | A finger down at the spot while the key is held, or taps again and again |
| Swipe | Any one key | A finger that slides from the spot in one of four directions |
| Mouse aim | Any one key, which takes and gives back the mouse | A finger that moves as the mouse does, and starts from the spot again when it has reached the edge |
| Joystick | WASD or the arrows | A finger lands on the centre, slides one frame later toward the keys held (diagonals normalised to the radius), lifts when none is; opposite keys cancel |

A key is one of the keyboard, a button of the mouse, or one of a gamepad (`PadA`, `PadLT` and so on).

The app on the screen comes from `dumpsys activity activities` (the resumed activity's package),
polled every 3 s while the Device tab shows and a map or the editor is in use. When it changes, or
the map changes, or the window loses the keyboard, every finger the map holds is lifted. Key routing
on the Device tab, first match wins: Alt+K and the other Alt shortcuts; Esc; the editor while open,
or a macro waiting for its key; a macro's F-key; a mapped key; otherwise the key types into Android. A key's release always reaches
the map, so a finger never stays down because mapping was turned off mid-press.

The editor (`oe-ui/src/mapping.rs`, `views/controls.rs`) draws the badges on a canvas over the
screen. With the editor open, a click on the screen places a new key, a drag moves one, a click
selects one; Delete removes it and any other key rebinds it. A key already used on the screen, or by
a macro, is refused with a note. Outside the editor the canvas only draws and every click goes
through to Android.

Saved in `keymaps.json`: `{ "enabled", "showOnScreen", "apps": { "<package>": [controls] } }`. A
control that does not parse is skipped rather than costing the rest of the file; an unreadable file
is kept beside it as `keymaps.json.bad`.

### Macros

`oe-core/src/macros.rs`. A recording takes in everything the user sends through the input queue
(touches as fractions of the display, keys, typed text, the rail's buttons, the wheel), each with
its time from the start; played-back input is never recorded. Stopping a recording ends it with a
lift for any finger still down, and saves the macro.

Playback replays the steps on their recorded times, through the same queue, for 1, 5, or an
unlimited number of rounds; a round lasts the recording's full length, and every finger is lifted
between rounds and when playback stops. One macro plays at a time, and none while recording. F1 to
F12 can be bound to a macro: the key starts it, and pressing it again stops it.

Saved in `macros.json`: `{ "macros": [{ "id", "name", "hotkey", "repeat" (0 = until stopped),
"lengthMs", "steps": [{ "atMs", "input" }] }] }`.

### Apps

Everything installed in the guest, from `pm list packages`. Click one to launch it.

Android only tells adb the package names. The real names and pictures come from the APKs themselves:
`oe-store/src/app_faces.rs` fetches the few parts of an APK that are needed and
`oe-formats/src/apk.rs` reads them (the manifest and drawings in Android's binary XML, and the table of
resources). What was found is kept with the image cache until the app is updated.

An app's menu stops it, opens its page in Android's settings, clears its data, uninstalls it, or puts a
shortcut on the desktop (`oe-core/src/shortcut.rs`) with the app's picture as its icon.

### Store

Three sources behind one search box. The Store opens on Google Play where Android has the Play Store,
and on F-Droid where it does not.

| Source | Where apps come from | How it installs |
|---|---|---|
| **Google Play** | Google Play's public web pages: popular apps, popular games, search and each app's page | The real Play Store app in the guest, opened at the app with a `market://` intent |
| **F-Droid** | The published `index-v2.json` catalogue, distilled and searched locally | Downloaded, verified against its SHA-256, installed over adb |
| **Local** | An `.apk`, `.xapk` or `.apks` chosen with **Install from file…** or dropped onto the window | Installed over adb |

Every wait in the Store ends: a source that cannot be reached shows why, with **Try again**.

#### Google Play

Google publishes no catalogue API, so the listings come from Google Play's own web pages, which need
no account: `play.google.com/store/apps` for popular apps, `…/apps/category/GAME` for popular games,
`…/search?q=` and `…/apps/details?id=`, all with `hl=en&gl=US`. Each page carries its data as JSON in
`AF_initDataCallback` blocks; `oe-store/src/google_play.rs` finds apps in it by their shape rather
than by position, so a reshuffled page still reads, and a page that stops carrying the data is
reported as an error rather than shown as an empty store. The front page keeps each page's 30
most-installed apps and is reused for an hour; search runs when Enter is pressed, not per keystroke.

Nothing is downloaded from Google but listings and pictures. **Install** opens the app's listing in
the real Play Store on the device, where the user presses Install, so installs, purchases and
updates are Play's own and no Google account is ever automated. The app tile reads **Installed** once
the package is on the device.

#### F-Droid

The whole catalogue is fetched once, distilled to the fields the UI renders, cached under
`%APPDATA%\open-emulator`, and refreshed with an ETag-conditional GET. Searching locally rather than
per keystroke is faster, works with the network down, and means F-Droid's servers see one
conditional request instead of one per character.

Every download is verified against the SHA-256 the index publishes for that exact APK, **before**
the file is offered to the guest. A mismatch deletes it and fails the install. An APK is executable
code: "came from the right URL" is a weaker claim than "is the artefact the catalogue published".

> Not yet done: verifying the index's *own* signature (`entry.jar` is JAR-signed and names the
> index digest). Today the index is trusted over TLS and each APK is checked against it.

#### Play in the guest

Installing from Google Play needs the `play` profile: `google_apis_playstore`, the only image with
the Play Store app. On any other version an app's page says so, and how to switch. The app does not
go by the package name: Google's other images carry a licence checker as `com.android.vending`, so it
asks whether that package can show an app's page (`market://details`).

**Play certification and device spoofing are mutually exclusive.** The Play image is certified
against its own build fingerprint. Reporting as another phone (Settings → Device identity) produces
*"device is not Play Protect certified"* and blocks sign-in. A Google Play app's page detects a
spoofed fingerprint and says so. The Play image is also a user build: `adb root` is refused on it.

#### Local files

A plain `.apk` is installed as is. For `.xapk` and `.apks` bundles the app reads the bundle's
manifest, picks the split APKs that match the guest's ABI and density, installs them together, and
pushes OBB data to where the game expects it.

#### Compatibility

Apps needing a newer API level than the guest are shown with the reason rather than hidden, so an
install never fails after a long download.

#### Images

App icons and screenshots come through an image cache in `oe-store`: https only, size-limited, and
the bytes are checked against image magic numbers before they are drawn.

### Account

One profile spanning every AVD and profile the app manages, rather than living inside one guest.

Sign-in is a ladder, each rung falling through to the next:

1. **Already signed in.** `dumpsys account` finds a `com.google` account. Accounts live in userdata
   and the provision step snapshots it, so once you have signed in, every later start comes back
   signed in.
2. **Assisted sign-in.** Opens Google's own add-account screen in the guest and offers to type the
   stored address and password into the focused field. You complete the flow, including any
   two-factor or verification step.
3. **Manual.** The flow is on screen; drive it yourself.

**This cannot silently log you into Google.** Google's sign-in is deliberately resistant to
automation. Rung 2 is autofill in the sense a password manager is: your own credential, into
Google's real UI, with every challenge left to you.

#### Where the password goes

- It is **opt-in and off by default**; rungs 1 and 3 work without it.
- It is sealed with **Windows DPAPI** for the current Windows user and stored in `account.json`. If
  sealing fails, nothing is stored; there is no fallback to plain text.
- It never goes back out to the UI. The UI asks for the *action*, not the value.
- A password stored by the Electron version (sealed with Electron's `safeStorage`) is migrated
  automatically on first run.

### Settings

- **Appearance**: light, dark, or follow Windows.
- **Device identity**: which handset the guest reports as (see [Device identities](#device-identities)).
- **Display**: Android takes the device pane's shape, at the density that keeps the phone's width in
  dp; a slider sets how large Android draws things, a choice how sharp, and a switch shows the frame rate.
- **Performance**: cores and memory, each Automatic or set by slider or typed number. Applied at the
  next start, which boots fresh once.
- **Storage**: the folder holding the SDK, AVDs, state and ROMs. Changing it moves what is there, with
  the device stopped: a rename, or on another drive a copy, after which the old files are deleted.
- **Android on this PC**: what each version takes, the way to delete one that is not in use (its image and
  its phones), and **Erase this phone**, which deletes the phone in use but nothing that was downloaded.
- **Windows Defender**: an opt-in exclusion for the emulator's folder. Real-time scanning of the
  guest's disk writes is a likely cost of the roughly 37 s cold boot against about 24 s with KVM.
  It changes a security setting, so it is applied only on an explicit action, in one elevated
  PowerShell call (one UAC prompt), and removes exactly what it added.
- **Updates**: see below.

Settings are stored in `%APPDATA%\open-emulator\settings.json`; the chosen device in `device.json`.

### Updates

The updater (`oe-core`) reads `latest.yml` from the latest GitHub release. Checks run in the
background and only report. Downloading and installing are each a button in Settings → Updates; the
download is checked against the SHA-512 in `latest.yml`; installing runs the installer silently, and
closing the app after a download installs it too. It never offers a version that is not higher than
the running one. See [`PACKAGING.md`](PACKAGING.md#how-the-app-updates-itself) for what is and is
not proven.

### Security model

- **The app fetches everything itself.** Icons, screenshots, the catalogue and APKs are all fetched
  by Rust code and verified (digest for APKs, magic bytes for images) before use.
- **Downloads are verified before they are used.** SDK components against Google's digests, APKs
  against F-Droid's, updates against `latest.yml`.
- **Secrets are sealed with DPAPI** and never written as plain text.
- **Elevation is explicit.** Two things ask Windows for permission: the Defender exclusion, started by the
  user, and turning on the Windows Hypervisor Platform.
- **Pure crates stay pure.** `oe-formats` and the devices of `oe-vmm` call no Win32 API and can be tested
  anywhere; every Win32 call is in `oe-win`, and every hypervisor call in `oe-whp`.

---

## The Android runtime

Guest bring-up for **Android 11 (API 30)**, x86_64, on Google's SDK emulator, driven natively.

### The engine

`oe-engine` owns it:

- **SDK**: download, verify and extract the emulator, platform tools and the system image; keep note
  of which of Google's licences were agreed to, and download nothing under one that was not.
- **AVDs**: create them from `android/config/avd_config.ini` plus the profile and device, and
  rewrite their config when settings change.
- **adb**: a client for adb's socket protocol (device lists, shell, port forwards, sync), with
  `adb.exe` only to start the server and for installs and pushes.
- **Guest shell**: one persistent shell for taps, keys and text.
- **Engine**: start (resuming a snapshot, or `cold`), stop, status, provision. Before a snapshot is
  restored, the engine puts back the interrupts the emulator lost when it saved it
  (`oe_formats::saved_machine`), or the guest would hang. Should one hang all the same, it is given
  two minutes to show up in adb and two more to answer there, then the snapshot is dropped and the
  guest boots from scratch.
- **Screen mirror**: the fallback when there is no window to embed.
- **Defender**: the opt-in exclusion described above.

`ANDROID_ADB_SERVER_PORT` selects a different adb server, so the app does not fight one you already
run.

### Guest profiles

`android/profiles/*.env`. Each profile gets its **own AVD name**, so switching never reuses another
profile's snapshot (which would fail to load and force a re-provision), and its own state directory.

| Profile | Menu name | System image | GMS | Play Store |
|---|---|---|---|---|
| **`openemu`** (default) | open-emulator | `default`, rebuilt by our recipe | No | No |
| **`openemu-compat`** | open-emulator Android (Google APIs) | `google_apis`, rebuilt by our recipe | Yes | No |
| **`fast`** | Fast | `system-images;android-30;default;x86_64`, as shipped | No | No |
| **`full`** | Google apps | `google_apis` | Yes | No |
| **`play`** | Play Store | `google_apis_playstore` | Yes | Yes |

The profiles without GMS drop the single biggest cold-boot saving available; most apps run fine
without it. `play` is the only image with the Play Store app. `openemu-compat` exists because
the Google APIs image carries an ARM translator, without which games that ship only ARM libraries do
not install. The images of `full` and `play` carry one too, and run 32-bit ARM apps as well, which
Android 14 no longer does.

### Device identities

`android/devices/*.env`. Stock AVD images identify as brand `Android`, model `mainline`, device
`generic`; plenty of apps treat that as an emulator and refuse to run. Presenting a real device is a
compatibility feature, not cosmetics.

| Device | Identifies as |
|---|---|
| `generic` | Stock emulator identity |
| `pixel_5` | `google/redfin/redfin:11/RQ3A.211001.001/…:user/release-keys`, 1080×2340 @ 440dpi |
| `redmi_note_11` | Xiaomi identity |

Do not combine a spoofed device with the `play` profile: a rewritten fingerprint breaks Play
certification.

### Performance

Measured on a Ryzen 7 6800H with the Windows Hypervisor Platform enabled, `fast` guest:

| | |
|---|---|
| Cold boot | about 37 s |
| Start from the snapshot | about 4.9 s |
| First-time provision | about 49 s, once |
| Download | about 1.1 GB |
| Frame pacing (embedded window, scrolling Settings) | guest 60 Hz VSYNC, no janky frames, no missed VSYNC |

The warm figure depends on Quick Boot being left to manage its own `default_boot` snapshot. Naming a
snapshot and passing it back as `-snapshot <name>` is silently ignored by the emulator, which
cold-boots instead.

A from-scratch cold boot of this image is inherently 30–37 s, so the app moves it off the critical
path: the one-time provision runs in the background after the download, while the user browses Apps
and the Store.

### Guest tuning

**Hardware profile** (`android/config/avd_config.ini`): 8 GiB `/data` and a 512 MB sdcard so real apps
fit; audio, keyboard, GPS and cameras enabled for compatibility; snapshot boot enabled.

**At runtime**: full-speed network, setup wizard pre-completed, third-party APK installs allowed,
animations reduced. APKs placed in `android/apps/` are listed in the Store, under "On this PC".

---

## The ROM

`openemu` is our own Android ROM. The app downloads Google's stock `default` (AOSP) image and builds
the ROM from it on your machine, through `oe-formats`: the ext4 editor changes the filesystem
(debloat, rebrand, our own files and wallpaper), `build.prop` is rewritten, and the images are
re-signed with AVB so `/system` boots without dm-verity restoring Google's bytes. The recipes live in
`oe-formats`; what they do and why is in [`design/openemu-rom.md`](design/openemu-rom.md).

`cargo xtask rom-build` runs the build by hand against a downloaded image, and `cargo xtask rom-check`
checks a built ROM against its recipe. `cargo xtask wallpaper <out>` renders the default wallpaper.

---

## open-vmm

`open-vmm` is our own virtual PC, being built to replace Google's emulator.
[`design/own-emulator.md`](design/own-emulator.md) is the plan and says how far it is. The app uses it
when "open-emulator's own engine" is on in Settings (`oe-engine`'s `sdk_engine/own.rs`). A phone on it is separate
from the one on Google's emulator.

- **`crates/oe-whp`** is the Windows Hypervisor Platform behind a safe interface: a partition, its memory
  and its processors.
- **`crates/oe-vmm`** is the machine: guest memory, starting a Linux kernel without firmware, ACPI tables,
  interrupt controller, clock, serial port, PCI bus and the `virtio` devices on it. Only its `machine`
  module needs the hypervisor. `android` gets one of Google's images ready: it makes the partitions Android
  writes to, and passes on the settings.
- **`crates/oe-gfxstream`** is Google's `gfxstream`, the library that turns Android's drawing commands into
  OpenGL calls on the PC, behind a safe interface.

It starts Google's images of Android 14 and Android 11, and ours made from them, with a shell of Android's on the
serial port, which is the window you start it from:

```bash
cargo run --release -p oe-vmm -- --android <image folder> --data <folder for this device> --log log.txt \
    --memory 4096 --graphics <Google's emulator's folder>
```

Without `--graphics` Android has no display, and stops where it needs one. The library comes from the copy
of Google's emulator that is on the PC, until we build our own.

or any Linux kernel:

```bash
cargo run -p oe-vmm -- --kernel <image folder>/kernel-ranchu \
    --append "8250.nr_uarts=1 console=ttyS0 panic=-1"
```

With `--adb-port 5555`, adb finds Android by itself and calls it `emulator-5554`. Only programs on this PC
reach that port, but every one of them does: Google's images for developers do not ask adb for its key,
in Google's emulator either. For an image that asks, pass yours with `--adb-key adbkey.pub`.
That is the Play Store image of Android 11. It gets the key when its phone is made, so a new key needs a new phone.

**Picture.** Android's drawing library writes its commands into memory that it shares with `gfxstream`
(`goldfish::shared`); fences (`goldfish::fences`) tell it when a picture is done. `gfxstream` draws on the
PC's graphics card and hands every finished picture back (`oe-gfxstream`'s `screen`). With
`--pictures <name>` they go into shared memory of that name, where another program finds the newest one
(`oe_win::pictures`).

**Clipboard.** With `--clipboard`, a text that is copied on one side can be pasted on the other, up to 1 MB.
Android's own `system_server` calls us for this (`services::clipboard`), because we start it with
`ro.boot.qemu`. On Windows' side a hidden window is told of changes (`oe_win::clipboard`). What a password
manager marks as private stays on the PC. Without the option, the PC's clipboard is neither read nor changed.
The app switches both this and the sound on.

**Network.** Android is on a Wi-Fi called `AndroidWifi`. Its radio exists in memory only: Google's images
have a driver for that, which sends every frame to us (`virtio::wifi`), and we play the access point
(`net::wifi`). Behind it is a router that is also this PC (10.0.2.2, so Android reaches programs that listen
on `localhost`) and a name server (10.0.2.3) that passes questions on to the PC's own. From there on they are
ordinary connections of the program (`net`). There is no phone network, from which phones learn the time zone,
so the app tells Android the PC's after each start.

**Touches and keys.** With `--control <name>` the machine has a touch screen and a keyboard, and listens on the
named pipe `\\.\pipe\<name>`, which is open to programs of the same Windows user only. An order is a line of text:
`touch 0 540 960 512` puts finger 0 on the screen (pressure 0 lifts it, and several fingers fit on a line),
`key GoBack` presses a key, `type` types a text, `state` asks which process it is and where its adb listens, and
`stop` ends it like a pulled plug. `oe-vmm`'s `control` module describes them; `oe-engine`'s `open_vmm` is the
app's side. The keyboard is called what Google's is, and Android's table for that one is a phone's: nothing for
Delete, Page Up or (on Android 11) Ctrl. So there is a second one with only those keys (`key Delete`,
`key Control+a`), which Android takes for a PC's.

**Android 11** is older than some of what we have for Android 14, so it gets something else in three places. Its
settings are on the kernel's command line. Its programs reach us, and adb reaches it, through the emulator's old
"pipe" (`goldfish::pipe`), because its Linux knows no sockets between a machine and its host. And its sound card is
an Intel one (`hda`). `android::Ready::old` is what decides.

**Services.** On a phone, some of Android's programs talk to hardware. In Google's images they call the
emulator by name, through sockets or pipes: for the sensors, the settings, the camera and more. `services`
answers them.

**Sound.** Android plays and records through a `virtio` sound card (`virtio::sound`). It gets each buffer
of samples back only when that has been played, and this sets its pace. With `--sound` they are played on
the PC's default device (`oe_win::sound`); without it, a clock takes as long over them as a speaker would.
Windows needs 40 ms of sound at hand: with less it puts in gaps and plays slower, and says nothing. We keep 60.
The microphone hears only silence.

`open-vmm --help` lists the options. `--trace` says what the guest asked for that the machine does not
have, which is where to look when a guest stops.

`cargo test -p oe-vmm` starts both: that kernel with a small program of ours, Android 14 three times, and Android
11 once. It also compares our picture with the one Android takes of itself. It looks for the images and the library
in `../emulator-data/sdk`, or takes the kernel that `OPEN_VMM_KERNEL` names and the folders that `OPEN_VMM_IMAGE`,
`OPEN_VMM_OLD_IMAGE` (Android 11) and `OPEN_VMM_GRAPHICS` name, and skips itself where one is missing or there is
no hypervisor.

---

## Building from source

Rust 1.90 or newer with the MSVC toolchain (Visual Studio Build Tools, C++ workload).

```bash
cargo build --release -p oe-ui -p oe-vmm     # target/release/open-emulator.exe and open-vmm.exe
cargo run --release -p oe-ui
cargo test --workspace
cargo xtask help
```

`ICED_BACKEND=tiny-skia` selects the software renderer, which helps where the GPU renderer cannot
start (a remote desktop, a virtual machine).

The `[profile.dev]` in `Cargo.toml` builds our own code at `opt-level = 0` and dependencies at `2`,
and `oe-formats` at `2`, because RSA key generation, ext4 checksums and image decoding are unusably
slow unoptimised and the tests run them.

---

## Packaging and shipping

[`PACKAGING.md`](PACKAGING.md) covers it: `cargo xtask dist`, the NSIS installer, `latest.yml`, the
release workflow, taking over from Electron installs, code signing, and how the app updates itself.

In short: bump the version in `Cargo.toml`, push a `v<version>` tag, and `release.yml` tests, builds
the installer and publishes the release with `open-emulator-Setup-<version>.exe` and `latest.yml`.
The tag must equal the workspace version.

---

## Licensing and monetization

Full audit in [`LICENSING.md`](LICENSING.md). **Engineering research, not legal advice.**

**Your own code and everything in the installer is clean.** The app is built from Rust crates whose
licences are permissive or offer a permissive choice; the list is in
[`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md).

**The problem is what the app downloads on first run.** The runtime is Google's SDK emulator and
Google's system images, and their licence allows them "solely to develop
applications" (3.1) and forbids modifying them (3.4). You do not redistribute them: each user
downloads them from Google, after agreeing to Google's licence in the app. But a product for playing
games is not app development, and that stands between this and a product you can sell without worrying.

BlueStacks, LDPlayer and Genymotion all ship Google Play under **GMS certification agreements with
Google**. That is a commercial negotiation, not something that can be coded around.

| What you'd sell | Verdict |
|---|---|
| The app alone | **Yes**: your code plus permissively licensed crates |
| App + `fast` or `openemu`, user's machine fetches Google's SDK | **Grey area**: you distribute nothing of Google's, but its licence is for developing apps |
| `openemu-compat` | **Unresolved**: a modified copy of a Google image, built on the user's machine |
| Anything with `full` or `play` | **No**, not without a Google agreement; those carry GMS |

The route out, in increasing effort: replace the VMM (crosvm is BSD-3-Clause; upstream QEMU is
GPL-2.0 and sellable with a source offer; `open-vmm` is the chosen way, planned in
[`design/own-emulator.md`](design/own-emulator.md)), then replace the system
image (AOSP or Android-x86), then replace Play (microG, your own F-Droid repo, or a GMS agreement).

The repo has no licence file, which means all rights reserved. Decide deliberately, and if the repo
is public, decide soon.

---

## Configuration reference

### The app

| Variable | Effect |
|---|---|
| `OPEN_EMULATOR_USER_DATA` | Use this folder instead of `%APPDATA%\open-emulator` |
| `OPEN_EMULATOR_SETUP` | `check` or `skip`: see [First run](#first-run-and-the-setup-wizard) |
| `OPEN_EMULATOR_VIEW` | Open on `apps`, `store`, `settings`, `account`, `setup`, `android`, `switch` or `menu` |
| `OPEN_EMULATOR_ANDROID_ROOT` | Where `android/` (profiles, devices, config) is |
| `ICED_BACKEND` | `tiny-skia` for the software renderer |
| `ANDROID_ADB_SERVER_PORT` | Port of the adb server to use |

### Data locations

| Where | What |
|---|---|
| `%LOCALAPPDATA%\Programs\open-emulator` | The installed app, with the `android\` data it reads |
| `%APPDATA%\open-emulator` | `settings.json`, `device.json`, `account.json`, `keymaps.json`, `macros.json`, the F-Droid and image caches, and `logs\open-emulator.log` with what the app did |
| `%LOCALAPPDATA%\open-emulator`, or the folder chosen in Settings | SDK, AVDs, state, ROMs |

### Build

The installer has no build-time secrets today. When code signing is added, its certificate details
belong in the environment of `release.yml`.

---

## Repository layout

```text
crates/
  oe-formats/               pure codecs, no Win32
    src/                      ext4, avb, gpt, lp, build.prop, rom recipes + builder, wallpaper,
                              cpio, iso9660, initrd, zip
    testdata/
  oe-win/                   every Win32 call
  oe-engine/                the SDK engine, adb client, guest shell, AVDs, SDK download
  oe-store/                 Google Play listings, F-Droid, local bundles, installer, Play intents, image cache
  oe-core/                  setup runner, settings, account, updater, input queue, key mapping,
                            macros, the Core API
  oe-ui/                    the iced GUI -> open-emulator.exe
  oe-whp/                   every call to the Windows Hypervisor Platform
  oe-gfxstream/             every call to Google's graphics library
  oe-vmm/                   open-vmm: our own virtual PC
xtask/                      cargo xtask commands
packaging/windows/          installer.nsi
android/                    data the app reads
  profiles/                   openemu, openemu-compat, fast, full, play
  devices/                    generic, pixel_5, redmi_note_11
  config/avd_config.ini       AVD hardware profile
  apps/                       APKs put here are listed in the Store, under "On this PC"
design/                     design notes: ROM, 60 fps display, shell, roadmap
.github/workflows/          ci.yml, release.yml
```

**Gitignored and never committed:** `target/`, generated SDK, AVD, state and log folders, `*.img`,
`*.qcow2`, `android/apps/*.apk`.

---

## Testing

```bash
cargo test --workspace
cargo test -p oe-vmm        # also what CI runs on Linux, without the part that runs a machine
```

The suite does not need an emulator, a guest or elevation. (`oe-vmm` boots a real kernel where it finds
one; see [open-vmm](#open-vmm).) CI (`.github/workflows/ci.yml`) runs the
whole workspace on Windows and `oe-vmm` on Linux for every push and pull request. Set
`OPEN_EMULATOR_USER_DATA` to a scratch folder to keep a manual run away from your real data.

---

## Troubleshooting

**Something went wrong and you want to know what.** `%APPDATA%\open-emulator\logs\open-emulator.log` has
what the app did, with the raw words of whatever failed. The one before it is beside it.

**Android is broken and restarting it does not help.** Settings → Android on this PC → **Erase this phone**
begins it anew without downloading anything. Its apps and files are lost.

**Setup fails partway.** The setup screen names the step and offers **Try again**; **Details** shows
the full log. Steps are resumable: nothing already downloaded is fetched twice.

**The device is very slow, or will not start.** Windows Hypervisor Platform is probably off. Turn it
on in *Windows Features* (and reboot), and check that virtualization is enabled in BIOS:

```powershell
(Get-CimInstance Win32_ComputerSystem).HypervisorPresent
```

`False` means virtualization is disabled in BIOS, which is a different problem.

**Boots feel slow.** Windows Defender scanning the guest's disk writes is a likely cause. Settings →
Windows Defender offers an exclusion for the emulator's folder.

**The window shows nothing or is blank.** Try `ICED_BACKEND=tiny-skia`. If the emulator's window is
the problem, stop and start the device from the title bar.

**"Device is not Play Protect certified", or Play sign-in refuses.** A spoofed device fingerprint on
the `play` profile. Use the stock `generic` device with `play`, or the `full` profile for spoofing
work.

**`adb root` refused.** Expected on the `play` image; it is a user build.

**Port conflicts with another adb.** Set `ANDROID_ADB_SERVER_PORT` to a free port.

**SmartScreen blocks the installer.** Expected; it is unsigned. **More info → Run anyway**, or sign
it: see [`PACKAGING.md`](PACKAGING.md#code-signing).

**Store says it couldn't load Google Play, or couldn't download the F-Droid catalogue.** Check the
network, then press **Try again**. *"Google Play sent a page this version cannot read"* means Google
changed its pages; the app needs an update to read them, and F-Droid and local files still work.

**An install fails digest verification.** Working as intended: the downloaded APK did not match the
digest F-Droid published. The file is deleted. Retry; if it persists, the mirror is serving something
else.

**Updating says nothing is available while the repository is private.** GitHub answers 404 to
unauthenticated requests for private release assets; updating starts working once the repository is
public.

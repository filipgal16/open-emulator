# open-emulator

**Android on your PC.** A Windows desktop app that runs Google's Android emulator natively, shows
Android inside its own single window, installs apps into the guest from a built-in store, lets you
play games from the keyboard, and stays out of your way.

By default the Android inside is our own: Android 11, built on your PC from Google's open-source
image, without the phone apps an emulator has no use for. See [Our own Android](#our-own-android).

No terminal. Double-click, choose which Android you want, wait once, use Android.

> **Status: 0.6.0 is the current release.** New in it: your [apps](#apps) with their real names and
> pictures, [gamepads](#device) and more [keys for games](#key-mapping), files into Android and out of
> it, and an engine of our own to try, which is switched off at first. Get it from the
> [latest release](https://github.com/filipgal16/open-emulator/releases/latest).
>
> Since 0.3.0 the app is a Rust rewrite, which replaced the Electron app (0.2.0 and older). CI runs
> the whole test suite on Windows and the `oe-vmm` tests on Linux, and both pass.

---

## Download

From 0.3.0 on, each [release](https://github.com/filipgal16/open-emulator/releases) carries
**`open-emulator-Setup-<version>.exe`**:

- It installs for your Windows user only, so there is no administrator prompt. The app goes to
  `%LOCALAPPDATA%\Programs\open-emulator` unless you pick another folder in the installer.
- Run over the Electron version (0.2.x or older), it removes the old files and the old Apps &
  features entry and keeps your data. The Electron app's own updater is meant to install it as well.
  See [`PACKAGING.md`](PACKAGING.md#updating-from-the-electron-version).
- From then on the app tells you when a newer version is out. See [Updates](#updates).

> **The installer is unsigned.** Windows SmartScreen will show *"Windows protected your PC"*.
> Click **More info → Run anyway**. Removing that warning requires a code-signing certificate.
> See [Code signing](PACKAGING.md#code-signing).

### What you need

| | |
|---|---|
| **OS** | Windows 10 or 11, x64. Not PCs with an ARM processor |
| **Virtualization** | Turned on in the PC's firmware (BIOS/UEFI). If the **Windows Hypervisor Platform** is off, setup turns it on; Windows asks for permission, then needs a restart. Without acceleration the emulator falls back to running in software, which is very slow |
| **Disk** | About 20 GB free. The app itself is about 17 MB. Android takes the rest: about 7.5 GB for the emulator and system images, and up to 12.5 GB for the device, including a snapshot the size of its memory |
| **Network** | Needed for the first run and to download apps |

No Linux, WSL, JDK or Android Studio is involved. The app downloads the Android SDK parts it needs
by itself: about 1.1 GB, or 1.9 GB for the versions that include Google software. Switching to
another version later downloads only that version's system image, 0.6 to 1.6 GB.

---

## First run

Double-click, pick an Android, agree to Google's licence, and wait. There is no terminal involved.

**The first launch asks which Android to download.** The list is the same as the
[Android menu](#android-versions): what each version is, roughly what it downloads, and which ones
include Google software. **open-emulator**, our own Android 11, is picked to begin with. Setup then
downloads only that version. You can switch to another one later from the Android menu. The first
time you switch to a version that is not on the PC yet, the app asks before it downloads it. Someone
updating from a release that did not ask already has Android, and is not asked.

Setup then checks three things and fixes what it can:

1. **Hardware acceleration.** If the Windows Hypervisor Platform is off but this PC can run it,
   setup turns it on, and Windows asks for permission. Windows needs a restart to finish turning it
   on, and setup tells you so. Setup carries on without acceleration, because the emulator can fall
   back to running in software, only much more slowly.
2. **Android system image.** Shows Google's licence for what this version still has to download, and
   waits until you agree to it; nothing is downloaded before. You are asked once, and again only if
   Google changes the words or a version comes under another licence, as "Play Store" does. Then it
   downloads the emulator and Google's stock system image. The download resumes after an
   interruption, and each file is checked against the digest Google publishes.
   For the default version, setup then builds [our own Android](#our-own-android) from that image,
   on your PC. This is the only step setup waits for.
3. **Preparing your device.** Setup creates the device, and Android boots once from cold and saves
   a snapshot. Every later start resumes from that snapshot.

**You don't have to wait for the first boot.** Once the download is done, the app opens. Android's
first boot runs in the background while you browse Apps and the Store, and the Device tab says
"Preparing your device" until it is ready. Without hardware acceleration the first boot does not
start on its own; press **Prepare device** in the title bar to start it anyway.

**Setup never stops for a restart.** If Windows needs one to finish turning on acceleration, the
download goes ahead anyway, and only the first boot waits until acceleration works.

**You choose where Android is stored.** It is by far the largest thing the app downloads. It goes
to `%LOCALAPPDATA%\open-emulator` at first. If your system drive is small, choose another folder in
Settings → Storage. What is already downloaded moves to the new folder instead of being downloaded
again, and the change takes effect when the app restarts. If the first download fails for lack of
room, **Change folder** is right there on the setup screen.

If something fails, the setup screen says what failed and offers **Try again**. **Choose another
version** goes back to the question; it is also there beside Google's licence and while the download
runs. **Details** shows the step list and the full log. Nothing already downloaded is fetched twice.

---

## Using it

### The title bar

The title bar holds:

- The **Device / Apps / Store / Settings** tabs.
- The device's state. Once Android is running, this includes its version and API level.
- **Start** and **Stop**, and **Cancel** while Android is starting.
- The **Android** menu, which switches between [Android versions](#android-versions).
- The **Account** chip.

### Device

Android appears inside the app's own window, and that is the only window there is. The emulator runs
with no window of its own. It renders Android on the graphics card, then hands each new frame to the
app over its local gRPC service, inside your PC. The app draws the frames itself: at full
resolution, without compression, and up to 60 frames a second. Android takes the shape of the
window: a wide window gets a landscape Android that fills it, a tall one a portrait Android, and
when you resize the window Android lays itself out again once you stop dragging. The picture is
never stretched: while you drag, and while Android redraws for the new shape, the last picture stays
at its own shape, then the new one fades in. Apps stay the size they are on the phone. An app that
only works upright gets an upright Android in the middle of a wide window, and Rotate does the same
for any other app. While the key mapping or macro panel is open, Android keeps its shape, so a game's
buttons stay where you are putting keys.

Mouse and keyboard go back over the same gRPC service, so a tap reaches Android in about a fifth of
a millisecond. Press, drag and let go as on a touch screen. The mouse wheel scrolls, and typing goes
to the field that has focus in Android. The right mouse button goes back, unless the app has a key map.

**A gamepad works at once.** Android gets a gamepad of its own that does what yours does, and games
that know gamepads take it. Give its buttons places on the screen instead, in the
[key map](#key-mapping), for games that do not.

**Files.** Drop any file on the window and it is in Android's Downloads. An `.apk`, `.xapk` or
`.apks` is installed instead. **Apps → Send files** and **Get files** do the same with buttons:
Get files copies Android's Downloads, pictures, videos, music and documents into a folder
`open-emulator` in your own Downloads.

**Screenshots** go straight to your Pictures, in the folder `open-emulator`. Windows records a
video of the window with Win+Alt+R.

**Closing the window** asks what to do with Android: stop it, which saves it as it is, or keep it
running for next time. It can remember the answer, and Settings changes it.

Only one open-emulator runs at a time. Starting it again brings its window to the front.

To use the emulator's own window instead, with its toolbar down the side, turn on **Show the
emulator's own window** in Settings → Display. If the gRPC service cannot be reached, the app falls
back to mirroring the screen from screenshots, a few frames a second.

A tool rail beside the display holds Back, Home, Recents, Fullscreen, Rotate, Screenshot,
Key mapping, Macros, Volume down and up, and Power.

### Key mapping

Play a game's on-screen buttons from the keyboard, the way LDPlayer and BlueStacks do. The keyboard
button on the tool rail opens the editor beside the screen:

- **A key on a button**: click the spot on Android's screen, then press the key. A badge with the
  key's name marks the spot. Holding the key holds a finger there, so long presses work, and so do
  several keys at once.
- **More than a tap**: click a key's badge and choose that it taps again and again while you hold it,
  or that it swipes up, down, left or right.
- **A movement stick**: **+ WASD stick** or **+ Arrow stick**. Its finger lands on the stick's centre
  and slides toward the keys you hold, diagonals included, then lifts when you let go. Drag it onto
  the game's stick; **−** and **+** set how far it reaches.
- **Looking around with the mouse**: **+ Mouse aim**, for games seen through somebody's eyes. Its key
  takes the mouse, and moving it then looks around. The same key, or Esc, gives it back.
- **Buttons of the mouse and of a gamepad** can be mapped like keys. Once one of the gamepad's is in an
  app's map, its left stick pushes the movement stick and its right stick looks around.
- Drag a badge to move it. Click one, then press another key to change it, or Delete to remove it.
  **Clear** removes all of the app's keys, after a second click.
- **Save to a file** and **Load from a file** carry a map to another PC. An app without keys can begin
  with those of another app.

Each app keeps its own keys, saved as soon as they change; the app checks which one is on the screen
every few seconds while it shows. **Alt+K** turns mapping on and off, and **Show keys on the
screen** hides the badges while keeping the keys. Keys that are not mapped still type into Android,
and the Alt shortcuts stay the app's. When the window loses the keyboard, every finger the keys hold
comes off, so none is ever left down.

### Macros

The record button on the tool rail opens **Macros**. **Record** takes in what you do on the screen,
with its timing: taps, drags, the mouse wheel, typing, mapped keys, and the rail's buttons. **Stop
recording** keeps it as a new macro.

A macro plays once, five times, or until you stop it. While it runs, its **Play** turns into
**Stop**. Give it a key from F1 to F12 to start and stop it from the keyboard. Rename one by typing
over its name. Macros are kept on this PC and work in any app.

### Apps

Everything installed on the device, with its real name and picture. Click one to launch it. Its menu
can force it to stop, open its page in Android's settings, delete what it has saved, uninstall it, or
put its **icon on your desktop**: that icon starts open-emulator and Android if need be, then the app.

### Store

One search box covers three sources. Pick one with the chips above the results. The Store opens on
**Google Play** if the Android version you use has the Play Store, and on **F-Droid** if not:

| Source | What it is |
|---|---|
| **Google Play** | The apps and games people actually use. Shows popular apps and popular games, and searches all of Google Play when you press Enter. Each app has its page: rating, downloads, age rating, price, in-app purchases, screenshots and description. **Install** opens the app in the real Play Store on the device, where you press Install, the same as on a phone; the tile reads **Installed** once it is on the device. That needs the **Play Store** Android version and a Google account signed in on the device. On another version, the app's page tells you to switch. |
| **F-Droid** | About 5,000 open-source apps. The catalogue is downloaded once and searched on your PC, so results are instant and work offline. An app's page lists F-Droid's warnings about it, such as ads, tracking or non-free parts. Every download is checked against the SHA-256 F-Droid publishes before it reaches the device. |
| **On this PC** | Press **Install from file**, or drag a file onto the window. It takes `.apk`, plus the `.xapk` and `.apks` bundles that games usually come in. For a bundle, the app picks the parts that match the device's processor and installs them together, OBB game data included. |

Google publishes no catalogue API, so the Google Play listings are read from Google Play's public
web pages, in English from the US store. If Google changes those pages so that they can no longer be
read, the Store says so, and F-Droid and files from this PC keep working. Nothing in the Store waits
forever: if a source can't be reached, it says why and offers **Try again**.

An F-Droid app that needs a newer Android than the device runs is still listed, marked
**Unavailable**, and its page says why. So you never wait through a long download only to have the
install fail.

### Account

The **Account** chip opens one account that every Android version shares: your name, your Google
address and, if you choose, your password.

The page shows whether the device is signed in to Google, and as whom. **Sign in on the device**
opens Google's own sign-in screen on the device. Tap a field there, then press **Type my address**
or **Type my password**, and the app types it in for you, the way a password manager would. You
finish signing in yourself, two-factor included.

Storing a password is optional and off by default. A stored password is typed only into the
device, and only when **Let assisted sign-in type it** is on. It is encrypted with Windows' DPAPI,
so only your Windows user can read it. If DPAPI isn't available, the app doesn't store the password
at all; it never saves it as plain text. A password saved by the Electron version is moved over
automatically.

### Settings

Everything is set in the app; there is no file to edit. If hardware acceleration is missing, a
banner says why Android will be slow, with a button that turns it on where the app can.

- **Appearance**: System (follows Windows), Light or Dark.
- **Device identity**: which phone model the device reports itself as.
- **Display**:
  - **Interface size**, which sets how large Android draws things (its density, in dpi).
  - **Sharpness**: as sharp as the window, 1080p or 720p. Fewer pixels make heavy games faster. It
    changes at once.
  - **Show how many frames a second Android draws**, in the corner of the picture.
  - **Show the emulator's own window**, off by default. When it's on, Android opens in the
    emulator's own window, with its toolbar down the side, instead of inside the app.
- **Performance**: sliders for **Processor** cores (up to 6, the most the emulator can give
  Android) and **Memory**. Next to them are this PC's processors and memory, the graphics mode, and
  whether acceleration is working.
- **Engine** (experimental, off by default): runs Android on a virtual PC of our own instead of Google's
  emulator. Android then comes back in about two seconds, where you left it. It is a phone of its
  own: apps and data from the other one are not on it, and are there again when you switch back.
- **When you close open-emulator**: ask, stop Android, or keep it running.
- **Storage**: where Android is stored.
  - **Change folder** moves what is already there. Stop Android first.
  - **Free** deletes downloaded archives and temporary files. It never touches the installed SDK
    or a device.
- **Android on this PC**: every version that is here and what it takes. **Delete** removes one that you
  do not use, with its apps and files. **Erase this phone** begins the one in use anew, without
  downloading anything. Both ask first, need Android to be stopped, and cannot be undone.
- **Antivirus**: an optional Windows Defender exclusion for the emulator's folder. Defender scans
  everything the device writes to disk, which slows starts down. The exclusion is added only when
  you turn it on, and Windows asks for permission.
- **Updates**: see [Updates](#updates).
- **Keyboard**: the shortcuts, as in the table below.

The Interface size, Processor and Memory sliders each have an **Automatic** switch, which picks the
value for this PC. Changes to them, to Device identity and to Show the emulator's own window take
effect the next time the device starts.

### Keyboard

| Keys | Does |
|---|---|
| Alt+1 to Alt+4 | Device, Apps, Store, Settings |
| Alt+S | Starts or stops the device, or cancels a start |
| Alt+A | Account |
| Alt+← | Android Back, as the right mouse button |
| Alt+H, Alt+R | Android Home, recent apps |
| Alt+P | Screenshot, saved in your Pictures |
| Alt+K | Turns key mapping on or off |
| F11 | Fullscreen |
| Ctrl+C, X, V | Copy, cut and paste in Android |
| Ctrl+A, Z | Select all and undo, on Android 14 or on our own engine |
| Win+Alt+R | Records the window as a video; Windows does this one |
| F1 to F12 | Plays or stops the macro on that key |
| Esc | Closes the open panel or menu, or leaves fullscreen |

### Updates

The app checks for a newer version 30 seconds after it starts, then every six hours. It reads
`latest.yml` from the latest GitHub release, and it never offers a version older than yours.

Nothing downloads until you press **Download** in Settings → Updates. The download is checked
against the SHA-512 in `latest.yml`. Nothing installs until you press **Restart to update**, or
until you close the app, which installs it then.

### Android versions

The **Android** menu in the title bar switches between Android versions; the device must be stopped
first. Hover over it to see which version the device runs; in the menu, that version is
highlighted. Each version keeps its own device, apps and snapshot, so switching never disturbs the
others. Picking one that is not on the PC yet asks first, then downloads what it still needs, which is
only its system image, and prepares it the way the first run does. While it downloads, and if it
fails, **Back to the app** returns to the version you had; what has arrived is kept for the next
try. Until the new version is ready, the app keeps opening with the one you had. The versions are
defined in `android/profiles/*.env`.

| Version | Profile | Android | What it is | Ships? |
|---|---|---|---|---|
| **open-emulator** | `openemu` | 11 | [Our own ROM](#our-own-android), built on your PC from Google's stock AOSP image: debloated, rebranded and re-signed. No Google Play. The default. | Derived from Apache-2.0 AOSP; see [`LICENSING.md`](LICENSING.md) |
| **open-emulator Android (Google APIs)** | `openemu-compat` | 14 | [Our second ROM](#our-own-android), for games, built on your PC from Google's image with Google APIs. It runs apps made for ARM phones, and has Google Play Services for signing in, but no Play Store app. | Built from Google's image on your PC; personal use only |
| **Fast** | `fast` | 11 | Plain stock Android (AOSP). Boots quickest. No Google Play. | Apache-2.0 upstream |
| **Google apps** | `full` | 11 | Adds Google Play Services for apps that need them. No Play Store app. Also runs apps made for ARM phones, older 32-bit ones included. | Google proprietary; personal use only |
| **Play Store** | `play` | 11 | Google Play built in. Runs the same ARM apps. Slowest to start. | Google proprietary; personal use only |

Every version marked "personal use only" contains Google Mobile Services, which cannot be
redistributed. Read [`LICENSING.md`](LICENSING.md) before shipping anything based on one of them.

### Our own Android

The default version, **open-emulator**, is not an image downloaded as it is. Setup downloads
Google's stock Android 11 image, the open-source one that **Fast** runs unchanged, and builds ours
from it on your PC:

- **Fewer apps.** 28 phone apps and services an emulator has no use for come out, such as the
  dialer, contacts, messaging, calendar, clock, gallery and music: about 84 MB. Every content
  provider and telephony service stays.
- **A new name and wallpaper.** The build renames Android to *OpenEmulator One* by open-emulator,
  running *open-emulator Android 11*, and sets its own wallpaper.
- **Boots as built.** Google's image checks its system partition at every boot and repairs each
  change back to Google's bytes. The build turns that check off and signs the image's boot data
  again, with a key made on your PC.

No Linux, WSL or Android source tree is involved: the app edits the image's partitions itself, with
the ext4, AVB, GPT and LP code in `oe-formats`. The build is kept and reused. It runs again only if
the recipe, the builder or Google's image changes, and the next start then boots from cold once,
because the old snapshot belongs to the old build. `openemu-manifest.json`, next to the built
`system.img` in the SDK's `system-images\android-30\openemu\x86_64` folder, lists everything the
build removed and changed.

**open-emulator Android (Google APIs)** is a second build, for games. Nearly every game ships only
ARM code, and the ARM translator the emulator can use comes inside Google's **Google APIs** image,
so this build starts from Google's Android 14 image with Google APIs. It takes out the apps an
emulator has no use for, keeps Google Play Services and Google's device name, which signing in
needs, and lets ARM apps see every processor core instead of one.

[`design/openemu-rom.md`](design/openemu-rom.md) explains each choice, and
[`android/MODIFICATIONS.md`](android/MODIFICATIONS.md) puts the result in one table.
`cargo xtask rom-build` runs a build by hand, and `cargo xtask rom-check` checks one.

---

## Building from source

You need Rust 1.90 or newer with the **MSVC** toolchain on Windows. The MSVC toolchain needs Visual
Studio Build Tools with the C++ workload.

```bash
cargo build --release -p oe-ui -p oe-vmm      # target/release/open-emulator.exe and open-vmm.exe
cargo run --release -p oe-ui        # build and start it
cargo test --workspace              # the whole test suite
cargo xtask dist                    # release build + installer + latest.yml in target/dist/
```

`cargo xtask dist` needs `makensis` from [NSIS](https://nsis.sourceforge.io/). Without it, run
`cargo xtask dist --stage-only`, which builds only the folder the installer would be made from.
[`PACKAGING.md`](PACKAGING.md) has the details.

`oe-vmm`, the virtual PC that is to replace Google's emulator
([the plan](design/own-emulator.md)), also builds and tests on Linux, except the part that runs a
machine: `cargo test -p oe-vmm`.

### Developer tasks

`cargo xtask <command>`:

| Command | Does |
|---|---|
| `dist` | Release build, NSIS installer and `latest.yml`. `--skip-build`, `--stage-only` |
| `rom-build` | Builds an open-emulator ROM from a downloaded stock image |
| `rom-check` | Checks a built ROM against its recipe |
| `wallpaper <out>` | Renders the default wallpaper to a PNG |
| `icon` | Regenerates the app icon (PNG and ICO) |
| `bench ...` | Timing runs against the emulator and other runtimes |
| `emu-compare ...` | Compares two emulator configurations |
| `start-game-avd` | Starts a game AVD the way the native engine does |

### Developer switches

Environment variables the app and `cargo xtask` read:

| Variable | Effect |
|---|---|
| `OPEN_EMULATOR_USER_DATA` | Use this folder instead of `%APPDATA%\open-emulator` |
| `OPEN_EMULATOR_SETUP` | `check`: setup only checks what is there. `skip`: go straight to the app, without the multi-gigabyte download |
| `OPEN_EMULATOR_VIEW` | Open on a screen: `apps`, `store`, `settings`, `account`, `setup`, `android` (the first-launch choice of Android), `switch` (the question before another version is downloaded) or `menu` |
| `OPEN_EMULATOR_THEME` | `light` or `dark` overrides Settings → Appearance, without changing the setting |
| `OPEN_EMULATOR_ANDROID_ROOT` | Where `android/` (profiles, devices, AVD config) is, when running from a checkout |
| `OPEN_EMULATOR_DOWNLOAD_ROOT` | For `cargo xtask rom-build`, `rom-check` and `bench`: the folder that holds the downloads, if not the app's own |
| `ICED_BACKEND` | `tiny-skia` makes iced use its software renderer instead of the GPU one |
| `ANDROID_ADB_SERVER_PORT` | The port of the adb server to use |

---

## How it works

```
  open-emulator.exe (oe-ui, iced)
        │
        ▼
  oe-core ── Core API and event stream: setup, settings, account, updates
        │
        ├── oe-engine ── emulator.exe, adb protocol, AVDs, SDK download ──► Android emulator ─► guest
        ├── oe-store  ── Google Play listings, F-Droid, local files, installer, Play via intents
        ├── oe-formats ─ ext4, AVB, GPT, LP, build.prop, ROM builder (pure, no Win32)
        └── oe-win ───── every Win32 call: UAC, registry, DPAPI, WMI, process lookup
```

The app starts `emulator.exe` from the Android SDK as an ordinary Windows process, with
`-qt-hide-window -grpc <port> -grpc-use-token`. The emulator then has no window at all, and serves
its screen and input over the gRPC service described by `emulator_controller.proto` in the SDK. That
is the protocol Android Studio's built-in emulator uses. `oe-engine/src/grpc.rs` speaks it over
HTTP/2 directly, with no code generator. The port and the access token come from the discovery file
each emulator writes for itself. The app reads only the file of the emulator running its own device
folder, and reaches the device by the adb serial in it, never by taking the first device adb lists,
so any other emulator on the PC is left alone. `streamScreenshot` delivers a frame each time the
display changes, and only the newest one is kept, so a busy moment drops frames instead of building
a backlog. The app copies each new frame to the graphics card itself, just before drawing it, rather
than leaving that to a background upload, so the picture never blinks to black while a frame is on
its way. `sendTouch`, `sendKey` and `injectWheel` carry input back. Every input goes through one
queue, over a connection of its own, so a finger's release never overtakes its press; the mouse, the
mapped keys and a playing macro are each fingers of their own, so they can be down together.

The emulator saves a snapshot as it closes, and the next start restores it in a few seconds
instead of booting Android. With Windows' hypervisor, the emulator can lose an interrupt that was
just being delivered as it saved the snapshot, and an Android restored without it hangs: its disks,
adb or the clock stand still. So before each such start the app looks through the saved processors
and puts lost interrupts back. If a restored Android does not answer for two minutes all the same,
the app drops that snapshot and boots Android from scratch once, which keeps its apps and data.

For everything else the app talks to the guest through its own adb client, which speaks adb's
socket protocol directly. It starts `adb.exe` only to start the adb server, to install apps and to
copy files to the device.

Everything the interface shows, app icons included, is downloaded by the Rust code. Images come
only over https, through a size-capped cache. The cache checks each file's first bytes to make sure
it really is an image before it is drawn.

## Layout

```text
crates/
  oe-formats/       pure codecs: ext4 editor, AVB signing, GPT, LP (super partition), build.prop,
                    ROM recipes and builder, wallpaper PNG, cpio / iso9660 / initrd, zip reading
  oe-win/           every Win32 call: window embedding, process lookup, UAC elevation, registry,
                    services, WMI probes, DPAPI, Defender exclusion reads
  oe-engine/        SDK download/verify/extract, licences, AVD creation, adb client, guest shell,
                    the SDK engine (start/stop/status/provision, snapshots), screen mirror, Defender
  oe-store/         Google Play listings, F-Droid catalogue, local app files and bundles, installer,
                    Play via intents, image cache
  oe-core/          first-run setup, settings, account, updater, key mapping, macros and the input
                    queue, the Core API and its event stream
  oe-ui/            the iced GUI; builds open-emulator.exe
  oe-whp/           the Windows Hypervisor Platform behind a safe interface
  oe-gfxstream/     Google's graphics library behind a safe interface
  oe-vmm/           our own virtual PC, switched on in Settings; builds open-vmm
xtask/              cargo xtask: dist, rom-build, rom-check, wallpaper, icon, bench, ...
packaging/windows/  installer.nsi, the NSIS installer script
android/            data the app reads: profiles/, devices/, config/avd_config.ini, apps/
design/             design notes, including the ROM (design/openemu-rom.md)
docs/               the 60 fps display plan and its review
.github/workflows/  ci.yml (tests) and release.yml (installer and GitHub release)
```

## Data

Unchanged from the Electron version, so an upgrade finds everything where it was left:

| Where | What |
|---|---|
| `%LOCALAPPDATA%\Programs\open-emulator` | The installed app |
| `%APPDATA%\open-emulator` | `settings.json`, `device.json`, `account.json`, `keymaps.json`, `macros.json`, store caches |
| `%LOCALAPPDATA%\open-emulator`, or `open-emulator` in the folder chosen in Settings | The Android SDK, AVDs, state and ROMs |

Uninstalling removes the app and leaves all of the data.

## Documentation

| Document | Covers |
|---|---|
| [`documentation.md`](documentation.md) | The full reference |
| [`PACKAGING.md`](PACKAGING.md) | Building and shipping the installer, releases, updates |
| [`LICENSING.md`](LICENSING.md) | What every dependency means if you sell this |
| [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) | The Rust crates the app is built from, and their licences |
| [`android/MODIFICATIONS.md`](android/MODIFICATIONS.md) | What the guest is tuned for |
| [`design/`](design/) | Design notes: the ROM, the 60 fps display, the shell redesign, the roadmap |
| [`docs/`](docs/) | The 60 fps display plan and its review |

## Licence

No licence file is present, which means **all rights reserved**. This is deliberate while the
monetization path is open; see [`LICENSING.md`](LICENSING.md). Third-party attribution is recorded
in [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md).

# openemu OS: an Android that is ours

Status: **plan; Phase 0 done except S5.** Written on 2026-12-03, after reading
`design/openemu-rom.md`, `LICENSING.md`, the ROM builder in `crates/oe-formats`, and every place the
app talks to Android, and after checking the images on a development PC. The baseline and spikes
S0 to S4 are answered in "Phase 0 results" (S4 on 2026-12-04). S5 waits for a build machine, and the
baseline for a low-end reference PC.

Working names: **openemu OS** for the system, and **OpenEmulator One** for the virtual device, the
name the ROM already gives it. Both are placeholders until they are chosen.

---

## The idea

Apple's six-year-old Macs and old iPhones still run smoothly because one company makes the
hardware, the system and the apps, and tunes each for the others. It gives every device years of
updates, and it is strict about what may run in the background.

open-emulator can do the same, and more easily than a phone maker can:

- **The hardware is ours.** Android runs on a virtual device the app defines: its screen,
  processors, memory and graphics. It is the same on every PC and never wears out, so one system
  can be tuned for exactly one device, and every user can take every update.
- **The system can be ours.** Today it is Google's Android with parts taken out. It can become an
  Android we build, sign, name and update ourselves.
- **The app is ours.** The desktop app and the system can be designed together, so the app stops
  guessing what Android is doing, and Android looks and behaves like the app.

This plan turns that into three goals, two tracks, phases 0 to 5, the experiments to run first,
and the decisions that are not engineering's to make.

---

## Where we are

openemu 1 (`crates/oe-formats/src/recipe.rs`, `design/openemu-rom.md`), as built on the
development PC:

| | openemu 1 |
|---|---|
| Base | Google's AOSP emulator image for Android 11 (API 30), downloaded by each PC |
| Built by | The app, on the user's PC (`build_rom`), from that download |
| Changes | 28 apps removed (about 84 MB). Named OpenEmulator One. Our wallpaper. Top-level vbmeta re-signed with a per-machine key, `/system` hashtree off |
| Build type and keys | `userdebug`, `test-keys` (`ro.build.type`, `ro.build.tags`) |
| Security patch | **2021-08-05** (`ro.build.version.security_patch`) |
| Animations | Off. Provisioning sets all three scales to 0 on our ROMs (`crates/oe-engine/src/sdk/provision.rs:72-75`) |
| Look | AOSP's: Launcher3, Roboto, AOSP colours, a navigation bar (`hw.mainKeys=no`) |
| Virtual device | 720×1280 at 240 dpi, 3 GB, the `pixel_4` hardware profile (`android/config/avd_config.ini`) |

Three of those rows matter most for a product:

1. **The security patch is from August 2021.** Google does not update this image. Users sign in to
   Google and install games on it.
2. **`test-keys`.** The platform is signed with the test keys that are published with AOSP's
   source. An app signed with the same public platform key can be granted the platform's signature
   permissions. Spike S0 confirmed it: the certificate is AOSP's public one, byte for byte.
3. **It is not ours to ship.** Every PC builds its own copy from Google's download. Even `openemu`
   is a modified copy of an Android SDK component, which `LICENSING.md:68` calls "a smaller version
   of the same question" under SDK Terms §3.3. Building the image from source is "the one that
   actually buys you the right to sell" (`LICENSING.md:108-109`).

### What the builder can and cannot do

The builder edits Google's image in place (`crates/oe-formats`):

- **It can:**
  - remove directories;
  - rewrite each volume's identity in `build.prop` and set system properties;
  - create root-owned files and directories with an SELinux label, from content made in code. Today
    that content is only the wallpaper.
- **It cannot:**
  - grow a volume or a logical partition (`lp.rs` and `gpt.rs` only read);
  - write to `vendor`, which has one free inode;
  - make symlinks or set capabilities;
  - touch APEX packages;
  - re-sign `/system`'s own verified-boot data, which is why its hashtree is off.
- **Free space after openemu 1's removals:**

  | Volume | Free | Free inodes |
  |---|---|---|
  | `system` | 88 MB | 174 |
  | `product` | 51 MB | 58 |
  | `system_ext` | 8 MB | 16 |
  | `vendor` | 0.2 MB | 1 |

  None of the stock directories is htree-indexed (`design/openemu-rom.md:30-34`), so new entries
  fit.

That is room for a few apps, overlays, fonts and a boot animation. It is not room for an ARM
translator or for real changes to the framework.

### What the app asks Android today

| What the app needs | How it finds out today | How often | With an agent inside Android |
|---|---|---|---|
| Which app is in front, for key mapping | `dumpsys activity activities` (`crates/oe-core/src/core.rs:838`) | Every 3 s (`crates/oe-ui/src/app.rs:388`) | Told the moment it changes |
| Installed apps | `pm list packages -3`. Tiles show the name's first letter (`crates/oe-ui/src/views/apps.rs`) | On demand | Names, real icons, and which are games |
| Launch an app | `monkey -p` (`crates/oe-store/src/app_library.rs:82`) | On demand | Started directly |
| Type a password | `input text` (`crates/oe-engine/src/sdk/sdk_engine.rs:928`) | On demand | Our own keyboard: any character, exactly |
| Display size | `wm size` until it settles (`crates/oe-core/src/display.rs`) | Every 2 s until then | Told once |
| Device state | Three `getprop`s (`sdk_engine.rs:819`) | Every 10 s | Told when it changes |
| Google account | `dumpsys account` (`crates/oe-core/src/account.rs:383`) | On demand, cached 30 s | Told when it changes |
| Clipboard | Not shared with Windows | | No agent needed: the emulator's gRPC has `setClipboard` and `streamClipboard` |

---

## Three goals

1. **Ours.** Our name, look, keys and updates, and an image we are allowed to ship.
2. **Fits.** Android and the app work as one product. Android tells the app what happens, and looks
   and behaves like the app.
3. **Smooth, for years.** One virtual device, a performance budget that every release must meet,
   and every update for every user.

## Two tracks, one layer

- **Track A: our layer on Google's image (now).**
  - Extend today's builder so that our look, agent, home screen and tuning go into the image the
    user's PC builds, for `openemu` and `openemu-compat` alike.
  - It ships soon, but stays `test-keys`, keeps Google's patch level (2021 for `openemu`), and is
    not ours to ship.
- **Track B: openemu OS built from AOSP source (the product).**
  - Our keys, a `user` build, current security patches, the newest Android, and an image we may
    ship.
  - It needs a Linux build machine. AOSP takes "a Linux box, ~400 GB and 32 GB+ RAM"
    (`design/openemu-rom.md:108`), which the development PC does not have.

Both tracks use **one layer**. The apps, overlays, fonts, boot animation, properties and settings
live once, in `android/openemu/`:

- Track A's builder copies the layer into Google's image.
- Track B's device tree builds it in.

Nothing made for Track A is thrown away when Track B lands.

**Recommendation:** start Track A now, and run Track B's first spike (S5) alongside it. Track B is
the only way to get security patches, our own keys and a sellable image.

---

## Phase 0: measure first, and run the spikes (small)

**Baseline.** One command measures a ROM the same way every time, so that every later change has a
number to beat. It extends `cargo xtask bench` and records:

- cold boot and snapshot start;
- used RAM and `MemAvailable` at idle;
- process count and CPU at idle;
- Settings scroll fps and jank;
- the launch time of a large app.

It runs on the development PC and on a low-end reference: 4 cores, 8 GB and integrated graphics,
like the i5-10210U in `android/MODIFICATIONS.md`.

**Spikes.** Each answers one question, before the phase that depends on it:

| | Question | Unblocks |
|---|---|---|
| S0 | Is the platform certificate AOSP's public test certificate? | The security case for Track B |
| S1 | Do static overlays in `/product/overlay` change the framework settings we need on this image: navigation bar, accent colour, status bar icons? | Phase 1 |
| S2 | Can our own app be the Home screen while Launcher3 still provides Recents, which the rail's Recents button needs? | Phase 2 |
| S3 | How does a privileged app learn the foreground app at once on Android 11 (usage events, an accessibility service, or a task listener), and what does each need? | Phase 2 |
| S4 | Are Google's newer AOSP images still ext4 with room to spare, or EROFS, which the builder cannot edit? Images for API 35, 36 and 37 are published. | Rebasing Track A |
| S5 | Build AOSP's emulator target from source on a rented Linux machine and boot it in the app. How long, how much, how much disk? | Track B |

**Done when** the baseline runs with one command and each spike has its answer written into this
file.

### Phase 0 results (3 December 2026)

**The baseline is one command:** `cargo xtask bench rom --profile openemu`
(`xtask/src/bench/rom.rs`); `--compare a.json b.json` sets two runs side by side.

- It starts the profile's own AVD the way the app does: `emulator_args`, no window, the screen on
  gRPC. Every start is `-read-only` and saves no snapshot, so Android's own writes go to temporary
  files and `default_boot` stays what the next Quick Boot restores.
- It is not read-only byte for byte. The emulator still updates its own files in the AVD folder:
  the last command line, the window position and the snapshot's load count. The first snapshot start
  of the openemu run also rewrote the AVD's two disk overlays (`userdata-qemu.img.qcow2`,
  `encryptionkey.img.qcow2`). They stayed consistent (clean, one snapshot each), and the snapshot
  restored as before.
- It runs three snapshot starts, two cold boots, 100 s of idle on the last boot, then idle
  memory, processes and CPU, then `emu-compare`'s suite: launches, a Settings scroll, input, disk.
- Snapshot starts use the snapshot's own processor count. Both AVDs on the development PC say 12
  cores in `config.ini`, but their `default_boot` snapshots were saved with 6, and Quick Boot does
  not restore a snapshot whose hardware differs.
- The results, with the PC they came from, are in `design/bench/`.

First run, on the development PC: a Ryzen 7 6800H (16 threads), 15.3 GB and mains power. Windows
power plan "Silent", recorded, not changed. Emulator 37.1.11, 6 cores and 3 GB for the guest.
Medians; "Fast" is Google's AOSP image as downloaded, the image openemu 1 is built from.

| | openemu 1 | Fast (stock) |
|---|---|---|
| Snapshot start: boot completed, then a window has focus | 4.9 s, 5.5 s | 5.1 s, 5.6 s |
| Cold boot: boot completed, then a window has focus | 40.9 s, 42.0 s | 41.8 s, 42.4 s |
| RAM used at idle (`dumpsys meminfo`) | **916 MB** | 1,016 MB |
| `MemAvailable` at idle, of 2,985 MB | 2,281 MB | 2,207 MB |
| Processes at idle: user space, of all | 115 of 273 | 118 of 283 |
| Packages | **136** | 163 |
| Guest CPU at idle | 0.2 % | 0.2 % |
| The emulator's CPU on the PC at idle, of one core (one 20 s sample) | 5.9 % | 15.4 % |
| The emulator's private memory on the PC | 4,486 MB | 4,330 MB |
| Settings: cold start, warm start | 742 ms, 193 ms | 768 ms, 178 ms |
| Settings scroll: frames, janky, p50 / p90 / p99 | 900, 0.22 %, 7 / 9 / 12 ms | 725, 5.93 %, 7 / 9 / 20 ms |
| One `input tap` over adb | 742 ms | 773 ms |
| CPU: md5 of 128 MiB | 485 ms | 510 ms |
| Disk: write 256 MiB | 378 MB/s | 357 MB/s |

What it says:

- **Taking apps out saves memory, not time.** openemu 1's removals free 100 MB at idle (10 %) and
  27 packages. Three fewer user-space processes run, and boot and launch times do not change.
  Phases 1 to 3 should expect speed from tuning and from fewer things running, not from more
  removals.
- **Scrolling already holds 60 fps.** The p90 frame is 9 ms against a 16.7 ms budget. The jank gap
  (0.22 % against 5.93 %) is one run each, with animations off on openemu 1 and at 0.5 on Fast. Phase
  3 should measure it again before reading anything into it. *Measured again on 2026-12-05: in one
  boot, one scroll round's janky share went from none to 14 % between identical rounds. Nearly all
  of it is what gfxinfo calls "High input latency": frames late against the injected swipe that
  triple buffering still put on the screen on time. The bench now scrolls three rounds and also
  reports `ui_deadline_missed_pct`, the frames that reached the screen late.*
- **The idle CPU on the PC needs more than one sample** before it can be a budget: 5.9 % against
  15.4 % from one 20-second window each. *openemu 1 alone has since measured 11.2 % and 8.6 %
  (2026-12-05, with a game open but idle on the PC).*
- **Every `input` command costs about 0.7 s**, because it starts a Java process in Android. Key
  mapping is not affected, since it uses gRPC. "Type my password" (`input text`) is, which is one
  more reason for Phase 2's keyboard.
- **Still to do:** the same run on the low-end reference PC, which is not available here.

#### Spike answers

The spikes ran on a read-only boot of openemu 1 (`design/bench/phase0/run-spikes.sh`). Everything
they changed in Android, from root and properties to settings, overlays and a framework restart,
went when that boot ended.

**S0. Yes: the platform certificate is AOSP's public test certificate.**

- The certificate that signs `/system/framework/framework-res.apk` is byte for byte AOSP's
  `build/make/target/product/security/platform.x509.pem`, in the v1 signature and in the v2/v3
  signing block: serial `00b3998086d056cffa`, SHA-256
  `c8a2e9bccf597c2fb6dc66bee293fc13f2fc47ec77bc6b2b0d52c11f51192ab8`
  (`design/bench/phase0/s0-cert.ps1`).
- 41 of openemu 1's 136 packages are signed with it, among them SystemUI, Settings, Phone, the
  package installer, the permission controller and Shell.
- AOSP publishes the matching private key. Any APK signed with it is part of the platform on this
  image: it gets every `signature` permission and may even run as the system user
  (`android.uid.system`). Users install APK files on this image.
- Track A can sign our agent with that key (S3). Only Track B, with our own keys, closes the door.

**S1. Yes, and two of the three need no overlay at all.**

- **Overlays.** The image ships five static overlays in `/product/overlay`, all applied at boot. The
  one for the framework (`android`) is enabled, so ours can work the same way. The one for SystemUI
  is not applied (`STATE_NO_IDMAP`): check an overlay for SystemUI on the image before Phase 1
  relies on one.
- **Navigation bar.** The framework's `config_showNavigationBar` is already `false`. The bar is there
  because the emulator sets `qemu.hw.mainkeys=0` from `hw.mainKeys=no`. Set to 1, the bar is gone:
  20 navigation-bar windows before and none after, and the screenshot agrees. `hw.mainKeys=yes`
  is enough, as Phase 1 assumed.
- **Accent colour.** Switching on one of the image's own accent overlays
  (`com.android.theme.color.orchid`, category `android.theme.customization.accent_color`) turned
  Quick Settings from teal (`#008577`) to orchid at once. Our palette can be an overlay of the same
  kind. Make it static, so that SystemUI's theme logic cannot switch it off.
- **Status bar.** The `icon_blacklist` secure setting hid the Wi-Fi, mobile and battery icons at
  once. Provisioning can set it, as it sets the animation scales.
- **Font.** `config_bodyFontFamily` is `sans-serif`, so pointing `sans-serif` at Inter in
  `fonts.xml` reaches the whole system.
- Screenshots: `design/bench/phase0/s1-s2-screens.jpg`.

**S2. Very likely yes, but not proven.**

- Launcher3 is the image's Recents: `config_recentsComponentName` and the activity manager both
  name `com.android.launcher3/com.android.quickstep.RecentsActivity`.
- That activity is how QuickStep shows Recents when another app is Home. Launcher3's
  `OverviewComponentObserver` watches the default Home and switches to it when Home is another app.
  Today it reports `isDefaultHome=true` and `homeAndOverviewSame=true`.
- The rail's Recents button (`KEYCODE_APP_SWITCH`, sent as `AppSwitch` over gRPC) opens Launcher3's
  Recents with and without the navigation bar.
- Not tried: another app as Home. Apart from Launcher3, the image's only Home is Settings'
  `FallbackHome`, which covers start-up. Our own Home proves it in Phase 2. A small open-source
  launcher could prove it sooner, but that needs a download.

**S3. A task listener, which needs the platform signature. Usage events are the fallback.**

| Route | When it tells us | Needs (protection level on this image) |
|---|---|---|
| Task listener: `ActivityTaskManager.registerTaskStackListener` | At once | `MANAGE_ACTIVITY_STACKS`: `signature` |
| Process observer: `IActivityManager.registerProcessObserver` | At once, per process | `SET_ACTIVITY_WATCHER`: `signature` |
| Usage events: `UsageStatsManager.queryEvents` | When polled | `PACKAGE_USAGE_STATS`: `signature\|privileged\|development\|appop` |
| Running tasks: `ActivityManager.getRunningTasks` | When polled | `REAL_GET_TASKS`: `signature\|privileged` |
| Accessibility service | At once | The user, or `WRITE_SECURE_SETTINGS` (`signature\|privileged\|development`), switches it on |

- A privileged app on its own gets only the polled routes. Both instant routes need the platform
  signature: AOSP's public key on Track A (S0), our own on Track B. A platform-signed app may also
  use Android's hidden APIs, as the task listener requires.
- An accessibility service is instant, but it switches accessibility on for the whole system. Every
  app then pays for the events and can see the service, and some games' anti-cheat checks for one.
  Not recommended.
- `ro.control_privapp_permissions=enforce`. Every privileged permission the agent asks for must be
  in an allowlist file (`/system/etc/permissions/privapp-permissions-openemu.xml`), or Android does
  not boot.
- **Today's poll is expensive.** One `dumpsys activity activities` costs Android about 65 ms of CPU,
  about 40 ms of it in `system_server`, and takes about 225 ms. Every 3 s that is about 2 % of one
  core. That is more than everything else Android does at idle: the baseline's 0.2 % of six cores
  is about 1.4 % of one. An agent that is told removes this cost.

**S4. Yes: Android 17's image is still ext4, laid out like Android 11's** (answered 4 December 2026).
Google's `x86_64-37.0_r06.zip` (866 MB, SHA-1 as in `sys-img2-3.xml`) went into a scratch folder and
was read without unpacking it (`design/bench/phase0/partitions.py`). Nothing installed changed.

| | Android 11 (API 30), openemu 1's base | Android 17 (API 37.0, r06) |
|---|---|---|
| Disk | GPT: `vbmeta`, `super` 3,080 MB | GPT: `vbmeta`, `super` 2,408 MB |
| Logical partitions (LP metadata 10.0) | 1,448 MB used, 1,624 MB unused | 1,871 MB used, 529 MB unused |
| `system` | ext4, 1,012 MB: 64 MB and 56 inodes free | ext4, 1,091 MB: 64 MB and 90 inodes free |
| `system_ext` | ext4, 100 MB: 0.3 MB free | ext4, 227 MB: 0.7 MB free |
| `product` | ext4, 248 MB: 0.8 MB free | ext4, 422 MB: 1.3 MB free |
| `vendor` | ext4, 64 MB: 0.2 MB and 1 inode free | ext4, 94 MB: 0.3 MB and 2 inodes free |
| New | | `system_dlkm`, the kernel's modules: EROFS, 7.6 MB |
| Security patch | 2021-08-05 | **2026-08-05** |
| Build | `userdebug`, `test-keys` | `userdebug`, `test-keys` |
| Emulator it needs | | 37.2.11 (the development PC has 37.1.11) |

- Every partition the builder edits is ext4 with the same features as on Android 11
  (`shared_blocks`, `dir_index`). The image carries the same `VerifiedBootParams.textproto` that
  the builder already rewrites (`crates/oe-formats/src/avb.rs`). The one EROFS partition,
  `system_dlkm`, holds kernel modules, which the builder never touches.
- Room is as tight as on Android 11, so it has to come from removals, as openemu 1's did. `super` has
  529 MB unused, which only a builder that can grow logical partitions could use (`lp.rs` only
  reads).
- Not checked yet:
  - whether any stock directory is htree-indexed (`dir_index` allows it; on Android 11 none was);
  - everything above the file system: the app's provisioning, the `dumpsys` output it parses, and
    Android 12 to 17's permission changes. For example, S3's `MANAGE_ACTIVITY_STACKS` became
    `MANAGE_ACTIVITY_TASKS`.
- So moving Track A to Android 17 looks possible, and it would move the security patch from 2021 to
  2026. It stays `test-keys` (S0), so it does not replace Track B.

**S5. Waiting for a build machine** (decision 2).

---

## Phase 1: our look (Track A, recipes openemu 2 and 3; medium)

- ~~**Boot animation.**~~ *Dropped on 2026-12-04: it would never be seen.* The app starts the
  emulator with `-no-boot-anim` (`crates/oe-engine/src/sdk/avd_config.rs`), and until Android is
  ready it shows its own boot screen ("Booting Android.", `crates/oe-ui/src/views/device.rs`), not
  Android's. Our brand during a cold boot belongs on that screen, which is app work.
- **Our font.** The app uses Inter (`crates/oe-ui/src/main.rs`, SIL Open Font Licence). Put it in
  `/system/fonts` and point Android's `sans-serif` at it in `fonts.xml`, so Android's text matches
  the app's. That takes about 1 MB: three weights of about 325 KB. *Done on 2026-12-05, in recipe
  2: one copy of Inter in `crates/oe-formats/assets/fonts/`, shared with the app and pinned by
  SHA-256 (`fonts.rs`); `Source::Font`, and `Source::FontLicence` for
  `/system/media/openemu/Inter-OFL.txt`; the `fonts.xml` edit (`fonts_xml.rs`), which keeps Roboto
  right behind Inter as the first fallback; and `Transform::InterSansSerif`, which validation
  refuses unless the recipe creates the three font files. Measured on the stock image:
  `/system/fonts` is a linear directory (259 entries in 3 blocks), so the ext4 editor can add to
  it, and its fonts are `system_file`, mode 0644. On a cold boot of recipe 2 (below), zygote,
  `system_server` and SystemUI map the three Inter files with Roboto behind them, logcat has no
  font errors, and Settings draws in Inter.*
- **Our colours.** An overlay carries the app's palette into Android's accent and surfaces. Per S1,
  it is a static overlay for `android`, like the image's own in `/product/overlay`.
- **No navigation bar.** The app's rail already has Back, Home and Recents. Set `hw.mainKeys=yes`
  in the AVD settings, with no image change. Games get the bar's 48 dp back. *Done:
  `android/config/avd_config.ini`, for every profile. A device's first start after the change may
  cold-boot once, because its snapshot was saved with the bar.*
- **A status bar for a PC**: no SIM, mobile-signal, airplane or battery icons, through the
  `icon_blacklist` setting at provisioning (S1). *Done: `ROM_SETTINGS` in
  `crates/oe-engine/src/sdk/provision.rs`.*
- **About**: Settings → About names openemu OS, its version and OpenEmulator One.
- **Defaults for a PC**: no lock screen, no screen timeout, no haptics and no ringtones. Removing
  the ringtone files also frees space. *Provisioning already turned off the lock screen and the
  timeout; it now also turns off touch sounds, dial-pad tones, the charging sound and haptics.
  Done on 2026-12-05 in recipe 3: the 102 ringtones (5.8 MiB) are gone, and provisioning deletes
  the default ringtone that a device set up on an older image keeps (below).*

**Builder work:**

- a new `Source` kind for files kept in `android/openemu/` and pinned by SHA-256; *done another
  way: the fonts are built into the binary from `crates/oe-formats/assets/fonts/`, so the app and
  the builder share one copy and a build reads nothing from disk;*
- a `fonts.xml` edit; *done;*
- parent directories other than `/system`; *done: recipe 2 lists the measured `/system/fonts` in
  `stock_dirs`;*
- recipe version 2; *done: Inter as Android's typeface. It builds in 15.5 s from a copy of the
  stock image, and `cargo xtask rom-check` passes;*
- recipe version 3; *done: no ringtones. Debloat already removed whole directories, so the
  product volume's `/media/audio/ringtones` goes the way an app does. It builds in 21 s, and
  `rom-check` passes.*

**Done when:**

- a cold boot lands on Android in Inter with our colours, no navigation bar and a clean status bar;
  *a cold boot of recipe 2 shows all of it but the colours (below);*
- `cargo xtask rom-check` passes; *it does on recipes 2 and 3;*
- no Phase 0 number gets worse. *Recipes 2 and 3 keep them. Occasional disk-write stalls, so far
  only in recipe 2's runs, come from the PC's side of the emulator's disk, not from Android
  (below).*

### Recipe 2 results (5 December 2026)

Recipe 2 (ROM `cbf27f47…`) was built in a scratch folder from a copy of the stock image
(`OPEN_EMULATOR_DOWNLOAD_ROOT`), so nothing installed changed. It was booted cold and read-only on
the openemu AVD with `-sysdir`, as `cargo xtask bench rom --sysdir` now does. A game was open but
idle on the PC throughout.

- **Android draws in Inter.** zygote, `system_server` and SystemUI map the three Inter files with
  Roboto behind them, logcat has no font errors, and Settings and About are in Inter
  (`design/bench/phase1/recipe2-screens.jpg`).
- **No navigation bar, and a status bar for a PC.** Started with `qemu.hw.mainkeys=1`, which
  `hw.mainKeys=yes` gives, Android has no navigation-bar window. (This PC's AVD still says `no`
  until the app next writes its settings.) Provisioning's ten settings all read back, and the
  status bar then shows only the clock and Wi-Fi.
- **Phase 0's numbers hold.** openemu 2, then openemu 1, benched back to back
  (`design/bench/rom-openemu-v{1,2}-2026-12-05.json`); cold boots over all of the day's bench runs:

| | openemu 1 | openemu 2 |
|---|---|---|
| Cold boot: boot completed, then a window has focus (median of 4 and 6 boots) | 39.4 s, 40.9 s | 39.9 s, 41.2 s |
| RAM used at idle (`dumpsys meminfo`) | 918 MB | 925 MB |
| Processes at idle: user space, of all; packages | 115 of 274; 136 | 115 of 271; 136 |
| Guest CPU at idle; the emulator's CPU on the PC, of one core | 0.2 %; 8.6 % | 0.2 %; 9.3 % |
| Settings: cold start, warm start | 750 ms, 188 ms | 725 ms, 174 ms |
| Settings scroll, a round: frames; late to the screen; p90 / p99 | 877; 0.23 %; 10 / 20 ms | 757; 0.62 %; 9 / 19 ms |
| One `input tap` over adb | 742 ms | 724 ms |
| CPU: md5 of 128 MiB | 495 ms | 461 ms |
| Disk: write 256 MiB, second and third write | 715, 704 ms | 700, **3,794** ms |

- **RAM** is the one steady move: 916 to 919 MB on openemu 1 in three runs (Phase 0's and two
  today), 919 to 925 MB on openemu 2 in three. A few MB, under 1 %.
- **Scrolling is as fast.** Inter draws about 10 % fewer frames a round (739 to 830, against 835
  to 900 with Roboto), but its frames take as long: in the median round, p50 is 7 to 8 ms and p90
  9 to 10 ms with either font. Frames late to the screen are noise: openemu 2 had 16 to openemu
  1's 5 in the pair above, then 2 to 11 in four more boots alternating from one folder. In one
  boot of openemu 2, putting the stock `fonts.xml` back over ours (a bind mount, then a framework
  restart) and then taking it away again changed neither them nor the jank.
- **The emulator's numbers on the PC** (idle CPU, private memory) matched within a run's noise.
- **Disk writes are the same, with a loose end on the PC's side.** In each paired test the steady
  writes overlap: with both images in one folder, 767 to 804 ms on openemu 1 and 756 to 816 ms on
  openemu 2. But in 3 of 8 boots of openemu 2 one or two writes stalled, for 1.3 to 5.1 s, and in
  none of 8 boots of openemu 1. Android is not the cause: over two idle minutes neither image wrote
  anything, every test write put exactly its 256 MiB on the data disk, and nothing else wrote but
  the file system's journal, alike on both. That leaves the PC's side of the emulator's disk. All
  three stalls falling on openemu 2 has about a one-in-ten chance of being luck; later runs should
  watch for them.

### Recipe 3 results (5 December 2026)

Recipe 3 (ROM `a02dc967…`) is recipe 2 without the ringtones. It was built and checked as recipe 2
was, then booted cold, read-only and with `-no-audio` on two devices: the openemu AVD, which had
the ringtones, and a new AVD in a scratch folder, wiped first, which is what a new user gets.

- **The ringtones are gone and the other sounds stay.** `/product/media/audio` keeps its 23
  alarms, 75 notification sounds and 24 UI sounds. The product volume has 1,486 more free blocks
  (5.8 MiB) and 103 more free inodes.
- **A new device has no default ringtone, and nothing misses it.** `ro.config.ringtone` still
  names `Ring_Synth_04.ogg` (in the product volume's `build.prop`), but Android sets a default only
  when its media scan finds the file. The ringtone setting stays empty, and the notification and
  alarm defaults are set as before. Settings → Sound shows "Phone ringtone: None", the picker
  offers "None" and "Add ringtone", and a call from the emulator's console is not rung
  (`SKIP_RINGING … isRingtonePresent=false`). No crashes, ANRs or sound errors.
- **A device that had them keeps one setting from before.** Its first media scan deleted the 98
  rows of the missing files, so its picker matches a new device's. But its ringtone setting still
  named one of those rows, and Settings showed "Phone ringtone: 54", the row's number. Provisioning
  runs again after every ROM change, and on a ROM without ringtones it now deletes that setting
  (`NO_RINGTONE` in `crates/oe-engine/src/sdk/provision.rs`). Run on that device, it brought
  Settings to "None" and left the call unrung, as on a new device
  (`design/bench/phase1/recipe3-sounds.jpg`).
- **Phase 0's numbers hold.** openemu 3, then openemu 1, benched back to back
  (`design/bench/rom-openemu-v3-2026-12-05.json` and `rom-openemu-v1-2026-12-05-b.json`), with the
  cold boots of that pair and of four more rounds, alternating, both images in one scratch folder:

| | openemu 1 | openemu 3 |
|---|---|---|
| Cold boot: boot completed, then a window has focus (median of 6 boots) | 41.2 s, 42.3 s | 40.9 s, 42.5 s |
| RAM used at idle (`dumpsys meminfo`) | 917 MB | 920 MB |
| Processes at idle: user space, of all; packages | 115 of 275; 136 | 115 of 274; 136 |
| Guest CPU at idle; the emulator's CPU on the PC, of one core | 0.1 %; 12.5 % | 0.2 %; 9.4 % |
| Settings: cold start, warm start | 692 ms, 158 ms | 728 ms, 161 ms |
| Settings scroll, a round: frames; late to the screen; p90 / p99 | 870; 0.12 %; 10 / 21 ms | 767; 0.53 %; 10 / 16 ms |
| One `input tap` over adb | 778 ms | 734 ms |
| CPU: md5 of 128 MiB | 490 ms | 502 ms |
| Disk: write 256 MiB, second and third write | 749, 681 ms | 726, 716 ms |

- **Boot is as fast.** In the bench pair openemu 3's median was 1.6 s behind, most of it from one
  slow first boot (44.4 s; a run's first boot is often its slowest). In the four alternating
  rounds openemu 3 was ahead three times, with medians of 40.9 s against 41.3 s.
- **The rest is the font or noise.** RAM is 3 MB up, as with recipe 2. Inter again draws fewer
  frames a round at the same frame times, and frames late to the screen are as noisy as recipe 2
  showed. Settings started 36 ms slower and a tap answered 44 ms faster, both inside a run's
  spread.
- **No disk-write stalls** on either image this time. One run each is not enough to close
  recipe 2's loose end.

---

## Phase 2: Android that knows the app (Track A; large)

**Clipboard first.** Share it with Windows through the emulator's gRPC `setClipboard` and
`streamClipboard`. It needs no agent, so it can ship before everything else.

**The agent** is a small privileged app built into the image at
`/system/priv-app/OpenemuAgent`, with its permissions in an allowlist file. It is signed with the
platform key, so that it can use a task listener (S3). It:

- tells the app which app is in front the moment it changes, instead of the 3-second poll;
- lists installed apps with their names and icons and whether each is a game, so the Apps tab and
  key mapping show real icons;
- launches apps directly, instead of through `monkey`;
- is also a keyboard (IME) that takes text from the app, so that typing and "Type my password" work
  for every character;
- reports the display, the device state and the signed-in account when they change.

How it talks to the app:

- Over adb, on a local socket that the app's own adb client opens (`localabstract:openemu-agent`).
  It accepts connections only from adb's shell user.
- Where there is no agent (Fast, Google apps, Play Store), the app falls back to today's commands.
- Input stays on gRPC, which reaches Android in about a fifth of a millisecond, so the agent does
  not duplicate it (`design/openemu-rom.review.md` warns against that).

**Our Home screen.** A launcher in the app's style: Inter and the same palette, a row of recent
games above a grid of apps, and no Google search bar. Launcher3 stays only to provide Recents (S2).

**Toolchain.**

- These are Android apps written in Kotlin and built with Gradle in `android/apps/`, which is empty
  today.
- CI builds them, signs them with our release key and publishes them.
- The Rust build embeds the published APKs by SHA-256, so `cargo build` still needs no Java.

**Done when:**

- key mapping switches the moment a game comes to the front;
- the Apps tab shows real icons;
- "Type my password" types a password with spaces and accented letters;
- Home is ours;
- with the agent removed, everything still works as it does today.

---

## Phase 3: smooth, for years (medium, then ongoing)

- **One virtual device.** Define OpenEmulator One in one place, with its own hardware profile
  instead of `pixel_4`:
  - display presets: today's portrait phone, plus a landscape one for games;
  - memory tiers set by the PC's RAM;
  - processors set by the PC's;
  - the PC's graphics card.

  Tune the system for exactly that device.
- **A performance budget.** Fixed limits on the low-end reference: idle RAM used, processes at idle,
  idle CPU, snapshot start, and Settings at 60 fps. `cargo xtask bench --budget` fails a release
  that misses any of them. This is Apple's discipline: nothing new runs in the background unless it
  fits.
- **Tuning, each change measured against Phase 0:**
  - memory: the Dalvik heap per memory tier, the low-memory killer, zram;
  - compiling apps ahead of time while the device is idle. Provisioning already compiles Settings
    and SystemUI (`crates/oe-engine/src/sdk/provision.rs:131`). Extend that to our apps, and to
    games after they install;
  - the graphics path.
- **Animations back on.** Our ROM turns them off entirely today. The screen now streams at a steady
  60 fps, so measure animations at 0.5 and at 1.0. What feels like Apple is smooth motion, not no
  motion.
- **Every update for every user.** The virtual device is the same on every PC, so no user is ever
  left behind. Updates keep apps and data, as the builder already does, and cost one cold boot.

**Done when** the budget is written down, one command enforces it, and the latest openemu recipe
meets it on the reference PC.

---

## Phase 4: openemu OS from source (Track B; largest)

**What it gives:**

- **our own private release keys**, so no outside app can claim system rights;
- a **`user` build** for releases, instead of a debug build;
- **current security patches**, rebuilt each time AOSP publishes them;
- **the newest Android**, instead of 11;
- **an image we may ship**: Apache-2.0, plus GPL parts such as the kernel, whose source we publish;
- **changes the builder cannot make**:
  - SystemUI and Settings made for a PC;
  - the agent as a real system service, with its own SELinux policy;
  - system apps compiled ahead of time, for a faster first boot;
  - partitions sized as we need;
- **a faster first run**: the app downloads our image, so the PC builds nothing.

**How:**

- An AOSP product, `openemu_x86_64`, in our own device tree, built on the emulator target that
  Google maintains, with the `android/openemu/` layer built in.
- A Linux build machine, rented by the hour or as a monthly server, and a build script in this
  repository.
- The image is published with our signature, and the app downloads and verifies it.
- A new kind of profile in the app, "download our image", next to "build from Google's image".

**What it does not solve on its own:**

- **ARM games.** No open ARM translator exists. The options:
  - graft Google's translator into room we leave in our image, taken from the user's own Google
    APIs download. That is personal use, like `openemu-compat` today;
  - license a translator;
  - support x86 apps only.
- **Google Play.** It is not in our image. The options:
  - keep the Play Store version on Google's image;
  - add microG, which needs a small framework patch that a source build can carry;
  - get a Google agreement. BlueStacks, LDPlayer and Genymotion all hold one (`LICENSING.md:34`).

**Done when** an openemu OS image built on the build machine boots in the app, passes `rom-check`
and the Phase 3 budget, and carries a current security patch.

---

## Phase 5, later: what runs it

Apple also makes what runs its system. What runs ours is Google's emulator, and it works well.

- **Build the emulator from source.** It is open source, so building it ourselves would let us ship
  it and brand it too.
- **Replace it** with `open-vmm` or crosvm. That is years of work (`LICENSING.md`,
  `design/roadmap.md`).

Not now. Revisit when the emulator blocks something concrete, such as shipping with no Google
download at all.

---

## Decisions that are not engineering's

1. **Names.** openemu OS and OpenEmulator One, or others.
2. **A Linux build machine for spike S5.** Recommended: it decides Track B.
3. **ARM games and Google Play in a product that is sold.** Get legal advice first, before selling
   anything that includes Google's translator or Google's apps (`LICENSING.md`).
4. **Android version.** Recommended: build Track B on the newest Android. For Track A, S4 found
   that Google's Android 17 image fits the builder and has a 2026 security patch instead of 2021.
   Decide whether Track A moves there before Phase 1 builds on Android 11, or after.
5. **Animations.** Turn them back on if Phase 3's measurements agree.

## Order

1. Phase 0: the baseline and spikes S0 to S4 are done (3 and 4 December 2026). Start S5 once a
   build machine is approved.
2. Phase 1: our look. Recipe 2 (Inter), the navigation bar, the status bar and recipe 3 (no
   ringtones) are done and checked (5 December 2026). Left: our colours and About.
3. Phase 2: the clipboard, then the agent, then Home.
4. Phase 3: the budget, the tuning, the animations.
5. Phase 4: shaped by S5's answer.

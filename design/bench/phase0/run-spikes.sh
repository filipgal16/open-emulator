#!/usr/bin/env bash
# Phase 0 spikes S0-S3 (design/openemu-os.md) on a read-only openemu instance on port 5580.
# Run with Git Bash on the PC that has the app's SDK and AVDs, with no other emulator on 5580.
#
# Android's own writes never reach the AVD: -read-only keeps them in temporary files the emulator
# deletes on exit, and -no-snapshot-save leaves default_boot as it is. Everything below (adb root,
# setprop, settings, overlays, the framework restart) lives only in this one boot. The emulator
# itself still updates its own bookkeeping files in the AVD folder (see design/openemu-os.md,
# "Phase 0 results").
#
# As run on 2026-12-03, except that S0's two pulls then failed (Git Bash path conversion, and no
# root yet) and were redone on a second boot; both are fixed here.
#
# usage: run-spikes.sh <output dir>
set -u
OUT=$(cygpath -u "$1")
mkdir -p "$OUT"
ROOT=$(cygpath -u "$LOCALAPPDATA")/open-emulator
SDK="$ROOT/sdk"
ADB="$SDK/platform-tools/adb.exe"
EMU="$SDK/emulator/emulator.exe"
S=emulator-5580

log() { echo "[$(date +%H:%M:%S)] $*"; }
a() { "$ADB" -s "$S" "$@"; }
sh_() { "$ADB" -s "$S" shell "$@" 2>&1 | tr -d '\r'; }
shot() { a exec-out screencap -p > "$OUT/$1.png"; log "screenshot $1"; }
wait_boot() {
  local deadline=$((SECONDS + $1))
  until [ "$(sh_ getprop sys.boot_completed)" = 1 ]; do
    [ $SECONDS -gt $deadline ] && { log "boot timed out"; return 1; }
    sleep 1
  done
}
wait_focus() { # a window holds focus: the framework is up and drawing
  local deadline=$((SECONDS + $1))
  until sh_ dumpsys window | grep -qE "mCurrentFocus=Window\{"; do
    [ $SECONDS -gt $deadline ] && { log "no window took focus"; return 1; }
    sleep 1
  done
}
focus() { sh_ "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'; dumpsys activity activities | grep -E -m2 'ResumedActivity'"; }

if "$ADB" -s "$S" shell true >/dev/null 2>&1; then echo "$S is already running" >&2; exit 1; fi

# Process-scoped: these variables exist only for this script and the emulator it starts.
export ANDROID_SDK_ROOT=$(cygpath -w "$SDK") ANDROID_HOME=$(cygpath -w "$SDK") ANDROID_AVD_HOME=$(cygpath -w "$ROOT/avd")
# The app's own command line (emulator_args, generic device), plus read-only, no snapshot save, a
# port of its own, and the snapshot's 6 cores so Quick Boot can restore default_boot.
"$EMU" -avd OpenEmulator_API30_openemu -gpu host -accel on -no-boot-anim -no-metrics \
  -netdelay none -netspeed full -qt-hide-window -grpc 8580 -grpc-use-token \
  -read-only -no-snapshot-save -port 5580 -cores 6 -memory 3072 > "$OUT/emulator.log" 2>&1 &
EMU_PID=$!
WIN_PID=$(cat /proc/$EMU_PID/winpid 2>/dev/null)
log "emulator started (pid $WIN_PID)"
stop_emulator() {
  a emu kill >/dev/null 2>&1
  local deadline=$((SECONDS + 60))
  while kill -0 $EMU_PID 2>/dev/null; do
    if [ $SECONDS -gt $deadline ]; then taskkill //T //F //PID "$WIN_PID" >/dev/null 2>&1; break; fi
    sleep 1
  done
  log "emulator stopped"
}
trap stop_emulator EXIT
"$ADB" start-server >/dev/null 2>&1
wait_boot 300 && wait_focus 120 || exit 1
log "booted"
sleep 15 # let the restored or fresh boot settle
# Root (a userdebug build allows it) for the SELinux file below and for setprop in S1.
a root >/dev/null 2>&1; sleep 3; a wait-for-device; sleep 2
echo "id: $(sh_ id)" > "$OUT/s1-root.txt"

# ------------------------------------------------------------------ S0: the platform certificate
log "S0"
for p in ro.build.fingerprint ro.build.display.id ro.build.type ro.build.tags ro.build.version.security_patch ro.openemu.rom.version; do
  echo "$p=$(sh_ getprop $p)"
done > "$OUT/s0-props.txt"
# MSYS_NO_PATHCONV: without it Git Bash rewrites /system/... into a Windows path before adb sees it.
MSYS_NO_PATHCONV=1 "$ADB" -s "$S" pull /system/framework/framework-res.apk "$(cygpath -w "$OUT/framework-res.apk")" >/dev/null
MSYS_NO_PATHCONV=1 "$ADB" -s "$S" pull /system/etc/selinux/plat_mac_permissions.xml "$(cygpath -w "$OUT/plat_mac_permissions.xml")" >/dev/null
# Then: powershell -File s0-cert.ps1 -Dir <output dir>, with aosp-platform.x509.pem copied there.
# Which packages share the platform certificate: same signature hash as package "android".
sh_ dumpsys package packages > "$OUT/s0-dumpsys-packages.txt"
awk '
  /^  Package \[/ { pkg = $2; gsub(/[\[\]]/, "", pkg); path = "" }
  /^    codePath=/ { path = substr($0, index($0, "=") + 1) }
  # "signatures=PackageSignatures{9fbbe0c version:2, signatures:[53bdb1f2], past signatures:[]}"
  index($0, ", signatures:[") > 0 {
    s = substr($0, index($0, ", signatures:[") + 14); s = substr(s, 1, index(s, "]") - 1)
    if (pkg != "") print s "\t" pkg "\t" path
    pkg = ""
  }
' "$OUT/s0-dumpsys-packages.txt" | sort > "$OUT/s0-signers.tsv"

# ------------------------------------------------------------------ S3: foreground app, permissions
log "S3"
sh_ pm list permissions -f > "$OUT/s3-permissions-raw.txt"
PERMS="PACKAGE_USAGE_STATS OBSERVE_APP_USAGE REAL_GET_TASKS GET_TASKS MANAGE_ACTIVITY_STACKS MANAGE_ACTIVITY_TASKS
SET_ACTIVITY_WATCHER BIND_ACCESSIBILITY_SERVICE WRITE_SECURE_SETTINGS WRITE_SETTINGS QUERY_ALL_PACKAGES
INTERACT_ACROSS_USERS INTERACT_ACROSS_USERS_FULL READ_FRAME_BUFFER INJECT_EVENTS SYSTEM_ALERT_WINDOW
INTERNAL_SYSTEM_WINDOW STATUS_BAR STATUS_BAR_SERVICE START_TASKS_FROM_RECENTS REORDER_TASKS REMOVE_TASKS
CHANGE_CONFIGURATION BIND_NOTIFICATION_LISTENER_SERVICE ACCESS_NOTIFICATIONS MANAGE_ROLE_HOLDERS
GRANT_RUNTIME_PERMISSIONS SET_PREFERRED_APPLICATIONS MANAGE_APP_OPS_MODES UPDATE_APP_OPS_STATS
READ_LOGS DUMP READ_CLIPBOARD_IN_BACKGROUND"
awk -v want="$PERMS" '
  BEGIN { n = split(want, w, /[ \n]+/); for (i = 1; i <= n; i++) if (w[i] != "") { keep["android.permission." w[i]] = 1; order[++k] = "android.permission." w[i] } }
  /^\+ permission:/ { name = substr($0, index($0, ":") + 1); cur = (name in keep) ? name : "" }
  cur != "" && /protectionLevel:/ { lvl = $0; sub(/^ *protectionLevel:/, "", lvl); found[cur] = lvl; cur = "" }
  END { for (i = 1; i <= k; i++) printf "%-50s %s\n", order[i], (order[i] in found) ? found[order[i]] : "(not on this image)" }
' "$OUT/s3-permissions-raw.txt" > "$OUT/s3-permissions.txt"
{
  echo "ro.control_privapp_permissions=$(sh_ getprop ro.control_privapp_permissions)"
  echo "hidden_api_policy=$(sh_ settings get global hidden_api_policy)"
  echo "--- privapp whitelists"
  sh_ 'ls /system/etc/permissions /product/etc/permissions /system_ext/etc/permissions /vendor/etc/permissions 2>&1 | grep -iE "privapp|^/"'
  echo "--- priv-app dirs"
  sh_ 'ls /system/priv-app /product/priv-app /system_ext/priv-app 2>&1'
} > "$OUT/s3-privapp.txt"
# What the app's 3-second foreground poll costs the guest.
SS=$(sh_ pidof system_server)
ss_jiffies() { sh_ "cat /proc/$SS/stat" | awk '{print $14 + $15}'; }
guest_busy() { sh_ "head -1 /proc/stat" | awk '{print $2 + $3 + $4 + $7 + $8 + $9}'; }
t0=$(ss_jiffies); g0=$(guest_busy); w0=$(date +%s%N)
sleep 10
t1=$(ss_jiffies); g1=$(guest_busy); w1=$(date +%s%N)
for i in $(seq 10); do sh_ "dumpsys activity activities | grep -E -m1 'ResumedActivity'" >/dev/null; done
t2=$(ss_jiffies); g2=$(guest_busy); w2=$(date +%s%N)
{
  echo "idle 10 s: system_server $(( (t1 - t0) * 10 )) ms CPU, guest $(( (g1 - g0) * 10 )) ms CPU, wall $(( (w1 - w0) / 1000000 )) ms"
  echo "10 polls:  system_server $(( (t2 - t1) * 10 )) ms CPU, guest $(( (g2 - g1) * 10 )) ms CPU, wall $(( (w2 - w1) / 1000000 )) ms"
} > "$OUT/s3-poll-cost.txt"

# ------------------------------------------------------------------ S2: Home and Recents
log "S2"
{
  echo "--- HOME activities"; sh_ cmd package query-activities --brief -a android.intent.action.MAIN -c android.intent.category.HOME
  echo "--- HOME resolves to"; sh_ cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME
  echo "--- HOME role"; sh_ cmd role get-role-holders android.app.role.HOME
  echo "--- recents"; sh_ "dumpsys activity recents | grep -iE 'mRecentsComponent|mRecentsUid|RecentsComponent'"
  echo "--- launcher packages"; sh_ "pm list packages -f | grep -iE 'launcher|quickstep|provision|home'"
  echo "--- Launcher3"; sh_ "dumpsys package com.android.launcher3 | grep -E 'codePath|versionName|RecentsActivity|TouchInteractionService|pkgFlags|privateFlags' | head -20"
  echo "--- TouchInteractionService"; sh_ "dumpsys activity service com.android.launcher3/com.android.quickstep.TouchInteractionService | grep -iE 'home|overview|recents|navbar|mode' | head -30"
} > "$OUT/s2-home-recents.txt"
sh_ am start -W -n com.android.settings/.Settings >/dev/null; sleep 2
sh_ input keyevent KEYCODE_APP_SWITCH; sleep 3
shot s2-recents-with-navbar
focus > "$OUT/s2-recents-with-navbar.txt"
sh_ input keyevent KEYCODE_HOME; sleep 2

# ------------------------------------------------------------------ S1: overlays and the look
log "S1"
sh_ cmd overlay list > "$OUT/s1-overlay-list.txt"
sh_ dumpsys overlay > "$OUT/s1-dumpsys-overlay.txt"
sh_ 'ls -l /product/overlay /system/overlay /system_ext/overlay /vendor/overlay 2>&1' > "$OUT/s1-overlay-dirs.txt"
{
  for r in bool/config_showNavigationBar integer/config_navBarInteractionMode string/config_recentsComponentName \
           color/accent_device_default_light color/accent_device_default_dark string/config_bodyFontFamily \
           string/config_headlineFontFamily dimen/status_bar_height dimen/navigation_bar_height bool/config_dreamsSupported; do
    echo "android:$r = $(sh_ cmd overlay lookup android android:$r)"
  done
  echo "--- props"; sh_ 'getprop | grep -iE "mainkeys|qemu.hw|overlay|theme"'
  echo "--- settings"; sh_ 'settings list secure | grep -iE "icon_blacklist|navigation_mode|theme"'
} > "$OUT/s1-lookups.txt"

shot s1-0-home
sh_ cmd statusbar expand-settings; sleep 2; shot s1-0-quicksettings; sh_ cmd statusbar collapse; sleep 1

# (b) status bar icons: a secure setting, no overlay needed
sh_ settings put secure icon_blacklist "mobile,wifi,battery,airplane,ethernet,volume,alarm_clock,rotate,headset,location,data_saver,hotspot,cast,zen,bluetooth"
sleep 2; shot s1-b-statusbar-trimmed

# (c) accent colour through a theme overlay that ships in /product/overlay
ACCENT=""
for c in orchid cinnamon space ocean green purple; do
  if grep -q "com.android.theme.color.$c\b" "$OUT/s1-overlay-list.txt"; then ACCENT=com.android.theme.color.$c; break; fi
done
[ -z "$ACCENT" ] && ACCENT=$(grep -oE "com\.android\.theme\.color\.[a-z]+" "$OUT/s1-overlay-list.txt" | head -1)
echo "accent overlay: ${ACCENT:-none on this image}" > "$OUT/s1-accent.txt"
if [ -n "$ACCENT" ]; then
  sh_ cmd overlay enable-exclusive --category "$ACCENT" >> "$OUT/s1-accent.txt"; sleep 3
  sh_ "cmd overlay list | grep -E 'theme.color'" >> "$OUT/s1-accent.txt"
  sh_ cmd statusbar expand-settings; sleep 2; shot s1-c-accent-quicksettings; sh_ cmd statusbar collapse; sleep 1
fi

# (a) no navigation bar: the property hw.mainKeys=yes sets, then a framework restart to read it
sh_ "dumpsys window | grep -ciE 'NavigationBar'" > "$OUT/s1-a-navbar-windows-before.txt"
sh_ setprop qemu.hw.mainkeys 1
sh_ stop; sleep 3; sh_ start
sleep 10; wait_focus 240 || log "framework did not come back"
sleep 10
sh_ wm dismiss-keyguard; sleep 2
sh_ "dumpsys window | grep -ciE 'NavigationBar'" > "$OUT/s1-a-navbar-windows-after.txt"
sh_ input keyevent KEYCODE_HOME; sleep 2
shot s1-a-no-navbar-home

# S2 again: the rail's Recents button with no navigation bar on screen
sh_ am start -W -n com.android.settings/.Settings >/dev/null; sleep 2
sh_ input keyevent KEYCODE_APP_SWITCH; sleep 3
shot s2-recents-no-navbar
focus > "$OUT/s2-recents-no-navbar.txt"
sh_ input keyevent KEYCODE_BACK; sleep 1
log "done"

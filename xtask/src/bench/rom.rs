//! `cargo xtask bench rom`: one repeatable measurement of an Android version, so that every later
//! change to our ROM has a number to beat (`design/openemu-os.md`, Phase 0).
//!
//! **It keeps the user's Android as it was.** Every start is `-read-only` and saves no snapshot:
//! the emulator keeps what Android writes in temporary files that go when it exits, and
//! `default_boot` is still what the next Quick Boot restores. Nothing is installed. The emulator
//! does still update its own files in the AVD folder (the last command line, the window position,
//! the snapshot's load count), and on 2026-12-03 the first snapshot start of a run also rewrote the
//! two disk overlays (`userdata-qemu.img.qcow2`, `encryptionkey.img.qcow2`). They stayed
//! consistent and the snapshot restored as before.
//!
//! What it records, in one JSON file that `--compare` reads back:
//! - snapshot starts (Quick Boot restoring `default_boot`) and cold boots, timed to
//!   `sys.boot_completed` and to a window holding focus, the events `bench paired` times;
//! - after the last cold boot has sat idle for `--settle` seconds (100, as the `openemu-compat`
//!   measurements in `design/openemu-rom.md` did): used and available RAM, processes, packages,
//!   and CPU in the guest and for the emulator's processes on the PC, over 20 seconds;
//! - then `emu-compare`'s suite on the same boot: app launches, UI frames while Settings scrolls,
//!   input over adb, screenshots, CPU and disk.
//!
//! The emulator starts the way the app starts it (`emulator_args`: no window of its own, the
//! screen on gRPC, the AVD's own GPU mode), on a port of its own so it cannot meet the app's.
//! Cold boots use the AVD's `config.ini`. Snapshot starts use the snapshot's own processor count
//! and memory, because Quick Boot does not restore a snapshot whose hardware differs: it
//! cold-boots instead, and the time says so.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use oe_engine::acceleration::detect_acceleration;
use oe_engine::env_file::{load_device, load_profile};
use oe_engine::host::{GpuMode, GuestTuning};
use oe_engine::layout::{native_root, SdkLayout};
use oe_engine::sdk::avd_config::{emulator_args, EmulatorArgsInput};

use super::compare::{self, median, num};
use super::{no_window, parse_args, poll_events, repo_root, run_capture, AdbCli, Parsed};

const USAGE: &str = "\
cargo xtask bench rom [--profile openemu] [--device generic] [--label <profile>] [--warm 3]
                      [--cold 2] [--settle 100] [--trials 3] [--port 5580] [--cores N] [--ram-mb N]
                      [--root DIR] [--timeout 300] [--out target/bench/rom-<label>.json] [--sysdir DIR]
cargo xtask bench rom --compare a.json b.json

Starts the profile's AVD read-only, so nothing is saved to it, and measures snapshot starts, cold
boots, idle RAM, processes and CPU, app launches, UI frames, CPU and disk. An adb server it had to
start, it stops again at the end.

--sysdir boots another system image under the same AVD: say a ROM that `rom-build` wrote under
another OPEN_EMULATOR_DOWNLOAD_ROOT, measured without installing it. Cold boots only, because the
AVD's snapshot was taken with its own image.";

/// How long idle CPU is sampled for.
const IDLE_WINDOW: Duration = Duration::from_secs(20);
const ADB_QUICK: Duration = Duration::from_secs(30);
/// A snapshot start slower than this did not restore the snapshot: Quick Boot fell back to a
/// cold boot, which takes 40 s or more.
const WARM_LIMIT_S: f64 = 20.0;

#[derive(Debug)]
struct Options {
    profile: String,
    device: String,
    label: String,
    warm: usize,
    cold: usize,
    settle: Duration,
    trials: usize,
    port: u16,
    cores: Option<u32>,
    ram_mb: Option<u32>,
    timeout: Duration,
    out: Option<PathBuf>,
    sysdir: Option<PathBuf>,
}

impl Options {
    fn parse(p: &Parsed) -> Result<Options, String> {
        let profile = p.str("profile").unwrap_or("openemu").to_owned();
        let port: u16 = p.int("port", 5580)?;
        // adb finds an emulator by its adb port, the console port plus one, from 5555 to 5585.
        if port % 2 != 0 || !(5554..=5584).contains(&port) {
            return Err(format!("--port must be an even number from 5554 to 5584, not {port}"));
        }
        let cold: usize = p.int("cold", 2)?;
        if cold == 0 {
            return Err("--cold must be at least 1: the idle and suite measurements run on the last cold boot".into());
        }
        let whole = |name: &str| -> Result<Option<u32>, String> {
            p.str(name).map(|v| v.trim().parse().map_err(|_| format!("--{name} needs a whole number, not `{v}`"))).transpose()
        };
        let sysdir = p.str("sysdir").map(PathBuf::from);
        let warm: usize = p.int("warm", if sysdir.is_some() { 0 } else { 3 })?;
        if sysdir.is_some() && warm > 0 {
            return Err("--sysdir starts cold only: the AVD's snapshot was taken with its own system image".into());
        }
        Ok(Options {
            label: p.str("label").unwrap_or(&profile).to_owned(),
            device: p.str("device").unwrap_or("generic").to_owned(),
            warm,
            cold,
            settle: Duration::from_secs(p.int("settle", 100)?),
            trials: p.int("trials", 3)?,
            port,
            cores: whole("cores")?,
            ram_mb: whole("ram-mb")?,
            timeout: Duration::from_secs(p.int("timeout", 300)?),
            out: p.str("out").map(PathBuf::from),
            sysdir,
            profile,
        })
    }
}

/// The flags every start adds to the app's own command line. Both kinds are read-only and save no
/// snapshot, which is what makes a run safe on the user's own AVD; a cold boot also skips the
/// snapshot load.
pub(crate) fn rig_args(mut base: Vec<String>, warm: bool, port: u16, cores: Option<u32>, ram_mb: Option<u32>) -> Vec<String> {
    base.push("-read-only".into());
    for flag in ["-no-snapshot-save", "-no-snapshot-load"] {
        if (warm && flag == "-no-snapshot-load") || base.iter().any(|a| a == flag) {
            continue;
        }
        base.push(flag.into());
    }
    base.extend(["-port".to_owned(), port.to_string()]);
    if let Some(cores) = cores {
        base.extend(["-cores".to_owned(), cores.to_string()]);
    }
    if let Some(ram_mb) = ram_mb {
        base.extend(["-memory".to_owned(), ram_mb.to_string()]);
    }
    base
}

/// A value from `config.ini` (`key=value`) or a snapshot's `hardware.ini` (`key = value`).
pub(crate) fn ini_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

/// A field of `/proc/meminfo` (`MemAvailable:  2734560 kB`), in kB.
pub(crate) fn meminfo_kb(text: &str, field: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// A total from `dumpsys meminfo` (`    Used RAM: 1,186,388K (1,008,152K used pss + ...)`), in kB.
pub(crate) fn dumpsys_ram_kb(text: &str, label: &str) -> Option<f64> {
    let line = text.lines().map(str::trim_start).find(|line| line.starts_with(label))?;
    let digits: String =
        line[label.len()..].trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == ',').filter(|c| *c != ',').collect();
    digits.parse().ok()
}

/// Busy and total jiffies from the `cpu` line of `/proc/stat`. Time spent running guests is
/// already inside `user` and `nice`, so only the first eight fields count.
pub(crate) fn cpu_jiffies(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let fields: Vec<u64> = line.split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
    if fields.len() < 5 {
        return None;
    }
    let total: u64 = fields.iter().take(8).sum();
    let idle = fields[3] + fields[4];
    Some((total - idle, total))
}

/// The share of time that was busy between two `/proc/stat` readings, in percent of all cores.
pub(crate) fn busy_percent(before: (u64, u64), after: (u64, u64)) -> f64 {
    let (busy, total) = (after.0.saturating_sub(before.0), after.1.saturating_sub(before.1));
    if total == 0 {
        f64::NAN
    } else {
        (1000.0 * busy as f64 / total as f64).round() / 10.0
    }
}

/// Non-empty lines, for counting `ps -A` rows and `pm list packages` entries.
pub(crate) fn line_count(text: &str) -> usize {
    text.lines().filter(|line| !line.trim().is_empty()).count()
}

/// Rows of `ps -A` that are user-space processes. Kernel threads, which are most of the list
/// and which no ROM change touches, have no address space of their own: their VSZ is 0.
pub(crate) fn user_process_count(ps: &str) -> usize {
    ps.lines().skip(1).filter(|line| line.split_whitespace().nth(3).is_some_and(|vsz| vsz != "0")).count()
}

/// `cpu_ms|private_bytes`, as the host sample prints it.
pub(crate) fn parse_host_sample(text: &str) -> Option<(f64, f64)> {
    let (cpu, memory) = text.trim().split_once('|')?;
    Some((cpu.trim().parse().ok()?, memory.trim().parse().ok()?))
}

/// The emulator's own lines about its snapshot, to say why a snapshot start cold-booted.
pub(crate) fn snapshot_lines(log: &str) -> Vec<String> {
    log.lines().filter(|line| line.to_ascii_lowercase().contains("snapshot")).map(|line| line.trim().to_owned()).take(4).collect()
}

/// The PC, as the facts of a run: processor, logical processors, RAM, mains or battery, and the
/// Windows power plan, which change every number here.
pub(crate) fn parse_host_facts(text: &str) -> Map<String, Value> {
    let fields: Vec<&str> = text.trim().split('|').map(str::trim).collect();
    let mut facts = Map::new();
    if fields.len() < 6 {
        return facts;
    }
    let ram_gb = fields[2].parse::<f64>().map_or(f64::NAN, |bytes| (bytes / 1_073_741_824.0 * 10.0).round() / 10.0);
    facts.insert("host_cpu".into(), Value::String(fields[0].to_owned()));
    facts.insert("host_logical_cpus".into(), fields[1].parse::<f64>().map_or(Value::Null, num));
    facts.insert("host_ram_gb".into(), num(ram_gb));
    facts.insert("host_power".into(), Value::String(fields[3].to_owned()));
    facts.insert("host_battery_pct".into(), fields[4].parse::<f64>().map_or(Value::Null, num));
    facts.insert("host_power_plan".into(), Value::String(fields[5].to_owned()));
    facts
}

fn powershell(script: &str) -> String {
    let args = ["-NoProfile", "-NonInteractive", "-Command", script].map(str::to_owned);
    run_capture("powershell", &args, Duration::from_secs(60)).text()
}

fn host_facts() -> Map<String, Value> {
    // Single quotes only: the script travels as one command-line argument.
    parse_host_facts(&powershell(
        r"Add-Type -AssemblyName System.Windows.Forms
$c = Get-CimInstance Win32_Processor | Select-Object -First 1
$m = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory
$s = [System.Windows.Forms.SystemInformation]::PowerStatus
$plan = ((powercfg /getactivescheme) -replace '^.*\((.*)\)\s*$', '$1')
'{0}|{1}|{2}|{3}|{4}|{5}' -f $c.Name.Trim(), $c.NumberOfLogicalProcessors, $m, $s.PowerLineStatus, [int]($s.BatteryLifePercent * 100), $plan",
    ))
}

/// CPU time used so far and private memory held now, summed over `root` and every process under
/// it: `emulator.exe` starts the virtual machine as a child of its own.
fn host_sample(root: u32) -> Option<(f64, f64)> {
    parse_host_sample(&powershell(&format!(
        r"$all = @(Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId)
$ids = @({root}); $edge = @({root})
while ($edge.Count -gt 0) {{ $edge = @($all | Where-Object {{ ($edge -contains $_.ParentProcessId) -and ($ids -notcontains $_.ProcessId) }} | ForEach-Object {{ $_.ProcessId }}); $ids += $edge }}
$cpu = 0.0; $mem = [int64]0
foreach ($id in $ids) {{ $p = Get-Process -Id $id -ErrorAction SilentlyContinue; if ($p) {{ $cpu += $p.TotalProcessorTime.TotalMilliseconds; $mem += $p.PrivateMemorySize64 }} }}
'{{0}}|{{1}}' -f [int64]$cpu, $mem"
    )))
}

/// Records every trial under `raw` and the median under `summary`.
fn put(raw: &mut Map<String, Value>, summary: &mut Map<String, Value>, key: &str, values: &[f64]) {
    raw.insert(key.to_owned(), Value::Array(values.iter().map(|v| num(*v)).collect()));
    summary.insert(key.to_owned(), median(values).map_or(Value::Null, num));
}

fn shown(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// The emulator and the adb connection to it.
struct Rig {
    emulator: PathBuf,
    layout: SdkLayout,
    adb: AdbCli,
}

impl Rig {
    /// Starts `emulator.exe` with the SDK and AVD folders set for it alone, its output in `log`.
    fn start(&self, args: &[String], log: &Path) -> Result<Child, String> {
        let file = std::fs::File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
        let err = file.try_clone().map_err(|e| format!("{}: {e}", log.display()))?;
        let mut command = Command::new(&self.emulator);
        command
            .args(args)
            .env("ANDROID_SDK_ROOT", &self.layout.sdk_root)
            .env("ANDROID_HOME", &self.layout.sdk_root)
            .env("ANDROID_AVD_HOME", &self.layout.avd_home)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(err));
        no_window(&mut command);
        command.spawn().map_err(|e| format!("could not start {}: {e}", self.emulator.display()))
    }

    /// Asks the emulator to quit, and ends its whole process tree if it has not within a minute.
    fn stop(&self, mut child: Child) {
        self.adb.run(&["emu", "kill"], ADB_QUICK);
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().ok().flatten().is_none() {
            if Instant::now() > deadline {
                let tree = ["/T", "/F", "/PID"].iter().map(|s| (*s).to_owned()).chain([child.id().to_string()]).collect::<Vec<_>>();
                run_capture("taskkill", &tree, ADB_QUICK);
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        // adb lists the serial for a moment after the emulator has gone.
        std::thread::sleep(Duration::from_secs(3));
    }

    fn sh(&self, command: &str) -> String {
        self.adb.shell(command, ADB_QUICK).text()
    }
}

/// The adb server, when this run started it: dropping it stops that server, however the run ends,
/// so a run leaves no `adb.exe` behind. A server that was already running is someone else's, the
/// app's say, and stays.
struct OwnServer<'a>(Option<&'a AdbCli>);

impl Drop for OwnServer<'_> {
    fn drop(&mut self) {
        if let Some(adb) = self.0 {
            adb.global(&["kill-server"]);
        }
    }
}

/// Whether `adb start-server` started a server rather than finding one: it says so, on stderr,
/// only when it starts one.
fn started_a_server(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("daemon started successfully")
}

pub(crate) fn run(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) == Some("--compare") {
        let [a, b] = [args.get(1), args.get(2)].map(|f| f.ok_or("--compare needs two result files"));
        let (a, b) = (compare::read_result(a?)?, compare::read_result(b?)?);
        for line in compare::compare_table(&a, &b) {
            println!("{line}");
        }
        return Ok(());
    }
    let p = parse_args(
        args,
        &["profile", "device", "label", "warm", "cold", "settle", "trials", "port", "cores", "ram-mb", "root", "timeout", "out", "sysdir"],
        &["help"],
    )?;
    if p.flag("help") {
        println!("{USAGE}");
        return Ok(());
    }
    let o = Options::parse(&p)?;
    if let Some(dir) = o.sysdir.as_ref().filter(|dir| !dir.join("system.img").exists()) {
        return Err(format!("--sysdir {}: there is no system.img in it", dir.display()));
    }

    let layout = SdkLayout::new(native_root(p.str("root").map(Path::new)));
    for path in [&layout.emulator, &layout.adb] {
        if !path.exists() {
            return Err(format!("missing: {} (download Android in the app first, or pass --root)", path.display()));
        }
    }
    let android = repo_root().join("android");
    let profile = load_profile(&android, &o.profile).map_err(|e| e.to_string())?;
    let device = load_device(&android, &o.device).map_err(|e| e.to_string())?;
    let avd_dir = layout.avd_home.join(format!("{}.avd", profile.avd_name));
    let config = std::fs::read_to_string(avd_dir.join("config.ini"))
        .map_err(|e| format!("{}: {e} (the app creates this AVD on its first start)", avd_dir.join("config.ini").display()))?;
    let snapshot = std::fs::read_to_string(avd_dir.join("snapshots").join("default_boot").join("hardware.ini")).ok();

    let whole = |text: &str, key: &str| ini_value(text, key).and_then(|v| v.parse::<u32>().ok());
    let gpu_name = ini_value(&config, "hw.gpu.mode").unwrap_or_else(|| "host".to_owned());
    let gpu_mode = GpuMode::parse(&gpu_name).ok_or_else(|| format!("config.ini asks for a GPU mode the app does not use: {gpu_name}"))?;
    let accelerated = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?.block_on(detect_acceleration()).available;
    let tuning = GuestTuning {
        cores: whole(&config, "hw.cpu.ncore").unwrap_or(2),
        ram_mb: whole(&config, "hw.ramSize").unwrap_or(3072),
        gpu_mode,
        accel: accelerated,
    };
    let app_args = |warm: bool| {
        emulator_args(&EmulatorArgsInput {
            avd_name: &profile.avd_name,
            tuning: &tuning,
            device: &device,
            use_snapshot: warm.then_some("default_boot"),
            headless: false,
            writable_system: false,
            native_display: Some(o.port + 3000),
        })
    };
    let (snapshot_cores, snapshot_ram) =
        (snapshot.as_deref().and_then(|t| whole(t, "hw.cpu.ncore")), snapshot.as_deref().and_then(|t| whole(t, "hw.ramSize")));
    let warm_args = rig_args(app_args(true), true, o.port, snapshot_cores, snapshot_ram);
    let mut cold_args = rig_args(app_args(false), false, o.port, o.cores, o.ram_mb);
    if let Some(dir) = &o.sysdir {
        cold_args.extend(["-sysdir".to_owned(), dir.display().to_string()]);
    }

    let serial = format!("emulator-{}", o.port);
    let rig = Rig { emulator: layout.emulator.clone(), adb: AdbCli { binary: layout.adb.clone(), serial: serial.clone() }, layout };
    let server = rig.adb.global(&["start-server"]);
    let _server = OwnServer(started_a_server(&server.stderr).then_some(&rig.adb));
    if rig.adb.shell("true", Duration::from_secs(10)).ok() {
        return Err(format!("{serial} is already running: stop it, or pick another --port"));
    }
    let out_dir = repo_root().join("target").join("bench");
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let out = o.out.clone().unwrap_or_else(|| out_dir.join(format!("rom-{}.json", o.label)));

    let (mut facts, mut raw, mut summary, mut notes) = (Map::new(), Map::new(), Map::new(), Vec::<String>::new());
    facts.insert("profile".into(), Value::String(o.profile.clone()));
    facts.insert("avd".into(), Value::String(profile.avd_name.clone()));
    facts.insert("avd_cores".into(), num(f64::from(tuning.cores)));
    facts.insert("avd_ram_mb".into(), num(f64::from(tuning.ram_mb)));
    facts.insert("avd_gpu".into(), Value::String(gpu_name));
    facts.insert("accelerated".into(), Value::Bool(accelerated));
    facts.insert("snapshot_cores".into(), snapshot_cores.map_or(Value::Null, |c| num(f64::from(c))));
    facts.insert("snapshot_ram_mb".into(), snapshot_ram.map_or(Value::Null, |r| num(f64::from(r))));
    let emulator_version = std::fs::read_to_string(rig.layout.sdk_root.join("emulator").join("source.properties")).ok();
    facts.insert("emulator".into(), emulator_version.as_deref().and_then(|t| ini_value(t, "Pkg.Revision")).map_or(Value::Null, Value::String));
    let image_dir = o.sysdir.clone().unwrap_or_else(|| {
        rig.layout.sdk_root.join("system-images").join(format!("android-{}", profile.api_level)).join(&profile.image_tag).join("x86_64")
    });
    facts.insert("sysdir".into(), o.sysdir.as_ref().map_or(Value::Null, |dir| Value::String(dir.display().to_string())));
    let manifest = image_dir.join("openemu-manifest.json");
    if let Some(m) = std::fs::read_to_string(&manifest).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        for (key, field) in [("rom_id", "romId"), ("rom_recipe_version", "recipeVersion"), ("rom_built_at", "builtAt")] {
            facts.insert(key.into(), m[field].clone());
        }
    }
    facts.extend(host_facts());

    println!("== {} ({}, {serial}) ==", o.label, profile.avd_name);
    let (mut warm_boot, mut warm_usable) = (Vec::new(), Vec::new());
    if snapshot.is_none() && o.warm > 0 {
        notes.push("no default_boot snapshot, so no snapshot starts".into());
    }
    for i in (1..=o.warm).filter(|_| snapshot.is_some()) {
        let log = out_dir.join(format!("rom-{}-warm-{i}.log", o.label));
        let started = Instant::now();
        let child = rig.start(&warm_args, &log)?;
        let trial = poll_events(&rig.adb, false, started, o.timeout);
        rig.stop(child);
        let restored = trial.boot.is_some_and(|s| s < WARM_LIMIT_S);
        println!("snapshot start #{i}: boot {} s, usable {} s{}", shown(trial.boot), shown(trial.usable), if restored { "" } else { " (not restored)" });
        if restored {
            warm_boot.push(trial.boot.unwrap_or(f64::NAN));
            warm_usable.push(trial.usable.unwrap_or(f64::NAN));
        } else {
            let why = snapshot_lines(&std::fs::read_to_string(&log).unwrap_or_default()).join(" / ");
            notes.push(format!("snapshot start #{i} did not restore the snapshot ({} s): {why}", shown(trial.boot)));
        }
    }
    if snapshot.is_some() && o.warm > 0 {
        put(&mut raw, &mut summary, "snapshot_start_boot_s", &warm_boot);
        put(&mut raw, &mut summary, "snapshot_start_usable_s", &warm_usable);
    }

    let (mut cold_boot, mut cold_usable, mut last) = (Vec::new(), Vec::new(), None);
    for i in 1..=o.cold {
        let log = out_dir.join(format!("rom-{}-cold-{i}.log", o.label));
        let started = Instant::now();
        let child = rig.start(&cold_args, &log)?;
        let trial = poll_events(&rig.adb, false, started, o.timeout);
        println!("cold boot #{i}: boot {} s, usable {} s", shown(trial.boot), shown(trial.usable));
        cold_boot.push(trial.boot.unwrap_or(f64::NAN));
        cold_usable.push(trial.usable.unwrap_or(f64::NAN));
        if i < o.cold {
            rig.stop(child);
        } else if trial.usable.is_none() {
            rig.stop(child);
            return Err(format!("the last cold boot did not finish within {} s; see {}", o.timeout.as_secs(), log.display()));
        } else {
            last = Some(child);
        }
    }
    put(&mut raw, &mut summary, "cold_boot_s", &cold_boot);
    put(&mut raw, &mut summary, "cold_usable_s", &cold_usable);

    let child = last.ok_or("no cold boot left running")?;
    let measured = steady_state(&rig, &o, child.id(), &mut facts, &mut raw, &mut summary);
    rig.stop(child);
    measured?;

    let mut result = Map::new();
    result.insert("label".into(), Value::String(o.label.clone()));
    result.insert("when".into(), Value::String(compare::now_stamp()));
    result.insert("facts".into(), Value::Object(facts));
    result.insert("raw".into(), Value::Object(raw));
    result.insert("summary".into(), Value::Object(summary.clone()));
    result.insert("notes".into(), Value::Array(notes.iter().cloned().map(Value::String).collect()));
    std::fs::write(&out, serde_json::to_string_pretty(&Value::Object(result)).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    compare::print_summary(&summary);
    for note in &notes {
        println!("note: {note}");
    }
    println!("\nwrote {}", out.display());
    Ok(())
}

/// Everything measured on the last cold boot once it has sat idle: memory, processes and CPU
/// first, while nothing else runs, then `emu-compare`'s suite.
fn steady_state(
    rig: &Rig,
    o: &Options,
    pid: u32,
    facts: &mut Map<String, Value>,
    raw: &mut Map<String, Value>,
    summary: &mut Map<String, Value>,
) -> Result<(), String> {
    println!("idle for {} s ...", o.settle.as_secs());
    std::thread::sleep(o.settle);
    for prop in [
        "ro.build.display.id",
        "ro.build.version.release",
        "ro.build.version.sdk",
        "ro.build.version.security_patch",
        "ro.build.type",
        "ro.build.tags",
        "ro.product.model",
        "ro.openemu.rom.version",
    ] {
        facts.insert(prop.to_owned(), Value::String(rig.sh(&format!("getprop {prop}")).trim().to_owned()));
    }

    let meminfo = rig.sh("cat /proc/meminfo");
    let mb = |kb: Option<f64>| kb.map_or(f64::NAN, |kb| (kb / 1024.0).round());
    let dumpsys = rig.adb.shell("dumpsys meminfo", Duration::from_secs(120)).text();
    let ps = rig.sh("ps -A");
    let processes = line_count(&ps).saturating_sub(1) as f64;
    let user_processes = user_process_count(&ps) as f64;
    let packages = line_count(&rig.sh("pm list packages")) as f64;

    let guest_before = cpu_jiffies(&rig.sh("cat /proc/stat"));
    let host_before = host_sample(pid);
    let started = Instant::now();
    std::thread::sleep(IDLE_WINDOW);
    let guest_after = cpu_jiffies(&rig.sh("cat /proc/stat"));
    let host_after = host_sample(pid);
    let wall_ms = started.elapsed().as_millis() as f64;
    let guest_cpu = match (guest_before, guest_after) {
        (Some(a), Some(b)) => busy_percent(a, b),
        _ => f64::NAN,
    };
    let (host_cpu, host_mb) = match (host_before, host_after) {
        (Some((cpu_a, _)), Some((cpu_b, memory))) => (((cpu_b - cpu_a) / wall_ms * 1000.0).round() / 10.0, (memory / 1_048_576.0).round()),
        _ => (f64::NAN, f64::NAN),
    };
    for (key, value) in [
        ("mem_total_mb", mb(meminfo_kb(&meminfo, "MemTotal"))),
        ("idle_mem_available_mb", mb(meminfo_kb(&meminfo, "MemAvailable"))),
        ("idle_used_ram_mb", mb(dumpsys_ram_kb(&dumpsys, "Used RAM:"))),
        ("idle_processes", processes),
        ("idle_user_processes", user_processes),
        ("packages", packages),
        ("idle_guest_cpu_pct", guest_cpu),
        ("idle_host_cpu_pct_of_one_core", host_cpu),
        ("idle_host_private_mb", host_mb),
    ] {
        put(raw, summary, key, &[value]);
    }
    println!(
        "idle: used {} MB, available {} MB, {processes} processes ({user_processes} user-space), {packages} packages, guest CPU {guest_cpu}%, emulator on the PC {host_cpu}% of one core and {host_mb} MB",
        summary["idle_used_ram_mb"], summary["idle_mem_available_mb"]
    );

    let (suite_facts, suite_raw, suite_summary) = compare::measure(rig.adb.clone(), o.trials, None, "com.android.settings/.Settings")?;
    facts.insert("suite".into(), Value::Object(suite_facts));
    raw.extend(suite_raw);
    summary.extend(suite_summary);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn every_start_is_read_only_and_saves_no_snapshot() {
        let warm = rig_args(args(&["-avd", "A"]), true, 5580, Some(6), Some(3072));
        assert!(warm.iter().any(|a| a == "-read-only") && warm.iter().any(|a| a == "-no-snapshot-save"), "{warm:?}");
        assert!(!warm.iter().any(|a| a == "-no-snapshot-load"), "a snapshot start must load the snapshot: {warm:?}");
        assert!(warm.windows(2).any(|w| w == ["-cores", "6"]) && warm.windows(2).any(|w| w == ["-memory", "3072"]));

        let cold = rig_args(args(&["-avd", "A", "-no-snapshot-load", "-no-snapshot-save"]), false, 5580, None, None);
        assert!(cold.iter().any(|a| a == "-read-only"));
        assert_eq!(cold.iter().filter(|a| *a == "-no-snapshot-save").count(), 1, "{cold:?}");
        assert_eq!(cold.iter().filter(|a| *a == "-no-snapshot-load").count(), 1, "{cold:?}");
        assert!(cold.windows(2).any(|w| w == ["-port", "5580"]));
        assert!(!cold.iter().any(|a| a == "-cores" || a == "-memory"));
    }

    #[test]
    fn ini_values_are_read_with_or_without_spaces() {
        assert_eq!(ini_value("hw.ramSize=3072\nhw.cpu.ncore=12\n", "hw.cpu.ncore").as_deref(), Some("12"));
        assert_eq!(ini_value("hw.cpu.ncore = 6\r\n", "hw.cpu.ncore").as_deref(), Some("6"));
        assert_eq!(ini_value("hw.cpu.ncore.max=8\n", "hw.cpu.ncore"), None);
    }

    #[test]
    fn memory_is_read_from_proc_meminfo_and_dumpsys() {
        let proc = "MemTotal:        3013688 kB\nMemFree:          274744 kB\nMemAvailable:    2734560 kB\n";
        assert_eq!(meminfo_kb(proc, "MemTotal"), Some(3_013_688.0));
        assert_eq!(meminfo_kb(proc, "MemAvailable"), Some(2_734_560.0));
        assert_eq!(meminfo_kb(proc, "Cached"), None);
        let dumpsys = " Total RAM: 3,013,688K (status normal)\n Free RAM: 1,675,012K (  105,252K cached pss)\n Used RAM: 1,186,388K (1,008,152K used pss +   178,236K kernel)\n";
        assert_eq!(dumpsys_ram_kb(dumpsys, "Used RAM:"), Some(1_186_388.0));
        assert_eq!(dumpsys_ram_kb(dumpsys, "Total RAM:"), Some(3_013_688.0));
        assert_eq!(dumpsys_ram_kb("nothing here", "Used RAM:"), None);
    }

    #[test]
    fn cpu_use_is_the_busy_share_of_the_jiffies_between_two_readings() {
        let before = cpu_jiffies("cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4 5\n").unwrap();
        assert_eq!(before, (200, 1000));
        let after = cpu_jiffies("cpu  150 0 110 1530 110 0 0 0 0 0\n").unwrap();
        assert_eq!(busy_percent(before, after), 6.7);
        assert!(busy_percent(before, before).is_nan());
        assert_eq!(cpu_jiffies("intr 1 2 3"), None);
    }

    #[test]
    fn host_samples_and_facts_are_parsed_and_garbage_is_not() {
        assert_eq!(parse_host_sample("12345|987654321\r\n"), Some((12345.0, 987_654_321.0)));
        assert_eq!(parse_host_sample("Get-Process : not found"), None);
        let facts = parse_host_facts("AMD Ryzen 7 5800H with Radeon Graphics|16|16542334976|Online|100|Silent\n");
        assert_eq!(facts["host_logical_cpus"], num(16.0));
        assert_eq!(facts["host_ram_gb"], num(15.4));
        assert_eq!(facts["host_power"], "Online");
        assert_eq!(facts["host_power_plan"], "Silent");
        assert!(parse_host_facts("").is_empty());
    }

    #[test]
    fn counts_and_snapshot_lines() {
        assert_eq!(line_count("USER PID NAME\nroot 1 init\n\nsystem 2 system_server\n"), 3);
        let ps = "USER PID PPID VSZ RSS WCHAN ADDR S NAME\nroot 1 0 10932 2904 0 0 S init\nroot 2 0 0 0 0 0 S [kthreadd]\nsystem 512 300 14000000 100000 0 0 S system_server\n";
        assert_eq!(user_process_count(ps), 2);
        let log = "INFO | boot\nWARNING | Failed to load snapshot 'default_boot': hardware mismatch\nINFO | Cold boot\n";
        assert_eq!(snapshot_lines(log), vec!["WARNING | Failed to load snapshot 'default_boot': hardware mismatch".to_owned()]);
    }

    #[test]
    fn options_refuse_a_port_adb_cannot_find_and_a_run_without_a_cold_boot() {
        let parse = |list: &[&str]| {
            let p = parse_args(&args(list), &["port", "cold"], &[]).unwrap();
            Options::parse(&p).map(|o| (o.port, o.cold))
        };
        assert_eq!(parse(&[]), Ok((5580, 2)));
        assert!(parse(&["--port", "5581"]).is_err());
        assert!(parse(&["--port", "5600"]).is_err());
        assert!(parse(&["--cold", "0"]).is_err());
    }

    #[test]
    fn another_system_image_boots_cold_only() {
        let parse = |list: &[&str]| {
            let p = parse_args(&args(list), &["sysdir", "warm"], &[]).unwrap();
            Options::parse(&p).map(|o| (o.warm, o.sysdir))
        };
        assert_eq!(parse(&[]), Ok((3, None)));
        assert_eq!(parse(&["--sysdir", "D:\\rom"]), Ok((0, Some(PathBuf::from("D:\\rom")))));
        assert!(parse(&["--sysdir", "D:\\rom", "--warm", "2"]).unwrap_err().contains("cold only"));
    }

    #[test]
    fn only_a_server_this_run_started_is_its_own_to_stop() {
        // adb 37.0.1's words, starting one, finding one running, and failing to start one.
        assert!(started_a_server(b"* daemon not running; starting now at tcp:5037\r\n* daemon started successfully\r\n"));
        assert!(!started_a_server(b""));
        assert!(!started_a_server(b"* daemon not running; starting now at tcp:5037\r\n* failed to start daemon\r\n"));
    }
}

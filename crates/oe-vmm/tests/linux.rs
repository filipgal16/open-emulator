//! Boots a real Linux kernel: the one from Google's Android 14 image, unmodified.
//!
//! In place of Android it starts a small program of ours, written in assembly below because nothing
//! else is needed to build that. It counts the processors, reads the clock, sleeps, and switches the
//! machine off.
//!
//! The test needs the Windows Hypervisor Platform and the image. Where either is missing it says so and
//! passes: CI has neither. `OPEN_VMM_KERNEL` names another kernel file.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// The program: Linux system calls only, and no address that depends on where it lies.
std::arch::global_asm!(
    ".globl oe_guest_start",
    ".globl oe_guest_end",
    "oe_guest_start:",
    "    sub rsp, 256",
    // sched_getaffinity(0, 128, rsp): one bit for each processor
    "    mov eax, 204",
    "    xor edi, edi",
    "    mov esi, 128",
    "    mov rdx, rsp",
    "    syscall",
    "    xor ebx, ebx",
    "    lea ecx, [rax - 8]",
    "2:  popcnt rdx, qword ptr [rsp + rcx]",
    "    add ebx, edx",
    "    sub ecx, 8",
    "    jns 2b",
    "    lea rsi, [rip + 20f]",
    "    mov rax, rbx",
    "    call 10f",
    // clock_gettime(CLOCK_REALTIME)
    "    xor edi, edi",
    "    call 12f",
    "    mov rax, [rsp]",
    "    lea rsi, [rip + 21f]",
    "    call 10f",
    // One second of sleep by the guest's own clock. The host measures it too.
    "    mov edi, 1",
    "    call 12f",
    "    mov r12, [rsp]",
    "    mov r13, [rsp + 8]",
    "    xor eax, eax",
    "    lea rsi, [rip + 22f]",
    "    call 10f",
    "    mov qword ptr [rsp], 1",
    "    mov qword ptr [rsp + 8], 0",
    "    mov eax, 35",
    "    mov rdi, rsp",
    "    xor esi, esi",
    "    syscall",
    "    mov edi, 1",
    "    call 12f",
    "    mov rax, [rsp]",
    "    sub rax, r12",
    "    imul rax, rax, 1000000000",
    "    add rax, [rsp + 8]",
    "    sub rax, r13",
    "    lea rsi, [rip + 23f]",
    "    call 10f",
    // reboot(RB_POWER_OFF)
    "    mov eax, 169",
    "    mov edi, 0xfee1dead",
    "    mov esi, 672274793",
    "    mov edx, 0x4321fedc",
    "    syscall",
    "3:  jmp 3b",
    // Prints the word at rsi (ten characters), the number in rax, and a new line.
    "10: sub rsp, 64",
    "    lea rdi, [rsp + 63]",
    "    mov byte ptr [rdi], 10",
    "    mov ecx, 10",
    "11: xor edx, edx",
    "    div rcx",
    "    add dl, 48",
    "    dec rdi",
    "    mov [rdi], dl",
    "    test rax, rax",
    "    jnz 11b",
    "    sub rdi, 10",
    "    mov rax, [rsi]",
    "    mov [rdi], rax",
    "    mov ax, [rsi + 8]",
    "    mov [rdi + 8], ax",
    "    mov rsi, rdi",
    "    lea rdx, [rsp + 64]",
    "    sub rdx, rdi",
    "    mov edi, 1",
    "    mov eax, 1",
    "    syscall",
    "    add rsp, 64",
    "    ret",
    // clock_gettime(edi) into the caller's rsp
    "12: mov eax, 228",
    "    lea rsi, [rsp + 8]",
    "    syscall",
    "    ret",
    "20: .ascii \"oe-cpus:  \"",
    "21: .ascii \"oe-clock: \"",
    "22: .ascii \"oe-sleep: \"",
    "23: .ascii \"oe-awake: \"",
    "oe_guest_end:",
);

unsafe extern "C" {
    static oe_guest_start: u8;
    static oe_guest_end: u8;
}

/// The program as a file Linux can start.
fn program() -> Vec<u8> {
    // SAFETY: the two labels enclose the code above, which is only read.
    let code = unsafe {
        let start = &raw const oe_guest_start;
        std::slice::from_raw_parts(start, (&raw const oe_guest_end).offset_from(start) as usize)
    };
    const BASE: u64 = 0x40_0000;
    const HEADERS: u64 = 64 + 56;
    let mut file = b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
    // A program for x86-64: where it starts, where its one segment is described, and that is all.
    file.extend([2u16, 62].map(u16::to_le_bytes).concat());
    file.extend(1u32.to_le_bytes());
    file.extend([BASE + HEADERS, 64, 0].map(u64::to_le_bytes).concat());
    file.extend(0u32.to_le_bytes());
    file.extend([64u16, 56, 1, 0, 0, 0].map(u16::to_le_bytes).concat());
    // The segment: load it all, read and execute.
    let size = HEADERS + code.len() as u64;
    file.extend([1u32, 5].map(u32::to_le_bytes).concat());
    file.extend([0, BASE, BASE, size, size, 0x1000].map(u64::to_le_bytes).concat());
    file.extend(code);
    file
}

/// An archive ("cpio") with the program as `/init`, which is what a kernel starts.
fn ramdisk() -> Vec<u8> {
    let mut archive = Vec::new();
    for (name, mode, content) in [("init", 0o100_755, program()), ("TRAILER!!!", 0, Vec::new())] {
        let fields = [1, mode, 0, 0, 1, 0, content.len(), 0, 0, 0, 0, name.len() + 1, 0];
        archive.extend(b"070701");
        for field in fields {
            archive.extend(format!("{field:08X}").bytes());
        }
        archive.extend(name.bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend(content);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }
    archive
}

/// The kernel to test with, or the reason why there is no test.
fn kernel() -> Result<PathBuf, String> {
    oe_whp::availability().map_err(|error| error.to_string())?;
    let beside = "../../../emulator-data/sdk/system-images/android-34/google_apis/x86_64/kernel-ranchu";
    let path = std::env::var_os("OPEN_VMM_KERNEL")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(beside), PathBuf::from);
    if path.is_file() { Ok(path) } else { Err(format!("there is no kernel at {}", path.display())) }
}

/// A running machine, ended with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(kernel: &PathBuf, ramdisk: Option<&PathBuf>, append: &str) -> Running {
    let mut command = Command::new(env!("CARGO_BIN_EXE_open-vmm"));
    command.arg("--kernel").arg(kernel).args(["--processors", "4", "--memory", "1024"]);
    command.args(["--append", &format!("8250.nr_uarts=1 console=ttyS0,115200 panic=-1 {append}")]);
    if let Some(ramdisk) = ramdisk {
        command.arg("--ramdisk").arg(ramdisk);
    }
    Running(command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap())
}

/// Reads until the machine has ended. Returns each line with the time it came, and the exit code.
fn watch(running: &mut Running) -> (Vec<(Instant, String)>, Option<i32>) {
    let output = running.0.stdout.take().unwrap();
    let lines = std::thread::spawn(move || {
        let lines = BufReader::new(output).split(b'\n').map_while(Result::ok);
        lines.map(|line| (Instant::now(), String::from_utf8_lossy(&line).trim_end().to_string())).collect::<Vec<_>>()
    });
    let end = Instant::now() + Duration::from_secs(60);
    let code = loop {
        if let Some(status) = running.0.try_wait().unwrap() {
            break status.code();
        }
        if Instant::now() > end {
            let _ = running.0.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    (lines.join().unwrap(), code)
}

#[test]
fn androids_kernel_boots_counts_its_processors_and_keeps_time() {
    let kernel = match kernel() {
        Ok(kernel) => kernel,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let ramdisk_file = std::env::temp_dir().join(format!("open-vmm-test-{}.cpio", std::process::id()));
    std::fs::write(&ramdisk_file, ramdisk()).unwrap();
    let mut running = start(&kernel, Some(&ramdisk_file), "");
    let (lines, code) = watch(&mut running);
    let _ = std::fs::remove_file(&ramdisk_file);

    let log = || lines.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n");
    let mut errors = String::new();
    running.0.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
    assert_eq!(code, Some(0), "the guest switches the machine off\n{errors}\n{}", log());
    let find = |word: &str| -> (Instant, u64) {
        let line = lines.iter().find_map(|(at, line)| Some((*at, line.split_once(word)?.1.trim().parse().ok()?)));
        line.unwrap_or_else(|| panic!("no {word}\n{}", log()))
    };
    assert_eq!(find("oe-cpus:").1, 4);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let clock = find("oe-clock:").1;
    assert!(now.abs_diff(clock) <= 5, "the guest thinks it is {clock}, but it is {now}");
    let (slept, by_guest) = (find("oe-awake:").0 - find("oe-sleep:").0, find("oe-awake:").1 as f64 / 1e9);
    // The host sees the lines a little late, never by this much.
    assert!((0.99..1.2).contains(&by_guest), "the guest measured {by_guest} s");
    assert!((slept.as_secs_f64() - by_guest).abs() < 0.2, "{by_guest} s in the guest took {slept:?}");
}

#[test]
fn a_kernel_with_nothing_to_start_asks_for_a_restart() {
    let kernel = match kernel() {
        Ok(kernel) => kernel,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let mut running = start(&kernel, None, "quiet");
    let (_, code) = watch(&mut running);
    let mut errors = String::new();
    running.0.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
    assert_eq!((code, errors.trim()), (Some(1), "open-vmm: the guest asked for a restart"));
}

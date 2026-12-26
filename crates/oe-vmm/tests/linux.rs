//! Boots a real Linux kernel: the one from Google's Android 14 image, unmodified.
//!
//! In place of Android it starts a small program of ours, written in assembly below because nothing
//! else is needed to build that. One counts the processors, reads the clock, sleeps, and switches the
//! machine off. The other keeps all processors busy, for a machine that is saved while it runs.
//!
//! The test needs the Windows Hypervisor Platform and the image. Where either is missing it says so and
//! passes: CI has neither. `OPEN_VMM_KERNEL` names another kernel file, and `OPEN_VMM` another program to test.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// The programs: Linux system calls only, and no address that depends on where they lie.
std::arch::global_asm!(
    ".globl oe_guest_start",
    ".globl oe_guest_busy",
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

    // The other program. fork(): there are fewer than processors, so that some of these rest now and then. Each
    // program knows its number.
    "oe_guest_busy:",
    "    sub rsp, 256",
    "    mov ebx, 3",
    "30: mov eax, 57",
    "    syscall",
    "    test eax, eax",
    "    jz 32f",
    "    dec ebx",
    "    jnz 30b",
    // The first one counts aloud, and says when. It does so on every processor in turn, because their clocks have to
    // agree: sched_setaffinity(0, 8, a set with one of four)
    "31: inc rbx",
    "    mov ecx, ebx",
    "    and ecx, 3",
    "    mov eax, 1",
    "    shl eax, cl",
    "    mov [rsp], rax",
    "    mov eax, 203",
    "    xor edi, edi",
    "    mov esi, 8",
    "    mov rdx, rsp",
    "    syscall",
    "    mov rax, rbx",
    "    lea rsi, [rip + 24f]",
    "    call 10f",
    "    mov edi, 1",
    "    call 12f",
    "    imul rax, [rsp], 1000000000",
    "    add rax, [rsp + 8]",
    "    lea rsi, [rip + 25f]",
    "    call 10f",
    // A timer, if only for a moment: nanosleep(0.5 ms)
    "    mov qword ptr [rsp], 0",
    "    mov qword ptr [rsp + 8], 500000",
    "    mov eax, 35",
    "    mov rdi, rsp",
    "    xor esi, esi",
    "    syscall",
    "    jmp 31b",
    // The others go through 4 MB of memory for ever: mmap(0, 4 MB, read and write, private and empty, -1, 0)
    "32: xor edi, edi",
    "    mov esi, 0x400000",
    "    mov edx, 3",
    "    mov r10d, 0x22",
    "    mov r8, -1",
    "    xor r9d, r9d",
    "    mov eax, 9",
    "    syscall",
    "    mov r12, rax",
    // Each page has to say how often they were there. The upper half of a wide register has to know it too.
    "    xor r13d, r13d",
    "    vxorpd ymm1, ymm1, ymm1",
    "    mov eax, 1",
    "    vmovq xmm2, rax",
    "33: lea r14, [r13 + 1]",
    "    mov rcx, r12",
    "    lea rdx, [r12 + 0x400000]",
    "34: cmp [rcx], r13",
    "    jne 35f",
    "    mov [rcx], r14",
    "    add rcx, 0x1000",
    "    cmp rcx, rdx",
    "    jb 34b",
    "    vextractf128 xmm0, ymm1, 1",
    "    vpaddq xmm0, xmm0, xmm2",
    "    vinsertf128 ymm1, ymm1, xmm0, 1",
    "    vmovq rax, xmm0",
    "    mov r13, r14",
    "    cmp rax, r13",
    "    je 33b",
    // exit(1)
    "35: mov rax, rbx",
    "    lea rsi, [rip + 26f]",
    "    call 10f",
    "    mov eax, 60",
    "    mov edi, 1",
    "    syscall",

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
    "24: .ascii \"oe-count: \"",
    "25: .ascii \"oe-nanos: \"",
    "26: .ascii \"oe-wrong: \"",
    "oe_guest_end:",
);

unsafe extern "C" {
    static oe_guest_start: u8;
    static oe_guest_busy: u8;
    static oe_guest_end: u8;
}

/// The programs as a file Linux can start.
fn program(busy: bool) -> Vec<u8> {
    // SAFETY: the labels lie in the code above, which is only read.
    let (code, entry) = unsafe {
        let start = &raw const oe_guest_start;
        let code = std::slice::from_raw_parts(start, (&raw const oe_guest_end).offset_from(start) as usize);
        (code, if busy { (&raw const oe_guest_busy).offset_from(start) as u64 } else { 0 })
    };
    const BASE: u64 = 0x40_0000;
    const HEADERS: u64 = 64 + 56;
    let mut file = b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
    // A program for x86-64: where it starts, where its one segment is described, and that is all.
    file.extend([2u16, 62].map(u16::to_le_bytes).concat());
    file.extend(1u32.to_le_bytes());
    file.extend([BASE + HEADERS + entry, 64, 0].map(u64::to_le_bytes).concat());
    file.extend(0u32.to_le_bytes());
    file.extend([64u16, 56, 1, 0, 0, 0].map(u16::to_le_bytes).concat());
    // The segment: load it all, read and execute.
    let size = HEADERS + code.len() as u64;
    file.extend([1u32, 5].map(u32::to_le_bytes).concat());
    file.extend([0, BASE, BASE, size, size, 0x1000].map(u64::to_le_bytes).concat());
    file.extend(code);
    file
}

/// An archive ("cpio") with one of the programs as `/init`, which is what a kernel starts.
fn ramdisk(busy: bool) -> Vec<u8> {
    let mut archive = Vec::new();
    for (name, mode, content) in [("init", 0o100_755, program(busy)), ("TRAILER!!!", 0, Vec::new())] {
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

fn start(kernel: &Path, ramdisk: Option<&Path>, append: &str, more: &[&str]) -> Running {
    let ours = || env!("CARGO_BIN_EXE_open-vmm").into();
    let mut command = Command::new(std::env::var_os("OPEN_VMM").unwrap_or_else(ours));
    command.arg("--kernel").arg(kernel).args(["--processors", "4", "--memory", "1024"]);
    command.args(["--append", &format!("8250.nr_uarts=1 console=ttyS0,115200 panic=-1 {append}")]);
    if let Some(ramdisk) = ramdisk {
        command.arg("--ramdisk").arg(ramdisk);
    }
    command.args(more);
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
    std::fs::write(&ramdisk_file, ramdisk(false)).unwrap();
    let mut running = start(&kernel, Some(&ramdisk_file), "", &[]);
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
    let mut running = start(&kernel, None, "quiet", &[]);
    let (_, code) = watch(&mut running);
    let mut errors = String::new();
    running.0.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
    assert_eq!((code, errors.trim()), (Some(1), "open-vmm: the guest asked for a restart"));
}

/// Saves a machine again and again, each time at another moment, while all its processors are busy. The guest must not
/// notice, and not when it does not work either. `OPEN_VMM_ROUNDS` says how often.
#[test]
fn a_busy_machine_goes_on_after_it_was_saved() {
    /// How long it may say nothing, or take to end.
    const PATIENCE: Duration = Duration::from_secs(60);
    let can_save = |kernel| oe_whp::processor().map(|_| kernel).map_err(|error| error.to_string());
    let kernel = match kernel().and_then(can_save) {
        Ok(kernel) => kernel,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let rounds = std::env::var("OPEN_VMM_ROUNDS").map_or(12, |rounds| rounds.parse().unwrap()).max(2);
    let folder = tempfile::tempdir().unwrap();
    let ramdisk_file = folder.path().join("ramdisk.cpio");
    std::fs::write(&ramdisk_file, ramdisk(true)).unwrap();
    let data = folder.path().join("data").to_string_lossy().into_owned();
    let name = format!("open-vmm-linux-{}", std::process::id());
    // Has it save itself, and says what it answers: nothing if it does.
    let save = || {
        let pipe = format!(r"\\.\pipe\{name}");
        let mut pipe = std::fs::File::options().read(true).write(true).open(pipe).unwrap();
        pipe.write_all(b"save\n").unwrap();
        let mut answer = String::new();
        // There is an error when the other end is gone.
        let _ = BufReader::new(pipe).read_line(&mut answer);
        answer
    };

    let mut said = Vec::new();
    let mut starts = Vec::new();
    let mut worst = (Duration::ZERO, String::new());
    for round in 0..rounds {
        let begin = Instant::now();
        let mut running = start(&kernel, Some(&ramdisk_file), "quiet", &["--data", &data, "--control", &name]);
        let mut output = running.0.stdout.take().unwrap();
        let (pieces, heard) = channel();
        std::thread::spawn(move || {
            let mut piece = [0; 4096];
            while let Ok(size @ 1..) = output.read(&mut piece) {
                let _ = pieces.send(piece[..size].to_vec());
            }
        });
        // Listens until it has said something new so many times. False if it ends before.
        let mut listen = |times| {
            let (from, end) = (said.len(), Instant::now() + PATIENCE);
            while String::from_utf8_lossy(&said[from..]).matches("oe-nanos").count() < times {
                match heard.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(piece) => said.extend(piece),
                    Err(RecvTimeoutError::Disconnected) => return false,
                    Err(RecvTimeoutError::Timeout) => panic!("round {round}: nothing more after {PATIENCE:?}"),
                }
            }
            true
        };
        assert!(listen(3), "round {round} has ended");
        starts.push(begin.elapsed());
        if round % 100 == 1 {
            // Something is in its way.
            let place = Path::new(&data).join("saved.memory");
            std::fs::create_dir(&place).unwrap();
            assert!(save().starts_with("no "));
            std::fs::remove_dir(&place).unwrap();
            assert!(listen(3), "it does not go on");
        }
        std::thread::sleep(Duration::from_micros(round * 7919 % 60_000));
        assert_eq!(save(), "", "round {round}");
        // What it says until it ends counts too.
        assert!(!listen(usize::MAX));
        let code = running.0.wait().unwrap().code();
        let mut errors = String::new();
        running.0.stderr.take().unwrap().read_to_string(&mut errors).unwrap();
        let end = String::from_utf8_lossy(&said[said.len().saturating_sub(2000)..]).into_owned();
        assert!(code == Some(0) && errors.contains("it is saved"), "round {round}: {code:?}\n{errors}\n{end}");
        assert_eq!(errors.contains("it goes on"), round > 0, "round {round}: {errors}");
        if round > 0 && starts[starts.len() - 1] > worst.0 {
            worst = (starts[starts.len() - 1], format!("round {round}:\n{errors}"));
        }
        // Long enough to tell whether the guest's clock stood still.
        std::thread::sleep(Duration::from_secs(if round == 1 { 2 } else { 0 }));
    }

    // The last line may have been cut.
    let whole = said.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
    let said = String::from_utf8_lossy(&said[..whole]);
    let (mut count, mut time) = (0, 0);
    for line in said.lines().skip_while(|line| !line.starts_with("oe-count: ")) {
        let number = |word: &str| line.strip_prefix(word)?.parse::<u64>().ok();
        if let Some(next) = number("oe-count: ") {
            assert_eq!(next, count + 1, "none is lost, and none comes twice");
            count = next;
        } else if let Some(next) = number("oe-nanos: ") {
            assert!(time == 0 || (time + 1..time + 1_000_000_000).contains(&next), "after {time} came {next}");
            time = next;
        } else {
            panic!("the kernel or a program complains: {line}");
        }
    }
    starts.remove(0);
    starts.sort();
    println!("{rounds} rounds, up to {count}, {} s of the guest's time", time / 1_000_000_000);
    println!("goes on after {:?}, at worst {:?} in {}", starts[starts.len() / 2], worst.0, worst.1);
}

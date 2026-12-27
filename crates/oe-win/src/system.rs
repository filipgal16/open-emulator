//! Running something as administrator, services, and knowing when Windows wants a restart.
//!
//! The Electron app did each of these by starting a process (`powershell Start-Process -Verb
//! RunAs`, `sc.exe query`, `reg.exe query`) and parsing what it printed. These are the calls those
//! tools make themselves, without the second or so each process cost.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::NetworkManagement::IpHelper::{FIXED_INFO_W2KSP1, GetNetworkParams, IP_ADDR_STRING};
use windows_sys::Win32::Networking::WinSock::{SIO_KEEPALIVE_VALS, SOCKET, WSAIoctl, tcp_keepalive};
use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, GetDiskFreeSpaceExW, GetShortPathNameW};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_STATUS,
};
use windows_sys::Win32::System::Power::{PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest};
use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_ARM64;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetExitCodeProcess, IsWow64Process2, TerminateProcess, WaitForSingleObject, REASON_CONTEXT, REASON_CONTEXT_0};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

/// A NUL-terminated UTF-16 copy, for the `W` APIs.
pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// `path` with every folder name that goes beyond ASCII replaced by the short one Windows keeps
/// beside it: `C:\Users\Łukasz` becomes `C:\Users\UKASZ~1`. The same folder, for a program that
/// cannot open it by its own name. One without a short name, because it does not exist yet or its
/// drive keeps none, is left as it is.
pub fn ascii_path(path: &Path) -> PathBuf {
    if path.as_os_str().is_ascii() {
        return path.to_owned();
    }
    let mut plain = PathBuf::new();
    for component in path.components() {
        plain.push(component);
        if component.as_os_str().is_ascii() {
            continue;
        }
        if let Some(name) = short_path(&plain).as_deref().and_then(Path::file_name).filter(|name| name.is_ascii()) {
            plain.set_file_name(name);
        }
    }
    plain
}

fn short_path(path: &Path) -> Option<PathBuf> {
    let long = wide(path);
    let mut short = [0u16; 1024];
    let length = unsafe { GetShortPathNameW(long.as_ptr(), short.as_mut_ptr(), short.len() as u32) } as usize;
    (1..short.len()).contains(&length).then(|| PathBuf::from(OsString::from_wide(&short[..length])))
}

/// The name servers this PC asks, in its order: those that are reached over IPv4.
pub fn name_servers() -> Vec<std::net::Ipv4Addr> {
    let mut size = 0;
    // SAFETY: without a buffer, the call only says how large one has to be.
    unsafe { GetNetworkParams(std::ptr::null_mut(), &mut size) };
    // In units of eight bytes, so that the structure at its start is aligned.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    if size_of_val(&buffer[..]) < size_of::<FIXED_INFO_W2KSP1>() {
        return Vec::new();
    }
    // SAFETY: the buffer is at least as large as `size` says.
    if unsafe { GetNetworkParams(buffer.as_mut_ptr().cast(), &mut size) } != 0 {
        return Vec::new();
    }
    // SAFETY: Windows has filled the buffer, which starts with this structure and is aligned for it.
    let info = unsafe { &*buffer.as_ptr().cast::<FIXED_INFO_W2KSP1>() };
    let mut servers = Vec::new();
    let mut entry: *const IP_ADDR_STRING = &raw const info.DnsServerList;
    while !entry.is_null() {
        // SAFETY: Windows links the entries within the same buffer, and the last one to nothing.
        let server = unsafe { &*entry };
        let text: Vec<u8> = server.IpAddress.String.iter().map(|c| *c as u8).take_while(|c| *c != 0).collect();
        let address = std::str::from_utf8(&text).ok().and_then(|text| text.parse().ok());
        servers.extend(address.filter(|address: &std::net::Ipv4Addr| !address.is_unspecified() && !servers.contains(address)));
        entry = server.Next;
    }
    servers
}

/// Has Windows ask after a minute of silence whether the other end of a connection is still there, so that one that
/// died while the PC slept is noticed. Without this it waits forever.
pub fn keep_alive(connection: &impl std::os::windows::io::AsRawSocket) {
    let ask = tcp_keepalive { onoff: 1, keepalivetime: 60_000, keepaliveinterval: 10_000 };
    let mut returned = 0;
    // SAFETY: the socket is open for the length of the call, which reads the structure before it returns. If it does
    // not work, the connection is as good as any other.
    unsafe {
        WSAIoctl(
            connection.as_raw_socket() as SOCKET,
            SIO_KEEPALIVE_VALS,
            (&raw const ask).cast(),
            size_of::<tcp_keepalive>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        );
    }
}

/// The PC's time zone by the name the rest of the world has for it, such as `Europe/Warsaw`. Windows' own names
/// are others. The library that knows both is newer than Windows 10 itself, so nothing else may depend on it.
pub fn time_zone() -> Option<String> {
    // SAFETY: the library comes from Windows' own folder and stays loaded.
    let ask = unsafe {
        let library = LoadLibraryExW(wide("icuin.dll").as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return None;
        }
        GetProcAddress(library, c"ucal_getDefaultTimeZone".as_ptr().cast())?
    };
    // SAFETY: this is how the function is declared.
    let ask: unsafe extern "C" fn(*mut u16, i32, *mut i32) -> i32 = unsafe { std::mem::transmute(ask) };
    let (mut name, mut error) = ([0u16; 128], 0);
    // SAFETY: the buffer is as long as the call is told.
    let length = unsafe { ask(name.as_mut_ptr(), name.len() as i32, &mut error) };
    // Above zero is an error; below, a warning.
    let name = name.get(..usize::try_from(length).ok()?).filter(|_| error <= 0)?;
    String::from_utf16(name).ok().filter(|name| !name.is_empty() && name != "Etc/Unknown")
}

/// Lets a file have holes: stretches that were never written read as zeros and take no space.
pub fn make_sparse(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    let mut returned = 0;
    // SAFETY: the handle is open for the length of the call, which takes no buffers.
    let done = unsafe {
        DeviceIoControl(file.as_raw_handle(), FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut())
    };
    if done == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// What a file takes on its drive: less than it is long, if it has [holes](make_sparse).
pub fn size_on_disk(path: &Path) -> Option<u64> {
    let name = wide(path);
    let mut high = 0;
    // SAFETY: the name ends in a zero, and the call writes one number.
    let low = unsafe { GetCompressedFileSizeW(name.as_ptr(), &mut high) };
    // The largest number is also what it says when it fails.
    if low == u32::MAX && unsafe { GetLastError() } != 0 {
        return None;
    }
    Some(u64::from(high) << 32 | u64::from(low))
}

/// Whether this PC has an ARM processor. A program made for the other kind is told that it is on one of those.
pub fn is_arm() -> bool {
    let (mut program, mut pc) = (0, 0);
    // SAFETY: the calls only write two numbers. Windows has them since 2017.
    let asked = unsafe { IsWow64Process2(GetCurrentProcess(), &mut program, &mut pc) } != 0;
    asked && pc == IMAGE_FILE_MACHINE_ARM64
}

/// Fills a stretch of a file with zeros. In one that may have [holes](make_sparse) it becomes one, and its space is
/// free again.
pub fn clear(file: &std::fs::File, start: u64, end: u64) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    let stretch = FILE_ZERO_DATA_INFORMATION { FileOffset: start as i64, BeyondFinalZero: end as i64 };
    let mut returned = 0;
    // SAFETY: the handle is open for the length of the call, which only reads the structure.
    let done = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            (&raw const stretch).cast(),
            size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if done == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// Keeps the PC from going to sleep by itself for as long as this exists. The screen may still go
/// dark.
pub struct KeepAwake(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a handle belongs to the whole program, not to one of its threads.
unsafe impl Send for KeepAwake {}
unsafe impl Sync for KeepAwake {}

impl KeepAwake {
    /// `why` is what Windows shows to somebody who asks it what keeps the PC awake.
    pub fn new(why: &str) -> Option<KeepAwake> {
        let mut why = wide(why);
        let reason = REASON_CONTEXT {
            Version: 0, // POWER_REQUEST_CONTEXT_VERSION
            Flags: 1,   // POWER_REQUEST_CONTEXT_SIMPLE_STRING
            Reason: REASON_CONTEXT_0 { SimpleReasonString: why.as_mut_ptr() },
        };
        // SAFETY: the reason and its text outlive the call, which copies them.
        let request = unsafe { PowerCreateRequest(&reason) };
        if request.is_null() || request == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: the handle is the one just made.
        unsafe { PowerSetRequest(request, PowerRequestSystemRequired) };
        Some(KeepAwake(request))
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: nobody else has the handle. Closing it withdraws the request.
        unsafe { CloseHandle(self.0) };
    }
}

/// Opens a file, a folder or a web address with whatever the user has for it.
pub fn open(target: impl AsRef<OsStr>) -> bool {
    let (verb, target) = (wide("open"), wide(target));
    // SAFETY: the struct is zeroed and sized as the API requires; both strings outlive the call.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = target.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info) != 0
    }
}

/// How many bytes this user can still write where `path` is, or will be: the folder itself need
/// not exist yet.
pub fn free_space(path: &Path) -> Option<u64> {
    let folder = wide(path.ancestors().find(|folder| folder.is_dir())?);
    let mut free = 0u64;
    let answered = unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } != 0;
    answered.then_some(free)
}

/// One argument quoted the way `CommandLineToArgvW` and the C runtime read it back.
///
/// `ShellExecuteExW` takes the arguments as one string, so they have to be joined in a form the
/// child splits into exactly the values given: wrapped in quotes when they contain spaces, tabs or
/// quotes, with backslashes doubled only where they precede a quote.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Why an elevated command did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationError {
    /// The user said no at the UAC prompt.
    Declined,
    /// It ran, and exited with this code.
    Failed(u32),
    TimedOut,
    /// It could not be started at all.
    Launch(String),
}

impl std::fmt::Display for ElevationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ElevationError::Declined => f.write_str("elevation was declined"),
            ElevationError::Failed(code) => write!(f, "the elevated command failed (exit {code})"),
            ElevationError::TimedOut => f.write_str("the elevated command timed out"),
            ElevationError::Launch(reason) => write!(f, "the elevated command could not start: {reason}"),
        }
    }
}

impl std::error::Error for ElevationError {}

/// Runs a command elevated, via a UAC prompt, and waits for it.
///
/// Succeeds only if the user accepts and the command exits 0. Declining is an error, which the
/// caller surfaces as a setup failure rather than a silent no-op: a setup step that quietly does
/// nothing is worse than one that fails, because the failure arrives later and somewhere else.
///
/// Blocking: call it from a worker thread.
pub fn run_elevated(file: &str, args: &[&str], timeout: Duration) -> Result<(), ElevationError> {
    let verb = wide("runas");
    let file_w = wide(file);
    let parameters = wide(args.iter().map(|a| quote_windows_arg(a)).collect::<Vec<_>>().join(" "));

    // SAFETY: the struct is zeroed and sized as the API requires; every string outlives the call.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file_w.as_ptr();
        info.lpParameters = parameters.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let code = GetLastError();
            return Err(if code == ERROR_CANCELLED {
                ElevationError::Declined
            } else {
                ElevationError::Launch(format!("Win32 error {code}"))
            });
        }
        if info.hProcess.is_null() {
            // The shell handed the request to an existing process; there is nothing to wait for.
            return Ok(());
        }
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        let waited = WaitForSingleObject(info.hProcess, millis);
        if waited == WAIT_TIMEOUT {
            TerminateProcess(info.hProcess, 1);
            CloseHandle(info.hProcess);
            return Err(ElevationError::TimedOut);
        }
        let mut code = 1u32;
        let read = GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        if waited != WAIT_OBJECT_0 || read == 0 {
            return Err(ElevationError::Launch(format!("could not wait for {file}")));
        }
        if code == 0 { Ok(()) } else { Err(ElevationError::Failed(code)) }
    }
}

/// Whether a key exists under `HKEY_LOCAL_MACHINE`.
pub fn hklm_key_exists(path: &str) -> bool {
    let path = wide(path);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: opens and immediately closes a registry key handle.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return false;
        }
        RegCloseKey(key);
    }
    true
}

/// True when Windows has staged feature changes that need a restart to take effect.
///
/// This is the trap that every "enable an optional feature" flow falls into. `DISM
/// /Enable-Feature` reports success, changes nothing observable, and stays that way until the
/// machine reboots, while every direct check keeps saying the feature is fine. The user sees a
/// green step immediately followed by a baffling failure two steps later, with no mention anywhere
/// of the one action that fixes it.
///
/// Only ever used to *explain* a failure, never to cause one: a reboot pending for unrelated
/// reasons (a Windows update) must not block setup on a machine where everything already works.
///
/// The CBS key is the one servicing sets when a feature is enabled but not yet live.
pub fn is_reboot_pending() -> bool {
    hklm_key_exists(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending")
}

/// Whether Windows is set to light mode for apps. `None` when it does not say (an older Windows).
pub fn apps_use_light_theme() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = wide("AppsUseLightTheme");
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: reads one DWORD into a buffer of exactly that size.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    (status == 0).then_some(data != 0)
}

/// Installed physical memory in bytes, as Node's `os.totalmem()` reported it. `None` if Windows
/// will not say.
pub fn total_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: the struct is zeroed and its length set, as the API requires.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPhys)
    }
}

/// Whether a Windows service exists and is running.
pub fn is_service_running(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: service-control handles opened read-only and closed on every path.
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return false;
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        let running = if service.is_null() {
            false
        } else {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let ok = QueryServiceStatus(service, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING;
            CloseServiceHandle(service);
            ok
        };
        CloseServiceHandle(manager);
        running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_zone_has_the_name_android_knows_it_by() {
        let zone = time_zone().expect("Windows knows its time zone");
        assert!(zone == "UTC" || zone.contains('/'), "{zone}");
        assert!(!zone.contains(' '), "Windows' own names are words with spaces: {zone}");
    }

    #[test]
    fn a_folder_name_beyond_ascii_is_replaced_by_its_short_one() {
        let plain = Path::new(r"C:\Users\Someone\A folder/not there");
        assert_eq!(ascii_path(plain).as_os_str(), plain.as_os_str(), "an ASCII path is not touched");

        let dir = std::env::temp_dir().join(format!("oe-ascii-{}", std::process::id()));
        let named = dir.join("Łódź żółć");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(named.join("found"), "").unwrap();
        let root = ascii_path(&named.join("open-emulator"));
        let same_folder = root.with_file_name("found").exists();
        let has_short_name = short_path(&named).is_some_and(|short| short.as_os_str().is_ascii());
        let missing = ascii_path(&dir.join("Nie ma żadnego"));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(same_folder, "{}", root.display());
        assert!(root.ends_with("open-emulator"), "only what has to be replaced is: {}", root.display());
        // A drive can be set up to keep no short names; there is nothing better to offer then.
        assert_eq!(root.as_os_str().is_ascii(), has_short_name, "{}", root.display());
        assert!(missing.ends_with("Nie ma żadnego"), "a folder that does not exist has no short name");
    }

    #[test]
    fn arguments_are_quoted_the_way_argv_reads_them_back() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("with space"), "\"with space\"");
        assert_eq!(quote_windows_arg(r"C:\Program Files\x"), r#""C:\Program Files\x""#);
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        // A trailing backslash would escape the closing quote unless doubled.
        assert_eq!(quote_windows_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        // Backslashes not before a quote stay single.
        assert_eq!(quote_windows_arg(r"a\b c"), r#""a\b c""#);
    }

    #[test]
    fn the_machine_has_some_memory() {
        assert!(total_memory_bytes().is_some_and(|bytes| bytes > 256 * 1024 * 1024));
    }

    #[test]
    fn a_service_that_does_not_exist_is_not_running() {
        assert!(!is_service_running("definitely-not-a-service-xyz"));
    }

    #[test]
    fn a_key_that_does_not_exist_does_not() {
        assert!(!hklm_key_exists(r"SOFTWARE\open-emulator-test\does-not-exist"));
        assert!(hklm_key_exists(r"SOFTWARE\Microsoft"));
    }
}

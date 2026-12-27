//! The user's own folders, wherever Windows has them: the pictures are often in OneDrive.

use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Downloads, FOLDERID_Pictures, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface};

fn folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: the text belongs to this call, which frees it once it is copied.
    unsafe {
        let text = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = std::ffi::OsString::from_wide(text.as_wide());
        CoTaskMemFree(Some(text.as_ptr().cast()));
        Some(PathBuf::from(path))
    }
}

pub fn pictures() -> Option<PathBuf> {
    folder(&FOLDERID_Pictures)
}

pub fn downloads() -> Option<PathBuf> {
    folder(&FOLDERID_Downloads)
}

pub fn desktop() -> Option<PathBuf> {
    folder(&FOLDERID_Desktop)
}

/// Makes a file that starts `program` with `arguments` when it is opened, and looks like `picture`.
pub fn make_link(link: &Path, program: &Path, arguments: &str, picture: &Path) -> std::io::Result<()> {
    let text = |path: &Path| HSTRING::from(path.as_os_str());
    let make = || -> windows::core::Result<()> {
        // SAFETY: plain calls, whose texts live as long as they do. This thread may use COM already, which is as good.
        unsafe {
            let ours = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            let made = (|| {
                let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                shell.SetPath(&text(program))?;
                shell.SetArguments(&HSTRING::from(arguments))?;
                shell.SetIconLocation(&text(picture), 0)?;
                if let Some(folder) = program.parent() {
                    shell.SetWorkingDirectory(&text(folder))?;
                }
                shell.cast::<IPersistFile>()?.Save(&text(link), true)
            })();
            if ours {
                CoUninitialize();
            }
            made
        }
    };
    make().map_err(Into::into)
}

/// The time on this PC's clock, in a form that can be part of a file name.
pub fn time_for_a_name() -> String {
    // SAFETY: `now` is a place for the answer.
    let now = unsafe {
        let mut now: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&raw mut now);
        now
    };
    format!("{:04}-{:02}-{:02} {:02}.{:02}.{:02}", now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_link_is_a_file_that_names_its_program() {
        let folder = tempfile::tempdir().unwrap();
        let link = folder.path().join("Zażółć.lnk");
        super::make_link(&link, std::path::Path::new(r"C:\Windows\notepad.exe"), "--launch com.example.app", std::path::Path::new(r"C:\none.ico")).unwrap();
        let bytes = std::fs::read(link).unwrap();
        let holds = |text: &str| {
            let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            bytes.windows(wide.len()).any(|window| window == wide)
        };
        assert!(holds("--launch com.example.app") && holds("none.ico"));
    }

    #[test]
    fn the_users_folders_are_found_and_the_time_fits_into_a_name() {
        assert!(super::pictures().is_some_and(|path| path.is_absolute()));
        assert!(super::desktop().is_some() && super::downloads().is_some());
        let name = super::time_for_a_name();
        assert!(name.len() == 19 && name.starts_with("20") && !name.contains(':'), "{name}");
    }
}

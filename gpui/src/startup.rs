#[cfg(target_os = "windows")]
mod platform {
    use std::{io, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_NAME: &str = "MyKVM GPUI";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    fn check(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }

    pub(super) fn enabled() -> io::Result<bool> {
        let mut bytes = 0;
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_NAME).as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut bytes,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        check(code)?;
        Ok(bytes > 2)
    }

    pub(super) fn set_enabled(enabled: bool) -> io::Result<()> {
        if !enabled {
            let code = unsafe {
                RegDeleteKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(RUN_KEY).as_ptr(),
                    wide(RUN_NAME).as_ptr(),
                )
            };
            return if code == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                check(code)
            };
        }
        let exe = std::env::current_exe()?;
        let command: Vec<_> = [u16::from(b'"')]
            .into_iter()
            .chain(exe.as_os_str().encode_wide())
            .chain(format!("\" {}", crate::AUTOSTART_ARG).encode_utf16())
            .chain([0])
            .collect();
        let mut key = ptr::null_mut();
        check(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        })?;
        let code = unsafe {
            let code = RegSetValueExW(
                key,
                wide(RUN_NAME).as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * 2) as u32,
            );
            RegCloseKey(key);
            code
        };
        check(code)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        fs,
        io::{self, Write},
        path::PathBuf,
    };

    const LABEL: &str = "com.mykvm.gpui";

    fn path() -> io::Result<PathBuf> {
        let home = dirs::home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Home directory unavailable"))?;
        Ok(home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist")))
    }

    pub(super) fn enabled() -> io::Result<bool> {
        path()?.try_exists()
    }

    pub(super) fn set_enabled(enabled: bool) -> io::Result<()> {
        let path = path()?;
        if !enabled {
            return match fs::remove_file(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let exe = std::env::current_exe()?;
        let exe = exe.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Executable path is not UTF-8")
        })?;
        let exe = exe
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let dir = path.parent().expect("LaunchAgents directory");
        fs::create_dir_all(dir)?;
        let mut staged = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(staged, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{LABEL}</string>\n<key>ProgramArguments</key><array><string>{exe}</string><string>{}</string></array>\n<key>RunAtLoad</key><true/>\n</dict></plist>", crate::AUTOSTART_ARG)?;
        staged.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    pub(super) fn enabled() -> std::io::Result<bool> {
        Ok(false)
    }
    pub(super) fn set_enabled(_: bool) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

pub(crate) fn enabled() -> Result<bool, String> {
    platform::enabled().map_err(|error| format!("无法读取登录项：{error}"))
}

pub(crate) fn set_enabled(enabled: bool) -> Result<bool, String> {
    platform::set_enabled(enabled).map_err(|error| format!("无法更新登录项：{error}"))?;
    self::enabled()
}

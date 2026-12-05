use std::{
    env,
    ffi::c_void,
    fs,
    path::{Path, PathBuf, Prefix},
    ptr,
};
use windows::Win32::{
    System::Com::CoTaskMemFree,
    System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
    UI::Shell::{
        FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG,
    },
};
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_ALL, GENERIC_WRITE},
    Security::{
        Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
        GetAce, ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE,
        OWNER_SECURITY_INFORMATION, PSID,
    },
    Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
        FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
    },
};

const INSTALL_HINT: &str =
    "Install MyKVM GPUI with the MSI under Program Files to use the lock-screen input service.";
const REPLACE_RIGHTS: u32 = DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | FILE_DELETE_CHILD
    | FILE_WRITE_ATTRIBUTES
    | GENERIC_ALL
    | GENERIC_WRITE;

pub(super) fn current_exe() -> Result<PathBuf, String> {
    let exe =
        env::current_exe().map_err(|error| format!("failed to locate current exe: {error}"))?;
    validate(&exe).map_err(|error| format!("{error} {INSTALL_HINT}"))
}

fn validate(exe: &Path) -> Result<PathBuf, String> {
    let exe = canonical_drive_path(exe)?;
    let filename = exe
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or_default();
    if filename.eq_ignore_ascii_case("mykvm-input-helper.exe")
        || !exe
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        || exe.to_str().is_none()
    {
        return Err(
            "The service needs a valid executable path distinct from the legacy helper.".into(),
        );
    }
    let program_files = [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86]
        .into_iter()
        .filter_map(|id| {
            let raw = unsafe { SHGetKnownFolderPath(&id, KNOWN_FOLDER_FLAG(0), None) }.ok()?;
            let path = unsafe { raw.to_string() };
            unsafe { CoTaskMemFree(Some(raw.as_ptr().cast())) };
            canonical_drive_path(Path::new(&path.ok()?)).ok()
        })
        .find(|directory| exe.starts_with(directory) && exe != *directory)
        .ok_or("The service executable must be inside Program Files.")?;

    // Register the resolved path so the service never follows an unchecked alias.
    for component in exe.ancestors().filter(|path| path.has_root()) {
        let mut rights = REPLACE_RIGHTS;
        if component.starts_with(&program_files) {
            rights |= FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA;
        }
        if !has_protected_permissions(component, rights)? {
            return Err(format!(
                "The service executable or its directory has unsafe permissions: {}.",
                component.display()
            ));
        }
    }
    Ok(exe)
}

fn canonical_drive_path(path: &Path) -> Result<PathBuf, String> {
    let path = fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut components = path.components();
    if let Some(std::path::Component::Prefix(prefix)) = components.next() {
        if let Prefix::VerbatimDisk(drive) = prefix.kind() {
            let mut normal = PathBuf::from(format!("{}:", char::from(drive)));
            normal.push(components.as_path());
            return Ok(normal);
        }
    }
    Err(format!("Not a local drive path: {}.", path.display()))
}

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn has_protected_permissions(path: &Path, write_rights: u32) -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;

    let name = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut descriptor = ptr::null_mut();
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(format!(
            "Cannot read permissions for {}: {}.",
            path.display(),
            std::io::Error::from_raw_os_error(code as i32)
        ));
    }
    let _descriptor = LocalMemory(descriptor);
    if owner.is_null() || dacl.is_null() || !trusted_sid(owner) {
        return Ok(false);
    }

    for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
        let mut ace = ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(crate::windows_last_error("GetAce(service image)"));
        }
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match u32::from(header.AceType) {
            ACCESS_DENIED_ACE_TYPE => continue,
            ACCESS_ALLOWED_ACE_TYPE => {
                let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
                let mask = unsafe { (*entry).Mask };
                if mask & write_rights != 0
                    && !trusted_sid(unsafe { ptr::addr_of_mut!((*entry).SidStart).cast() })
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn trusted_sid(sid: PSID) -> bool {
    let mut name = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut name) } == 0 {
        return false;
    }
    let _name = LocalMemory(name.cast());
    let sid = unsafe { windows::core::PCWSTR(name).to_string() };
    matches!(
        sid.as_deref(),
        Ok("S-1-5-18"
            | "S-1-5-32-544"
            | "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_image_cannot_be_registered() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("mykvm-gpui.exe");
        fs::write(&exe, []).unwrap();
        assert!(validate(&exe).is_err());
    }

    #[test]
    fn rejects_current_user_owned_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_protected_permissions(dir.path(), REPLACE_RIGHTS | FILE_WRITE_DATA).unwrap());
    }
}

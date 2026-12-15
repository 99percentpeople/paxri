use std::{
    fs::{self, File},
    os::windows::io::AsRawHandle,
    path::Path,
};
use tempfile::NamedTempFile;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
};

pub(super) fn file_info(file: &File) -> std::io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The borrowed handle stays open throughout the synchronous query.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info)
}

pub(super) fn replace_locked(file: NamedTempFile, path: &Path) -> std::io::Result<()> {
    // Keep the original locked through publication. Unlike tempfile's MoveFileExW,
    // std::fs::rename can replace an open destination via FileRenameInfoEx.
    // keep() clears FILE_ATTRIBUTE_TEMPORARY and transfers cleanup to us.
    let staged = file.into_temp_path().keep().map_err(|e| e.error)?;
    if let Err(error) = fs::rename(&staged, path) {
        let _ = fs::remove_file(staged);
        return Err(error);
    }
    Ok(())
}

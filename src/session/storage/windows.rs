//! Private session directory permissions using the process token and a directory handle.
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    AddAccessAllowedAceEx, GetAce, GetSecurityDescriptorControl, GetTokenInformation,
    InitializeAcl, TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

struct Descriptor(HLOCAL);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo returns a single LocalAlloc allocation.
        unsafe { LocalFree(self.0) };
    }
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// Aligned storage for an initialized Windows ACL.
struct DirectoryAcl(Vec<u32>);

/// Return a single inheritable allow ACE. The SID is copied into the ACL.
fn private_acl() -> io::Result<DirectoryAcl> {
    // Both variable-length buffers must be aligned for their respective headers.
    let mut user = [0usize;
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
    let len = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize;
    let mut bytes = vec![0u32; len.div_ceil(size_of::<u32>())];
    let acl = bytes.as_mut_ptr().cast();
    let mut token = null_mut();
    let mut used = 0;
    // SAFETY: the token handle is owned on success and the token buffer lives
    // until AddAccessAllowedAceEx has copied the SID. All sizes are in bytes.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut used,
        ) == 0
            || InitializeAcl(acl, len as u32, ACL_REVISION) == 0
            || AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                FILE_ALL_ACCESS,
                (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(DirectoryAcl(bytes))
}

/// Compare ACEs rather than ACL buffer sizes, which can include free space.
fn matches_acl(dir: &File, expected: &DirectoryAcl) -> io::Result<bool> {
    let mut actual = null_mut();
    let mut descriptor = null_mut();
    let (mut control, mut revision) = (0, 0);
    // SAFETY: GetSecurityInfo returns the ACL within the descriptor. Both
    // GetAce results are valid until their corresponding backing storage drops.
    unsafe {
        check(GetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut actual,
            null_mut(),
            &mut descriptor,
        ))?;
        let descriptor = Descriptor(descriptor);
        if GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0 {
            return Err(io::Error::last_os_error());
        }
        if control & SE_DACL_PROTECTED == 0 || actual.is_null() || (*actual).AceCount != 1 {
            return Ok(false);
        }
        let (mut found, mut wanted) = (null_mut(), null_mut());
        if GetAce(actual, 0, &mut found) == 0
            || GetAce(expected.0.as_ptr().cast(), 0, &mut wanted) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let len = (*wanted.cast::<ACE_HEADER>()).AceSize;
        Ok((*found.cast::<ACE_HEADER>()).AceSize == len
            && std::slice::from_raw_parts(found.cast::<u8>(), len as usize)
                == std::slice::from_raw_parts(wanted.cast::<u8>(), len as usize))
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "expected a directory without a reparse point",
        ));
    }
    Ok(dir)
}

fn set_acl(dir: &File, expected: &DirectoryAcl) -> io::Result<()> {
    // SAFETY: the file handle and initialized ACL remain valid for the call.
    // Replace the entire DACL, including previous explicit grants to other SIDs.
    unsafe {
        check(SetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            expected.0.as_ptr().cast(),
            null(),
        ))
    }
}

pub(super) fn protect(path: &Path) -> io::Result<()> {
    let dir = open_directory(path)?;
    let expected = private_acl()?;
    if matches_acl(&dir, &expected)? {
        return Ok(());
    }
    set_acl(&dir, &expected)?;
    if !matches_acl(&dir, &expected)? {
        return Err(io::Error::other("private ACL verification failed"));
    }
    Ok(())
}

#[test]
fn replaces_explicit_permissions_for_other_sids() {
    use windows_sys::Win32::Security::{CreateWellKnownSid, WinNullSid};

    let path = std::env::temp_dir().join(format!("shell-cli-acl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = open_directory(&path).unwrap();
    let expected = private_acl().unwrap();
    let mut extra = private_acl().unwrap();
    // Add an explicit grant to the null SID on this empty test directory.
    // SAFETY: both buffers are DWORD-aligned, with lengths specified in bytes.
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = SECURITY_MAX_SID_SIZE;
    unsafe {
        let ptr = sid.as_mut_ptr().cast();
        assert_ne!(
            CreateWellKnownSid(WinNullSid, null_mut(), ptr, &mut size),
            0
        );
        let acl: *mut ACL = extra.0.as_mut_ptr().cast();
        let len = (*acl).AclSize as usize + size_of::<ACCESS_ALLOWED_ACE>() + size as usize;
        extra.0.resize(len.div_ceil(4), 0);
        let acl: *mut ACL = extra.0.as_mut_ptr().cast();
        (*acl).AclSize = len as u16;
        assert_ne!(
            AddAccessAllowedAceEx(acl, ACL_REVISION, 0, READ_CONTROL, ptr),
            0
        );
    }
    set_acl(&dir, &extra).unwrap();
    assert!(!matches_acl(&dir, &expected).unwrap());
    protect(&path).unwrap();
    assert!(matches_acl(&dir, &expected).unwrap());
    drop(dir);
    std::fs::remove_dir(path).unwrap();
}

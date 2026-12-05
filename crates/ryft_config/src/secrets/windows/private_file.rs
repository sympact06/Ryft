use std::{
    fs::{self, File},
    io,
    os::windows::{
        ffi::OsStrExt as _,
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    path::Path,
    ptr,
};

use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAce,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
        OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

const USER_WORDS: usize =
    (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());
const ACL_WORDS: usize = (size_of::<ACL>()
    + std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart)
    + SECURITY_MAX_SID_SIZE as usize)
    .div_ceil(size_of::<u32>());

pub(super) fn new_in(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    let mut token = ptr::null_mut();
    // SAFETY: GetCurrentProcess supplies a valid pseudo-handle; token is writable.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a newly owned handle on success.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut user = [0usize; USER_WORDS];
    let mut length = 0;
    // SAFETY: The buffer is aligned for TOKEN_USER and fits its largest possible SID.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: TokenUser populated TOKEN_USER and its SID within the live buffer.
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut acl = [0u32; ACL_WORDS];
    let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let descriptor_ptr = (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast();
    // SAFETY: Both structures are aligned and writable. The descriptor borrows
    // the ACL and user SID, whose storage stays live through CreateFileW.
    let valid = unsafe {
        InitializeAcl(acl_ptr, size_of_val(&acl) as u32, ACL_REVISION) != 0
            && AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, sid) != 0
            && InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION) != 0
            && SetSecurityDescriptorOwner(descriptor_ptr, sid, 0) != 0
            && SetSecurityDescriptorDacl(descriptor_ptr, 1, acl_ptr, 0) != 0
            && SetSecurityDescriptorControl(descriptor_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                != 0
    };
    if !valid {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor_ptr,
        bInheritHandle: 0,
    };
    let file = tempfile::Builder::new().make_in(fs::canonicalize(directory)?, |path| {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: path is NUL-terminated and attributes and its referents are live.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a newly owned file handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    })?;
    // Some filesystems ignore security attributes. Verify the effective ACL
    // on the open handle before writing any credential data.
    check_acl(file.as_file(), sid)?;
    Ok(file)
}

fn check_acl(file: &File, sid: PSID) -> io::Result<()> {
    let mut owner = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The handle and all requested output pointers are valid. The SID
    // and ACL returned borrow the allocated descriptor until LocalFree.
    let result = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32));
    }
    let mut control = 0;
    let mut revision = 0;
    let mut ace = ptr::null_mut();
    // SAFETY: On success the descriptor is valid. GetAce's output is inspected
    // as ACCESS_ALLOWED_ACE only if its common header says it has that layout.
    let (owner_matches, ace_count, protected, user_ace) = unsafe {
        let owner_matches = !owner.is_null() && EqualSid(owner, sid) != 0;
        let ace_count = if acl.is_null() { 0 } else { (*acl).AceCount };
        let protected = GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0;
        let user_ace = ace_count == 1
            && GetAce(acl, 0, &mut ace) != 0
            && u32::from((*ace.cast::<ACE_HEADER>()).AceType) == ACCESS_ALLOWED_ACE_TYPE
            && EqualSid(
                ptr::addr_of!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart)
                    .cast_mut()
                    .cast(),
                sid,
            ) != 0;
        let _previous = LocalFree(descriptor);
        (owner_matches, ace_count, protected, user_ace)
    };
    if !(owner_matches && protected && user_ace) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Windows did not enforce owner-only credential permissions (owner={owner_matches}, entries={ace_count}, protected={protected}, user entry={user_ace})"
            ),
        ));
    }
    Ok(())
}

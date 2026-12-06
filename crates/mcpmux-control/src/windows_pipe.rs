//! Windows Named Pipe security helpers: explicit owner-only DACLs and peer
//! owner-SID verification.
//!
//! Windows' default named-pipe DACL (`lpSecurityAttributes = NULL`) grants
//! `FILE_GENERIC_READ` to `Everyone` and `ANONYMOUS LOGON`, and `\\.\pipe\` is
//! a machine-wide namespace shared by all local users. To match Unix's `0700`
//! directory + `0600` socket + `peer_cred().uid() == geteuid()` invariants:
//!
//! - The daemon binds every pipe instance with an explicit protected DACL
//!   (`O:<user_sid>D:P(A;;GA;;;<user_sid>)`) and `bInheritHandle = FALSE`.
//! - Both the daemon (`handle_connection`) and the CLI (`ControlClient::connect`)
//!   verify that the pipe object and peer process belong to the current user's
//!   SID before exchanging any protocol frames.

#![cfg(windows)]

use std::ffi::c_void;
use std::io;
use std::ptr;

type Handle = *mut c_void;

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const SDDL_REVISION_1: u32 = 1;
const SE_KERNEL_OBJECT: u32 = 6;
const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const ERROR_SUCCESS: u32 = 0;

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    fn GetNamedPipeClientProcessId(pipe: Handle, client_process_id: *mut u32) -> i32;
    fn GetNamedPipeServerProcessId(pipe: Handle, server_process_id: *mut u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(
        process_handle: Handle,
        desired_access: u32,
        token_handle: *mut Handle,
    ) -> i32;
    fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: Handle,
        object_type: u32,
        security_info: u32,
        ppsid_owner: *mut *mut c_void,
        ppsid_group: *mut *mut c_void,
        pp_dacl: *mut *mut c_void,
        pp_sacl: *mut *mut c_void,
        pp_security_descriptor: *mut *mut c_void,
    ) -> u32;
    fn EqualSid(sid1: *mut c_void, sid2: *mut c_void) -> i32;
}

struct OwnedHandle(Handle);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle was obtained from OpenProcess / OpenProcessToken.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct LocalAllocBuf(*mut c_void);

impl Drop for LocalAllocBuf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was allocated by LocalAlloc (Convert* / GetSecurityInfo).
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

/// Owned buffer backing a `TOKEN_USER` query; `.sid()` points into `self.buf`.
struct OwnedTokenUser {
    buf: Vec<u8>,
}

impl OwnedTokenUser {
    fn for_process(process: Handle) -> io::Result<Self> {
        let mut token_raw: Handle = ptr::null_mut();
        // SAFETY: `process` is a valid process handle with TOKEN_QUERY rights.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token_raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(token_raw);

        let mut needed: u32 = 0;
        // SAFETY: querying required buffer length with null buffer.
        unsafe {
            let _ = GetTokenInformation(token.0, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut buf = vec![0u8; needed as usize];
        // SAFETY: `buf` has size `needed`; GetTokenInformation initializes TOKEN_USER + SID bytes.
        if unsafe {
            GetTokenInformation(
                token.0,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buf })
    }

    fn current_process() -> io::Result<Self> {
        // SAFETY: GetCurrentProcess returns a pseudo-handle that must not be closed.
        let proc = unsafe { GetCurrentProcess() };
        Self::for_process(proc)
    }

    fn sid(&self) -> *mut c_void {
        // SAFETY: `buf` was initialized by GetTokenInformation(TokenUser).
        let tu = unsafe { &*(self.buf.as_ptr().cast::<TokenUser>()) };
        tu.user.sid
    }

    fn to_string_sid(&self) -> io::Result<String> {
        let mut wide_ptr: *mut u16 = ptr::null_mut();
        // SAFETY: `self.sid()` is a valid SID pointer owned by `self.buf`.
        if unsafe { ConvertSidToStringSidW(self.sid(), &mut wide_ptr) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _guard = LocalAllocBuf(wide_ptr.cast());

        let mut len = 0usize;
        // SAFETY: Windows NUL-terminates the allocated UTF-16 string.
        unsafe {
            while *wide_ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(wide_ptr, len);
            Ok(String::from_utf16_lossy(slice))
        }
    }
}

/// Protected owner-only `SECURITY_ATTRIBUTES` (`O:<sid>D:P(A;;GA;;;<sid>)`,
/// `bInheritHandle = FALSE`) for passing to `ServerOptions::create_with_security_attributes_raw`.
pub struct OwnerOnlySecurityAttributes {
    _sd_guard: LocalAllocBuf,
    attrs: SecurityAttributes,
}

impl OwnerOnlySecurityAttributes {
    pub fn new() -> io::Result<Self> {
        let user = OwnedTokenUser::current_process()?;
        let sid_str = user.to_string_sid()?;
        let sddl = format!("O:{sid_str}D:P(A;;GA;;;{sid_str})");
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();

        let mut sd: *mut c_void = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16; `sd` is freed by `LocalAllocBuf`.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            _sd_guard: LocalAllocBuf(sd),
            attrs: SecurityAttributes {
                n_length: std::mem::size_of::<SecurityAttributes>() as u32,
                lp_security_descriptor: sd,
                b_inherit_handle: 0,
            },
        })
    }

    /// Raw pointer suitable for `tokio::net::windows::named_pipe::ServerOptions::create_with_security_attributes_raw`.
    pub fn as_raw_mut(&mut self) -> *mut c_void {
        (&mut self.attrs as *mut SecurityAttributes).cast()
    }
}

/// Return the client process ID connected to a server-side Named Pipe handle.
pub fn get_named_pipe_client_pid(handle: Handle) -> Option<u32> {
    let mut pid: u32 = 0;
    // SAFETY: caller passes a live named pipe handle; `pid` is a valid stack pointer.
    let ok = unsafe { GetNamedPipeClientProcessId(handle, &mut pid) };
    (ok != 0).then_some(pid)
}

/// Return the server process ID backing a client-side Named Pipe handle.
pub fn get_named_pipe_server_pid(handle: Handle) -> Option<u32> {
    let mut pid: u32 = 0;
    // SAFETY: caller passes a live named pipe handle; `pid` is a valid stack pointer.
    let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut pid) };
    (ok != 0).then_some(pid)
}

/// Verify that the kernel object behind `handle` is owned by the current user's SID.
pub fn verify_handle_owner(handle: Handle) -> io::Result<()> {
    let current = OwnedTokenUser::current_process()?;
    let mut owner_sid: *mut c_void = ptr::null_mut();
    let mut sd: *mut c_void = ptr::null_mut();

    // SAFETY: `handle` is a live kernel handle; `sd` is freed by `LocalAllocBuf`.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    let _guard = LocalAllocBuf(sd);

    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if owner_sid.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pipe object has no owner SID",
        ));
    }

    // SAFETY: both SID pointers are valid while `current` and `_guard` live.
    if unsafe { EqualSid(owner_sid, current.sid()) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "named pipe is owned by another user",
        ));
    }
    Ok(())
}

/// Verify that the process with `pid` runs under the current user's SID.
pub fn verify_process_owner(pid: u32) -> io::Result<()> {
    let current = OwnedTokenUser::current_process()?;
    // SAFETY: OpenProcess with PROCESS_QUERY_LIMITED_INFORMATION.
    let proc_raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let proc = OwnedHandle(proc_raw);
    let peer = OwnedTokenUser::for_process(proc.0)?;

    // SAFETY: both SID pointers are valid while `current` and `peer` live.
    if unsafe { EqualSid(peer.sid(), current.sid()) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer process {pid} runs as another user"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_owner_only_security_attributes_and_verifies_self_process() {
        let mut sa = OwnerOnlySecurityAttributes::new().expect("SDDL build");
        assert!(!sa.as_raw_mut().is_null());
        verify_process_owner(std::process::id()).expect("current process matches current user");
    }
}

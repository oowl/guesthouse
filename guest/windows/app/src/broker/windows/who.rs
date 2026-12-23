//! What Windows says about sessions: who is signed in to each, which is at the console, and who is at
//! the other end of a pipe.

use super::super::{SessionEntry, state_name};
use super::pipe::Pipe;
use super::sys::{Owned, narrow, text_at, wide};
use std::io::{Error, Result};
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, PSID, RevertToSelf, TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
    TOKEN_STATISTICS, TOKEN_USER, TokenStatistics, TokenUser,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_INFO_CLASS, WTS_SESSION_INFOW, WTSDomainName, WTSEnumerateSessionsW,
    WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSQueryUserToken, WTSUserName,
};
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

/// Whose a process or a connection is.
pub struct Token(Owned);

impl Token {
    /// The token of whoever is signed in to a session, which only SYSTEM is given.
    pub fn of_session(session: u32) -> Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the token is written during the call.
        if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
            return Err(Error::last_os_error());
        }
        Owned::new(token).map(Self)
    }

    /// The token of the client of a pipe. Windows gives it only once something was read from the
    /// client.
    pub fn of_client(pipe: &Pipe) -> Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the pipe is open, and the token is written during the call. This thread is the client
        // between the first call and `RevertToSelf`, and does nothing else meanwhile.
        let (is_client, opened, error, is_back) = unsafe {
            let is_client = ImpersonateNamedPipeClient(pipe.raw()) != 0;
            let mut error = Error::last_os_error();
            let mut opened = false;
            if is_client {
                // Opened as the service, as the client only lets itself be identified.
                opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) != 0;
                error = Error::last_os_error();
            }
            (is_client, opened, error, !is_client || RevertToSelf() != 0)
        };
        if !is_back {
            // Whatever this thread did from here on, it would do as somebody else.
            std::process::abort();
        }
        if is_client && opened { Owned::new(token).map(Self) } else { Err(error) }
    }

    pub fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    /// The account, by its SID.
    pub fn account(&self) -> Result<String> {
        let about = self.about(TokenUser)?;
        // SAFETY: Windows wrote a TOKEN_USER there, whose SID is in the same buffer; the text is
        // Windows' own, ends with a nul and is freed once.
        unsafe {
            let user = &*about.as_ptr().cast::<TOKEN_USER>();
            let mut text = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return Err(Error::last_os_error());
            }
            let sid = text_at(text);
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    /// The number of the sign-in it comes from, which no other has until Windows restarts.
    pub fn logon(&self) -> Option<u64> {
        let about = self.about(TokenStatistics).ok()?;
        // SAFETY: Windows wrote a TOKEN_STATISTICS there.
        let logon = unsafe { &*about.as_ptr().cast::<TOKEN_STATISTICS>() }.AuthenticationId;
        Some(u64::from(logon.HighPart as u32) << 32 | u64::from(logon.LowPart))
    }

    /// In u64s, for what Windows writes there to lie where it should.
    fn about(&self, what: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>> {
        // More than either takes: the longest SID has 68 bytes.
        let mut about = vec![0u64; 64];
        let mut size = 0;
        // SAFETY: the token is open, and the call writes no more than the size it is given.
        let is_read = unsafe {
            GetTokenInformation(
                self.raw(),
                what,
                about.as_mut_ptr().cast(),
                (about.len() * 8) as u32,
                &mut size,
            )
        };
        if is_read == 0 { Err(Error::last_os_error()) } else { Ok(about) }
    }
}

/// The session at Windows' console, or -1 while there is none.
pub fn console() -> i32 {
    // SAFETY: takes nothing; no session is all ones, which is -1.
    unsafe { WTSGetActiveConsoleSessionId() as i32 }
}

pub fn is_console(session: u32) -> bool {
    i32::try_from(session) == Ok(console())
}

/// The sessions with someone signed in.
pub fn sessions() -> Vec<SessionEntry> {
    let mut first: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: Windows writes where its list is and how long; it is copied from and freed once.
    let all: Vec<(u32, i32)> = unsafe {
        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut first, &mut count) == 0
            || first.is_null()
        {
            return Vec::new();
        }
        let list = std::slice::from_raw_parts(first, count as usize);
        let all = list.iter().map(|session| (session.SessionId, session.State)).collect();
        WTSFreeMemory(first.cast());
        all
    };
    let entry = |(id, state): (u32, i32)| {
        let user = told(id, WTSUserName).filter(|user| !user.is_empty())?;
        let user = with_domain(&told(id, WTSDomainName).unwrap_or_default(), &user);
        Some(SessionEntry { id: i32::try_from(id).ok()?, state: state_name(state), user })
    };
    all.into_iter().filter_map(entry).collect()
}

fn told(session: u32, what: WTS_INFO_CLASS) -> Option<String> {
    let mut text = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: Windows writes where its text is, which ends with a nul and is freed once.
    unsafe {
        if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, session, what, &mut text, &mut size) == 0 {
            return None;
        }
        let told = text_at(text);
        WTSFreeMemory(text.cast());
        Some(told)
    }
}

fn with_domain(domain: &str, user: &str) -> String {
    if domain.is_empty() { user.to_owned() } else { format!(r"{domain}\{user}") }
}

/// The name of an account, or its SID again when Windows has none for it.
pub fn account_name(sid: &str) -> String {
    let text = wide(sid);
    let mut binary: PSID = std::ptr::null_mut();
    // The longest names of an account and a domain are well inside this.
    let (mut name, mut domain) = ([0u16; 512], [0u16; 512]);
    let (mut name_size, mut domain_size, mut kind) = (512, 512, 0);
    // SAFETY: the text ends with a nul; the SID is Windows' own and freed once; the names are written
    // into buffers of the sizes given.
    let is_known = unsafe {
        if ConvertStringSidToSidW(text.as_ptr(), &mut binary) == 0 {
            return sid.to_owned();
        }
        let is_known = LookupAccountSidW(
            std::ptr::null(),
            binary,
            name.as_mut_ptr(),
            &mut name_size,
            domain.as_mut_ptr(),
            &mut domain_size,
            &mut kind,
        );
        LocalFree(binary);
        is_known != 0
    };
    if is_known { with_domain(&narrow(&domain), &narrow(&name)) } else { sid.to_owned() }
}

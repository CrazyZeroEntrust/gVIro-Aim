// SPDX-License-Identifier: GPL-3.0-or-later
//! Once-per-session check for a newer GyroAim release on GitHub (WinHTTP, no
//! extra crates). Only asks the public releases API for the latest tag; sends
//! nothing but a `GyroAim/<version>` user agent.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_sys::w;

use crate::config;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "SixEyedVixen/vodka-gyro-aim";
const START_DELAY: Duration = Duration::from_secs(8);

static LATEST: Mutex<Option<String>> = Mutex::new(None);

/// The newer release's tag (e.g. `v0.2.0`), once one has been found.
pub fn available() -> Option<String> {
    LATEST.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub fn release_url(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/{tag}")
}

/// Opens the release page in the default browser.
pub fn open_release_page() {
    let Some(tag) = available() else {
        return;
    };
    let url: Vec<u16> = release_url(&tag).encode_utf16().chain(Some(0)).collect();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            w!("open"),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Starts the background checker. It waits until `check_updates` is on (it
/// can be switched on live from the menu) and then checks once.
pub fn start() {
    let _ = std::thread::Builder::new()
        .name("gyro-aim-update".into())
        .spawn(|| {
            std::thread::sleep(START_DELAY);
            while !config::current().check_updates {
                std::thread::sleep(Duration::from_secs(2));
            }
            match fetch_latest_tag() {
                Ok(tag) if is_newer(&tag, CURRENT) => {
                    tracing::info!(current = CURRENT, latest = %tag, "GyroAim update available: {}", release_url(&tag));
                    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = Some(tag.clone());
                    crate::menu::notify(format!("GyroAim {tag} is available  (you have v{CURRENT})"));
                }
                Ok(tag) => tracing::info!(current = CURRENT, latest = %tag, "GyroAim is up to date"),
                Err(err) => tracing::info!(%err, "GyroAim update check failed"),
            }
        });
}

/// `true` when `tag` (`v1.2.3` or `1.2.3`) is a newer release than `current`.
/// Pre-release tags (`v1.2.3-beta`) are never offered.
pub fn is_newer(tag: &str, current: &str) -> bool {
    fn parse(v: &str) -> Option<[u64; 3]> {
        let v = v.trim().trim_start_matches(['v', 'V']);
        if v.contains('-') {
            return None;
        }
        let mut out = [0u64; 3];
        let mut parts = v.split('.');
        for slot in &mut out {
            *slot = match parts.next() {
                Some(p) => p.parse().ok()?,
                None => 0,
            };
        }
        parts.next().is_none().then_some(out)
    }
    match (parse(tag), parse(current.split('-').next().unwrap_or(current))) {
        (Some(t), Some(c)) => t > c,
        _ => false,
    }
}

/// Pulls `"tag_name": "..."` out of the releases API answer. The tag is only
/// accepted if it is a plain version-like string, since it ends up in a URL.
pub fn parse_tag_name(json: &str) -> Option<String> {
    let at = json.find("\"tag_name\"")? + "\"tag_name\"".len();
    let rest = json[at..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let tag = &rest[..rest.find('"')?];
    let ok = !tag.is_empty()
        && tag.len() <= 32
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    ok.then(|| tag.to_string())
}

struct Handle(*mut std::ffi::c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn fetch_latest_tag() -> Result<String, String> {
    unsafe {
        let agent = wide(&format!("GyroAim/{CURRENT}"));
        let session = Handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 10_000);
        let connect = Handle(WinHttpConnect(session.0, w!("api.github.com"), INTERNET_DEFAULT_HTTPS_PORT, 0));
        if connect.0.is_null() {
            return Err("WinHttpConnect failed".into());
        }
        let path = wide(&format!("/repos/{REPO}/releases/latest"));
        let request = Handle(WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }
        let headers = wide("Accept: application/vnd.github+json\r\n");
        if WinHttpSendRequest(request.0, headers.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0
        {
            return Err("request failed (offline?)".into());
        }
        let mut status = 0u32;
        let mut len = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast(),
            &mut len,
            std::ptr::null_mut(),
        );
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut body = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let mut read = 0u32;
            if WinHttpReadData(request.0, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut read) == 0 {
                return Err("read failed".into());
            }
            if read == 0 || body.len() > 1 << 20 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        parse_tag_name(&String::from_utf8_lossy(&body)).ok_or_else(|| "no tag_name in response".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.1.2", "0.1.1"));
        assert!(is_newer("v0.2", "0.1.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("v0.1.1", "0.1.1"));
        assert!(!is_newer("v0.1.0", "0.1.1"));
        assert!(!is_newer("v0.2.0-beta", "0.1.1"));
        assert!(!is_newer("nightly", "0.1.1"));
    }

    #[test]
    fn reads_tag_name_and_rejects_odd_tags() {
        let json = r#"{"url":"x","html_url":"y","tag_name" : "v0.2.0","name":"GyroAim v0.2.0"}"#;
        assert_eq!(parse_tag_name(json).as_deref(), Some("v0.2.0"));
        assert_eq!(parse_tag_name(r#"{"tag_name":"v1 && calc"}"#), None);
        assert_eq!(parse_tag_name(r#"{"message":"Not Found"}"#), None);
    }
}

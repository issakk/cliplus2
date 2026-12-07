//! "A newer release exists" — checked, never installed.
//!
//! The download is still a manual step on purpose: replacing an exe while it is
//! running is the kind of feature that fails only in the field, and the tray
//! already opens the release page. What this adds is the one thing the app could
//! not do before — notice that a release page exists at all.
//!
//! The check is one GET through WinHTTP, so no HTTP client crate joins the build
//! for it. It runs on a thread of its own, after the tray is up; a failed check is
//! a log line, never a dialog.

use std::sync::Mutex;
use std::time::Duration;

use crate::log;
use crate::tray;
use crate::win;

const RELEASE_HOST: &str = "api.github.com";
const RELEASE_API_PATH: &str = "/repos/issakk/cliplus2/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/issakk/cliplus2/releases/latest";

/// The newest release tag found, without the leading `v`. `None` until a check
/// succeeds and finds something newer.
static AVAILABLE: Mutex<Option<String>> = Mutex::new(None);

/// What the tray menu shows, and `None` when this build is current.
pub fn available_version() -> Option<String> {
    AVAILABLE.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

pub fn release_page() -> &'static str {
    RELEASE_PAGE
}

/// Checks once shortly after startup, then once a day.
///
/// The delay is not timidity: the tray is created on the platform thread during
/// the first update, and the balloon needs that icon to exist. A detached thread
/// keeps a slow or blocked request away from the tray, the popup and shutdown.
pub fn start_background_check() {
    let spawned = std::thread::Builder::new()
        .name("clipplus-update".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(20));
            loop {
                check_once();
                std::thread::sleep(Duration::from_secs(24 * 3600));
            }
        });

    if let Err(err) = spawned {
        log::warn(&format!("update check thread could not be spawned: {err}"));
    }
}

fn check_once() {
    let local = env!("CARGO_PKG_VERSION");
    let tag = match fetch_latest_tag() {
        Ok(tag) => tag,
        Err(err) => {
            log::info(&format!("update check: {err}"));
            return;
        }
    };

    if !is_newer(&tag, local) {
        log::info(&format!("update check: {local} is current (latest {tag})"));
        return;
    }

    let version = tag
        .trim_start_matches(|ch| ch == 'v' || ch == 'V')
        .to_string();

    {
        let mut slot = AVAILABLE.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_deref() == Some(version.as_str()) {
            return;
        }
        *slot = Some(version.clone());
    }

    log::info(&format!("update check: {version} is newer than {local}"));
    tray::notify_new_version(&version);
}

fn fetch_latest_tag() -> Result<String, String> {
    let body = http_get(RELEASE_HOST, RELEASE_API_PATH)?;
    parse_tag(&body).ok_or_else(|| format!("no tag_name in {} bytes of JSON", body.len()))
}

fn http_get(host: &str, path: &str) -> Result<String, String> {
    let agent = win::wide(&format!("ClipPlus/{}", env!("CARGO_PKG_VERSION")));
    let session = unsafe {
        win::WinHttpOpen(
            agent.as_ptr(),
            win::WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if session == 0 {
        return Err(format!("WinHttpOpen failed ({})", win::last_error()));
    }

    let result = with_session(session, host, path);
    unsafe {
        win::WinHttpCloseHandle(session);
    }
    result
}

fn with_session(session: win::HINTERNET, host: &str, path: &str) -> Result<String, String> {
    // Bounded end to end: a black-holed connection must not hold this thread —
    // and, through it, process shutdown — forever.
    unsafe {
        win::WinHttpSetTimeouts(session, 5_000, 5_000, 5_000, 5_000);
    }

    let host_w = win::wide(host);
    let connect = unsafe {
        win::WinHttpConnect(
            session,
            host_w.as_ptr(),
            win::INTERNET_DEFAULT_HTTPS_PORT,
            0,
        )
    };
    if connect == 0 {
        return Err(format!("WinHttpConnect failed ({})", win::last_error()));
    }

    let result = with_connection(connect, path);
    unsafe {
        win::WinHttpCloseHandle(connect);
    }
    result
}

fn with_connection(connect: win::HINTERNET, path: &str) -> Result<String, String> {
    let verb = win::wide("GET");
    let path_w = win::wide(path);

    let request = unsafe {
        win::WinHttpOpenRequest(
            connect,
            verb.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            win::WINHTTP_FLAG_SECURE,
        )
    };
    if request == 0 {
        return Err(format!(
            "WinHttpOpenRequest failed ({})",
            win::last_error()
        ));
    }

    let result = with_request(request);
    unsafe {
        win::WinHttpCloseHandle(request);
    }
    result
}

fn with_request(request: win::HINTERNET) -> Result<String, String> {
    // GitHub answers an unauthenticated request without a User-Agent with 403,
    // and WinHTTP's own agent string varies with the OS build.
    let headers = win::wide("Accept: application/vnd.github+json\r\nUser-Agent: ClipPlus\r\n");
    let sent = unsafe {
        win::WinHttpSendRequest(
            request,
            headers.as_ptr(),
            u32::MAX,
            std::ptr::null(),
            0,
            0,
            0,
        )
    };
    if sent == 0 {
        return Err(format!(
            "WinHttpSendRequest failed ({})",
            win::last_error()
        ));
    }

    if unsafe { win::WinHttpReceiveResponse(request, std::ptr::null_mut()) } == 0 {
        return Err(format!(
            "WinHttpReceiveResponse failed ({})",
            win::last_error()
        ));
    }

    let mut status: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let queried = unsafe {
        win::WinHttpQueryHeaders(
            request,
            win::WINHTTP_QUERY_STATUS_CODE | win::WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut std::ffi::c_void,
            &mut size,
            std::ptr::null_mut(),
        )
    };
    if queried == 0 {
        return Err(format!(
            "WinHttpQueryHeaders failed ({})",
            win::last_error()
        ));
    }
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }

    let mut body: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let mut read: u32 = 0;
        let ok = unsafe {
            win::WinHttpReadData(
                request,
                buffer.as_mut_ptr() as *mut std::ffi::c_void,
                buffer.len() as u32,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(format!("WinHttpReadData failed ({})", win::last_error()));
        }
        if read == 0 {
            break;
        }

        body.extend_from_slice(&buffer[..read as usize]);
        if body.len() > 64 * 1024 {
            return Err("response too large".to_string());
        }
    }

    String::from_utf8(body).map_err(|err| format!("response is not UTF-8: {err}"))
}

/// `{"tag_name":"v0.3.1", …}` → `v0.3.1`.
///
/// Hand-parsed because the only thing wanted out of the release JSON is this one
/// string, and a JSON dependency for one field would be the largest crate in the
/// build.
fn parse_tag(json: &str) -> Option<String> {
    let key = "\"tag_name\"";
    let rest = json.get(json.find(key)? + key.len()..)?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn is_newer(remote: &str, local: &str) -> bool {
    parse_version(remote) > parse_version(local)
}

/// `v0.3.1` → `[0, 3, 1]`. A pre-release suffix (`-rc1`) collapses to what comes
/// before it: `releases/latest` never points at one, and full SemVer ordering is
/// more rules than this comparison is worth.
fn parse_version(text: &str) -> Vec<u32> {
    text.trim()
        .trim_start_matches(|ch| ch == 'v' || ch == 'V')
        .split(|ch| ch == '.' || ch == '-' || ch == '+')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_v_and_padding_do_not_confuse_the_comparison() {
        assert!(is_newer("v0.3.0", "0.2.0"));
        assert!(is_newer("0.2.10", "0.2.9"));
        assert!(is_newer("  V1.0  ", "0.9.9"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        // A missing component reads as zero, so 0.2 and 0.2.0 are the same
        // version and neither is "newer".
        assert!(!is_newer("0.2", "0.2.0"));
        assert!(is_newer("0.2.1", "0.2"));
    }

    #[test]
    fn the_tag_is_read_out_of_the_release_json() {
        assert_eq!(
            parse_tag(r#"{"url":"…","tag_name":"v0.3.1","name":"0.3.1"}"#).as_deref(),
            Some("v0.3.1")
        );
        assert_eq!(parse_tag(r#"{"tag_name": "0.3.1"}"#).as_deref(), Some("0.3.1"));
        assert_eq!(parse_tag("{}"), None);
        assert_eq!(parse_tag(""), None);
    }
}

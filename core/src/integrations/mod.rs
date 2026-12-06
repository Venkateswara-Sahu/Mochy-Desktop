// things outside mochy that follow what's playing, discord's status and the scrobble sites

pub mod discord;
pub mod scrobble;

fn is_web_url(url: &str) -> bool {
    if url.contains('\0') {
        return false;
    }
    url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
}

#[cfg(target_os = "windows")]
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ShellExecuteW passes the url straight to the browser instead of going through cmd.exe, which splits query strings on `&`
#[cfg(target_os = "windows")]
fn open_windows(url: &str) -> bool {
    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut core::ffi::c_void, co_init: u32) -> i32;
        fn CoUninitialize();
    }
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const SW_SHOWNORMAL: i32 = 1;

    // Last.fm auth calls this from a Tokio worker thread, and ShellExecuteW expects COM on the calling thread for modern/MSIX browsers
    let com_hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let op = wide_null("open");
    let target = wide_null(url);
    let result = unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if com_hr == S_OK || com_hr == S_FALSE {
        unsafe { CoUninitialize() };
    }
    // shell32 reports success with any value greater than 32
    result > 32
}

// opens a link in the person's own browser
pub fn open_in_browser(url: &str) -> bool {
    if !is_web_url(url) {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn().is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        open_windows(url)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_url_check_keeps_multi_param_links_and_blocks_non_web_targets() {
        assert!(is_web_url("https://www.last.fm/api/auth/?api_key=abc&token=xyz"));
        assert!(is_web_url("http://example.com/a?b=1&c=2"));
        assert!(!is_web_url(""));
        assert!(!is_web_url("file:///C:/Windows/System32/calc.exe"));
        assert!(!is_web_url("cmd.exe"));
        assert!(!is_web_url("https://example.com/\0evil"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wide_encoding_preserves_ampersand_query_params() {
        let url = "https://www.last.fm/api/auth/?api_key=abc&token=xyz";
        let wide = wide_null(url);
        assert_eq!(wide.last(), Some(&0));
        let decoded = String::from_utf16(&wide[..wide.len() - 1]).unwrap();
        assert_eq!(decoded, url);
    }
}

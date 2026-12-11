use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Scheduled Task name registered in Windows Task Scheduler.
pub const AUTOSTART_TASK_NAME: &str = "WinFlow";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Escape XML reserved characters in text nodes.
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Unescape standard XML entities in a single left-to-right pass.
fn xml_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(pos) = rest.find('&') {
            out.push_str(&rest[..pos]);
            let after_amp = &rest[pos..];
            if let Some(stripped) = after_amp.strip_prefix("&amp;") {
                out.push('&');
                rest = stripped;
            } else if let Some(stripped) = after_amp.strip_prefix("&lt;") {
                out.push('<');
                rest = stripped;
            } else if let Some(stripped) = after_amp.strip_prefix("&gt;") {
                out.push('>');
                rest = stripped;
            } else if let Some(stripped) = after_amp.strip_prefix("&quot;") {
                out.push('"');
                rest = stripped;
            } else if let Some(stripped) = after_amp.strip_prefix("&apos;") {
                out.push('\'');
                rest = stripped;
            } else {
                out.push('&');
                rest = &after_amp[1..];
            }
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

/// Encode a string as UTF-16LE with leading BOM (`0xFF, 0xFE`).
fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + s.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Decode `schtasks /Query /XML` stdout from UTF-16LE (with or without BOM),
/// UTF-16BE with BOM, or UTF-8.
fn decode_schtasks_xml(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16_units(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16_units(rest, u16::from_be_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if bytes.len() >= 2
        && bytes.len() % 2 == 0
        && bytes.chunks_exact(2).take(16).any(|pair| pair[1] == 0)
    {
        return decode_utf16_units(bytes, u16::from_le_bytes);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16_units(bytes: &[u8], from_bytes: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| from_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn strip_verbatim_prefix(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        // Keep UNC verbatim prefix intact if encountered; strip plain drive prefix.
        if !rest.to_ascii_uppercase().starts_with(r"UNC\") {
            return rest;
        }
    }
    path
}

fn format_command_path(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let clean = strip_verbatim_prefix(&raw);
    if clean.chars().any(char::is_whitespace) {
        xml_escape(&format!("\"{clean}\""))
    } else {
        xml_escape(clean)
    }
}

fn format_work_dir(work_dir: &Path) -> String {
    let raw = work_dir.to_string_lossy();
    let clean = strip_verbatim_prefix(&raw);
    xml_escape(clean)
}

/// Build the Windows Task Scheduler 1.2 XML definition for elevated logon autostart.
fn build_task_xml(exe_path: &Path, work_dir: &Path, user_id: Option<&str>) -> String {
    let user_tag = user_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!("<UserId>{}</UserId>", xml_escape(id)))
        .unwrap_or_default();

    let command = format_command_path(exe_path);
    let working_dir = format_work_dir(work_dir);

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
         \x20 <RegistrationInfo>\r\n\
         \x20   <Description>WinFlow - GPU Window Animations (Elevated Autostart)</Description>\r\n\
         \x20 </RegistrationInfo>\r\n\
         \x20 <Triggers>\r\n\
         \x20   <LogonTrigger>\r\n\
         \x20     <Enabled>true</Enabled>\r\n\
         \x20     {user_tag}\r\n\
         \x20   </LogonTrigger>\r\n\
         \x20 </Triggers>\r\n\
         \x20 <Principals>\r\n\
         \x20   <Principal id=\"Author\">\r\n\
         \x20     {user_tag}\r\n\
         \x20     <LogonType>InteractiveToken</LogonType>\r\n\
         \x20     <RunLevel>HighestAvailable</RunLevel>\r\n\
         \x20   </Principal>\r\n\
         \x20 </Principals>\r\n\
         \x20 <Settings>\r\n\
         \x20   <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
         \x20   <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
         \x20   <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
         \x20   <AllowHardTerminate>true</AllowHardTerminate>\r\n\
         \x20   <StartWhenAvailable>false</StartWhenAvailable>\r\n\
         \x20   <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\r\n\
         \x20   <IdleSettings>\r\n\
         \x20     <StopOnIdleEnd>false</StopOnIdleEnd>\r\n\
         \x20     <RestartOnIdle>false</RestartOnIdle>\r\n\
         \x20   </IdleSettings>\r\n\
         \x20   <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
         \x20   <Enabled>true</Enabled>\r\n\
         \x20   <Hidden>false</Hidden>\r\n\
         \x20   <RunOnlyIfIdle>false</RunOnlyIfIdle>\r\n\
         \x20   <WakeToRun>false</WakeToRun>\r\n\
         \x20   <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
         \x20   <Priority>5</Priority>\r\n\
         \x20 </Settings>\r\n\
         \x20 <Actions Context=\"Author\">\r\n\
         \x20   <Exec>\r\n\
         \x20     <Command>{command}</Command>\r\n\
         \x20     <WorkingDirectory>{working_dir}</WorkingDirectory>\r\n\
         \x20   </Exec>\r\n\
         \x20 </Actions>\r\n\
         </Task>\r\n"
    )
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str, start: usize) -> Option<usize> {
    let hay = haystack.as_bytes();
    let ned = needle.as_bytes();
    if ned.is_empty() {
        return Some(start);
    }
    if start >= hay.len() || hay.len() - start < ned.len() {
        return None;
    }
    (start..=hay.len() - ned.len()).find(|&idx| hay[idx..idx + ned.len()].eq_ignore_ascii_case(ned))
}

fn extract_next_xml_tag_value<'a>(
    xml: &'a str,
    tag_name: &str,
    from: usize,
) -> Option<(&'a str, usize)> {
    let open_prefix = format!("<{tag_name}");
    let close_tag = format!("</{tag_name}>");
    let mut search_from = from;
    while let Some(tag_start) = find_ascii_case_insensitive(xml, &open_prefix, search_from) {
        let after_name = tag_start + open_prefix.len();
        let next_byte = xml.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            search_from = after_name;
            continue;
        }
        let open_end = xml[after_name..].find('>')? + after_name;
        if xml.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            search_from = open_end + 1;
            continue;
        }
        let val_start = open_end + 1;
        let close_start = find_ascii_case_insensitive(xml, &close_tag, val_start)?;
        return Some((&xml[val_start..close_start], close_start + close_tag.len()));
    }
    None
}

fn extract_xml_tag_value<'a>(xml: &'a str, tag_name: &str) -> Option<&'a str> {
    extract_next_xml_tag_value(xml, tag_name, 0).map(|(val, _)| val)
}

fn has_disabled_enabled_tag(xml: &str) -> bool {
    let mut cursor = 0;
    while let Some((val, next_cursor)) = extract_next_xml_tag_value(xml, "Enabled", cursor) {
        if val.trim().eq_ignore_ascii_case("false") {
            return true;
        }
        cursor = next_cursor;
    }
    false
}

fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    let slash_normalized = unquoted.replace('/', "\\");
    let without_prefix = strip_verbatim_prefix(&slash_normalized);
    without_prefix.to_lowercase()
}

/// Verify that exported Task Scheduler XML represents an active, elevated
/// logon autostart task pointing to `expected_exe`.
fn xml_matches_autostart(xml: &str, expected_exe: &Path) -> bool {
    let has_highest_available = extract_xml_tag_value(xml, "RunLevel")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("HighestAvailable"));
    if !has_highest_available {
        return false;
    }

    let has_logon_trigger = find_ascii_case_insensitive(xml, "<LogonTrigger", 0).is_some();
    if !has_logon_trigger || has_disabled_enabled_tag(xml) {
        return false;
    }

    let Some(raw_cmd) = extract_xml_tag_value(xml, "Command") else {
        return false;
    };
    let decoded_cmd = xml_unescape(raw_cmd);
    let expected_raw = expected_exe.to_string_lossy();
    normalize_windows_path(&decoded_cmd) == normalize_windows_path(&expected_raw)
}

/// Returns `true` if the current process token is elevated (Administrator).
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn current_user_id() -> Option<String> {
    let user = std::env::var("USERNAME").ok()?;
    let user = user.trim();
    if user.is_empty() {
        return None;
    }
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.trim().is_empty() => Some(format!("{}\\{user}", domain.trim())),
        _ => Some(user.to_string()),
    }
}

/// Returns `true` when Task Scheduler task `"WinFlow"` exists, is enabled at
/// logon with `HighestAvailable`, and points to the current executable.
pub fn is_autostart_enabled() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(output) = Command::new("schtasks.exe")
        .args(["/Query", "/TN", AUTOSTART_TASK_NAME, "/XML"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let xml = decode_schtasks_xml(&output.stdout);
    xml_matches_autostart(&xml, &exe)
}

fn format_schtasks_failure(action: &str, output: &std::process::Output) -> String {
    let code = output
        .status
        .code()
        .map_or_else(|| "unknown".to_string(), |c| c.to_string());
    let stderr = decode_schtasks_xml(&output.stderr);
    let stdout = decode_schtasks_xml(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        "no diagnostic output".to_string()
    };

    if is_process_elevated() {
        format!("{action} failed (exit code {code}): {detail}")
    } else {
        format!(
            "{action} failed (exit code {code}): {detail} (Administrator privileges are required)"
        )
    }
}

/// Register or update the elevated logon Task Scheduler entry `"WinFlow"`.
pub fn enable_autostart() -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to resolve current executable path: {e}"))?;
    let work_dir = exe
        .parent()
        .ok_or_else(|| "failed to determine executable directory".to_string())?;
    let user_id = current_user_id();
    let xml = build_task_xml(&exe, work_dir, user_id.as_deref());
    let bytes = encode_utf16le_with_bom(&xml);

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path = std::env::temp_dir().join(format!(
        "winflow_task_{}_{}.xml",
        std::process::id(),
        seq
    ));
    let _temp_guard = TempFileGuard(temp_path.clone());

    std::fs::write(&temp_path, &bytes)
        .map_err(|e| format!("failed to write temporary task XML: {e}"))?;

    let output = Command::new("schtasks.exe")
        .arg("/Create")
        .arg("/TN")
        .arg(AUTOSTART_TASK_NAME)
        .arg("/XML")
        .arg(&temp_path)
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to launch schtasks.exe: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(format_schtasks_failure("schtasks /Create", &output))
    }
}

/// Remove the `"WinFlow"` Task Scheduler entry if present.
pub fn disable_autostart() -> Result<(), String> {
    let output = Command::new("schtasks.exe")
        .args(["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to launch schtasks.exe: {e}"))?;

    if output.status.success() || !is_autostart_enabled() {
        Ok(())
    } else {
        Err(format_schtasks_failure("schtasks /Delete", &output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_handles_special_chars_and_cjk() {
        let raw = r#"D:\Win自带分类文件夹\A&B <"WinFlow">'test'"#;
        let escaped = xml_escape(raw);
        assert_eq!(
            escaped,
            r#"D:\Win自带分类文件夹\A&amp;B &lt;&quot;WinFlow&quot;&gt;&apos;test&apos;"#
        );
        assert_eq!(xml_unescape(&escaped), raw);
    }

    #[test]
    fn encode_and_decode_utf16le_bom_preserves_chinese_paths() {
        let sample =
            r#"<?xml version="1.0" encoding="UTF-16"?><Command>"D:\Win自带分类文件夹\桌面\Windows _animations\winflow\winflow.exe"</Command>"#;
        let encoded = encode_utf16le_with_bom(sample);
        assert_eq!(&encoded[..2], &[0xFF, 0xFE]);
        assert_eq!(decode_schtasks_xml(&encoded), sample);
        // Also handle BOM-less UTF-16LE and UTF-8.
        assert_eq!(decode_schtasks_xml(&encoded[2..]), sample);
        assert_eq!(decode_schtasks_xml(sample.as_bytes()), sample);
    }

    #[test]
    fn build_task_xml_sets_highest_available_and_battery_and_no_timeout() {
        let exe = Path::new(r"D:\Win自带分类文件夹\桌面\Windows _animations\winflow\winflow.exe");
        let work_dir = Path::new(r"D:\Win自带分类文件夹\桌面\Windows _animations\winflow");
        let xml = build_task_xml(exe, work_dir, Some(r"MYPC\Ethan"));

        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<UserId>MYPC\\Ethan</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains(
            "<Command>&quot;D:\\Win自带分类文件夹\\桌面\\Windows _animations\\winflow\\winflow.exe&quot;</Command>"
        ));
        assert!(xml.contains(
            "<WorkingDirectory>D:\\Win自带分类文件夹\\桌面\\Windows _animations\\winflow</WorkingDirectory>"
        ));
    }

    #[test]
    fn xml_matches_autostart_handles_quoted_cjk_path_and_rejects_non_elevated_or_other_exe() {
        let exe = Path::new(r"D:\Win自带分类文件夹\桌面\Windows _animations\winflow\winflow.exe");
        let work_dir = Path::new(r"D:\Win自带分类文件夹\桌面\Windows _animations\winflow");
        let xml = build_task_xml(exe, work_dir, Some(r"MYPC\Ethan"));

        assert!(xml_matches_autostart(&xml, exe));

        // Matches with forward slashes / verbatim prefix / case differences.
        let verbatim_exe =
            Path::new(r"\\?\d:/Win自带分类文件夹/桌面/Windows _animations/winflow/WINFLOW.EXE");
        assert!(xml_matches_autostart(&xml, verbatim_exe));

        // Rejects LeastPrivilege / non-elevated RunLevel.
        let non_elevated = xml.replace("HighestAvailable", "LeastPrivilege");
        assert!(!xml_matches_autostart(&non_elevated, exe));

        // Rejects disabled task.
        let disabled = xml.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>");
        assert!(!xml_matches_autostart(&disabled, exe));

        // Rejects pointing to another executable.
        let other_exe = Path::new(r"C:\Other\winflow.exe");
        assert!(!xml_matches_autostart(&xml, other_exe));
    }
}

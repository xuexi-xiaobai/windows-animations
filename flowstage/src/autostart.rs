//! Windows Task Scheduler elevated auto-start and UAC elevation helpers for FlowStage.

use std::ffi::{c_void, OsStr};
use std::fs;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Name of the Windows Task Scheduler task used for UAC-free elevated auto-start.
pub const AUTOSTART_TASK_NAME: &str = "FlowStageAutoStart";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns `true` if the current process token is elevated (Administrator).
pub fn is_running_as_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }

        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut return_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut return_len,
        )
        .is_ok();

        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Returns `true` if the `FlowStageAutoStart` Task Scheduler task currently exists.
pub fn is_autostart_enabled() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", AUTOSTART_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Registers (or updates) the `FlowStageAutoStart` scheduled task to launch `exe_path`
/// at user logon with highest available privileges (no UAC prompt on boot).
pub fn enable_autostart_admin(exe_path: &Path) -> Result<(), String> {
    let xml = build_task_xml(exe_path);
    let xml_bytes = encode_utf16le_with_bom(&xml);
    let xml_path = std::env::temp_dir().join("flowstage_autostart.xml");

    fs::write(&xml_path, xml_bytes)
        .map_err(|e| format!("failed to write temporary task XML {:?}: {e}", xml_path))?;

    let xml_arg = xml_path.to_string_lossy().into_owned();
    let output = Command::new("schtasks")
        .args(["/Create", "/TN", AUTOSTART_TASK_NAME, "/XML", &xml_arg, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let _ = fs::remove_file(&xml_path);

    let output = output.map_err(|e| format!("failed to run schtasks /Create: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format_schtasks_error("/Create", &output))
    }
}

/// Deletes the `FlowStageAutoStart` scheduled task.
pub fn disable_autostart_admin() -> Result<(), String> {
    let output = Command::new("schtasks")
        .args(["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to run schtasks /Delete: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(format_schtasks_error("/Delete", &output))
    }
}

/// Relaunches `exe_path` via UAC (`runas` verb). Returns `true` if ShellExecuteW succeeded.
pub fn relaunch_as_admin(exe_path: &Path, args: &str) -> bool {
    let exe_wide = to_wide_null(exe_path.as_os_str());
    let args_wide: Option<Vec<u16>> = if args.is_empty() {
        None
    } else {
        Some(args.encode_utf16().chain(std::iter::once(0)).collect())
    };
    let workdir_wide: Option<Vec<u16>> = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| to_wide_null(p.as_os_str()));

    let exe_pcwstr = PCWSTR::from_raw(exe_wide.as_ptr());
    let args_pcwstr = args_wide
        .as_ref()
        .map(|v| PCWSTR::from_raw(v.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    let workdir_pcwstr = workdir_wide
        .as_ref()
        .map(|v| PCWSTR::from_raw(v.as_ptr()))
        .unwrap_or_else(PCWSTR::null);

    unsafe {
        let res = ShellExecuteW(
            None,
            w!("runas"),
            exe_pcwstr,
            args_pcwstr,
            workdir_pcwstr,
            SW_SHOWNORMAL,
        );
        (res.0 as isize) > 32
    }
}

fn build_task_xml(exe_path: &Path) -> String {
    let command = xml_escape(&exe_path.to_string_lossy());
    let workdir_line = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| {
            format!(
                "\n      <WorkingDirectory>{}</WorkingDirectory>",
                xml_escape(&p.to_string_lossy())
            )
        })
        .unwrap_or_default();

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>FlowStage Auto-Start (Administrator)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>{workdir_line}
    </Exec>
  </Actions>
</Task>
"#
    )
}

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

fn encode_utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn format_schtasks_error(action: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit code {:?}", output.status.code())
    };
    format!("schtasks {action} failed: {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn build_task_xml_contains_required_elements() {
        let exe = PathBuf::from(r"C:\Program Files\FlowStage\flowstage.exe");
        let xml = build_task_xml(&exe);

        assert!(xml.contains(r#"<?xml version="1.0" encoding="UTF-16"?>"#));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<Enabled>true</Enabled>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains(r"<Command>C:\Program Files\FlowStage\flowstage.exe</Command>"));
        assert!(
            xml.contains(r"<WorkingDirectory>C:\Program Files\FlowStage</WorkingDirectory>")
        );
    }

    #[test]
    fn build_task_xml_escapes_special_characters() {
        let exe = PathBuf::from(r"C:\Apps\R&D <Beta>\Flow&Stage.exe");
        let xml = build_task_xml(&exe);

        assert!(
            xml.contains(r"<Command>C:\Apps\R&amp;D &lt;Beta&gt;\Flow&amp;Stage.exe</Command>")
        );
        assert!(
            xml.contains(r"<WorkingDirectory>C:\Apps\R&amp;D &lt;Beta&gt;</WorkingDirectory>")
        );
        assert!(!xml.contains("<Beta>"));
    }

    #[test]
    fn utf16le_bom_encoding_is_valid() {
        let bytes = encode_utf16le_with_bom("AB");
        assert_eq!(bytes, vec![0xFF, 0xFE, b'A', 0x00, b'B', 0x00]);
    }
}

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    println!("cargo:rerun-if-changed=assets/flowstage.ico");
    println!("cargo:rerun-if-changed=assets/flowstage.rc");

    let rc_exe = match find_rc_exe() {
        Some(path) => path,
        None => {
            println!(
                "cargo:warning=Windows SDK rc.exe not found on PATH or under Windows Kits\\10\\bin; flowstage.exe will be built without an embedded icon resource."
            );
            return;
        }
    };

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("flowstage.res");

    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg("assets/flowstage.rc")
        .output()
        .unwrap_or_else(|err| {
            panic!(
                "Failed to spawn Windows Resource Compiler ({}): {}",
                rc_exe.display(),
                err
            )
        });

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "rc.exe ({}) failed with status {} while compiling assets/flowstage.rc:\nstdout: {}\nstderr: {}",
            rc_exe.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }

    println!("cargo:rustc-link-arg-bin=flowstage={}", res_path.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(path) = find_on_path("rc.exe") {
        return Some(path);
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };

    let program_files_x86 = env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let kits_bin = program_files_x86.join(r"Windows Kits\10\bin");

    if let Ok(entries) = std::fs::read_dir(&kits_bin) {
        let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                let name = entry.file_name();
                let name_str = name.to_str()?;
                let parts: Vec<u32> = name_str
                    .split('.')
                    .map(|p| p.parse::<u32>().ok())
                    .collect::<Option<Vec<_>>>()?;
                if parts.is_empty() {
                    return None;
                }
                Some((parts, path))
            })
            .collect();

        versions.sort_by(|a, b| b.0.cmp(&a.0));

        for (_, ver_dir) in versions {
            let candidate = ver_dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let fallback = kits_bin.join(arch).join("rc.exe");
    if fallback.is_file() {
        return Some(fallback);
    }

    None
}

fn find_on_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = Path::new(&dir).join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

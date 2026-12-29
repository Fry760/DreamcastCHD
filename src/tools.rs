use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ToolPaths {
    pub cdirip: Option<PathBuf>,
    pub chdman: Option<PathBuf>,
}

impl ToolPaths {
    pub fn detect() -> Self {
        Self {
            cdirip: locate_tool("cdirip"),
            chdman: locate_tool("chdman"),
        }
    }
}

pub fn locate_tool(name: &str) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    // 1. Check bundled app locations first:
    //    - macOS: Contents/Resources/bin/<name> or sibling
    //    - Windows/Linux: <exe_dir>/bin/<name>.exe or <exe_dir>/<name>.exe
    if let Ok(exe_path) = env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            if let Some(contents_dir) = exe_dir.parent() {
                let bundled_bin = contents_dir.join("Resources").join("bin").join(&bin_name);
                if is_executable(&bundled_bin) {
                    return Some(bundled_bin);
                }
            }
            let local_bin = exe_dir.join("bin").join(&bin_name);
            if is_executable(&local_bin) {
                return Some(local_bin);
            }
            let sibling = exe_dir.join(&bin_name);
            if is_executable(&sibling) {
                return Some(sibling);
            }
            if let Some(contents_dir) = exe_dir.parent() {
                let resource = contents_dir.join("Resources").join(&bin_name);
                if is_executable(&resource) {
                    return Some(resource);
                }
            }
        }
    }

    // 2. Fallback to standard Homebrew locations on macOS/Linux
    #[cfg(not(windows))]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let candidate = Path::new(dir).join(&bin_name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }

    // 3. Fallback to PATH lookup
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(&bin_name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

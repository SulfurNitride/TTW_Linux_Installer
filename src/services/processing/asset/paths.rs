use std::fs;
use std::path::{Path, PathBuf};

/// Find a file with case-insensitive matching for Linux compatibility.
pub(super) fn find_file_case_insensitive(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }

    let parent = path.parent()?;
    let file_name = path.file_name()?.to_string_lossy().to_lowercase();
    let actual_parent = find_dir_case_insensitive(parent)?;

    if let Ok(entries) = fs::read_dir(&actual_parent) {
        for entry in entries.filter_map(|e| e.ok()) {
            if entry.file_name().to_string_lossy().to_lowercase() == file_name {
                return Some(entry.path());
            }
        }
    }

    None
}

fn find_dir_case_insensitive(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }

    let mut current = PathBuf::new();
    let components: Vec<_> = path.components().collect();

    for (i, component) in components.iter().enumerate() {
        let comp_str = component.as_os_str().to_string_lossy();

        if i == 0 {
            current.push(component);
            if !current.exists() {
                return None;
            }
            continue;
        }

        let target = comp_str.to_lowercase();
        let mut found = false;

        if let Ok(entries) = fs::read_dir(&current) {
            for entry in entries.filter_map(|e| e.ok()) {
                if entry.file_name().to_string_lossy().to_lowercase() == target {
                    current = entry.path();
                    found = true;
                    break;
                }
            }
        }

        if !found {
            current.push(component);
            if !current.exists() {
                return None;
            }
        }
    }

    current.exists().then_some(current)
}

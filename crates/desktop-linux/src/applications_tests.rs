use super::*;

#[test]
fn only_programs_with_just_single_file_codes_start_once_per_file() {
    for exec in ["feh %f", "viewer --open %u", "editor %f %c"] {
        assert!(one_file_per_process(exec), "{exec}");
    }
    for exec in [
        "eog %U",
        "mpv -- %F",
        "vlc %f %F",
        "launcher",
        "printf 100%%f",
    ] {
        assert!(!one_file_per_process(exec), "{exec}");
    }
}

#[test]
fn a_command_takes_files_only_through_real_field_codes() {
    assert!(takes_files("mpv %f"));
    assert!(takes_files("gimp %U"));
    assert!(!takes_files("printf 100%%f"));
    assert!(!takes_files("htop"));
}

#[test]
fn detects_application_desktop_entries_and_ignores_links_or_invalid_files() {
    assert!(is_application_desktop_entry(
        "[Desktop Entry]\nType=Application\nName=Blender\nExec=blender %f\n"
    ));
    assert!(!is_application_desktop_entry(
        "[Desktop Entry]\nType=Link\nName=Site\nURL=https://example.com\n"
    ));
    assert!(!is_application_desktop_entry(
        "[Desktop Entry]\nType=Application\nName=Broken\n"
    ));
    assert!(!is_application_desktop_entry("not a desktop file"));
}

#[tokio::test]
async fn launch_desktop_entry_resolves_sibling_executable_and_runs_it() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let app_script = dir.path().join("portable-app");
    let marker = dir.path().join("ran.txt");
    fs::write(
        &app_script,
        format!("#!/bin/sh\npwd > {}\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&app_script, Permissions::from_mode(0o755)).unwrap();

    let desktop = dir.path().join("portable.desktop");
    fs::write(
        &desktop,
        "[Desktop Entry]\nType=Application\nName=Portable\nExec=portable-app %f\n",
    )
    .unwrap();

    launch_desktop_entry(&desktop, &TerminalChoice::Automatic)
        .await
        .unwrap();

    let mut recorded = None;
    for _ in 0..50 {
        if let Ok(content) = fs::read_to_string(&marker) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                recorded = Some(trimmed.to_owned());
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        recorded.as_deref(),
        Some(dir.path().canonicalize().unwrap().to_str().unwrap())
    );
}

#[tokio::test]
async fn launch_desktop_entry_reports_error_when_exec_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = dir.path().join("missing.desktop");
    std::fs::write(
        &desktop,
        "[Desktop Entry]\nType=Application\nName=Missing App\nExec=no-such-bennu-binary-xyz\n",
    )
    .unwrap();

    let error = launch_desktop_entry(&desktop, &TerminalChoice::Automatic)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        OpenError::Launch { application, .. } if application == "Missing App"
    ));
}

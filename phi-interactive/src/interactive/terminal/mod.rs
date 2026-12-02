pub(super) mod clipboard;
mod input;

pub(super) use input::next_terminal_event;

use std::{env, io::Write, path::Path};

pub(super) async fn edit_transcript(lines: &[phi_tui::StyledLine]) -> anyhow::Result<()> {
    let mut file = tempfile::Builder::new().suffix(".txt").tempfile()?;
    for line in lines {
        writeln!(file, "{}", line.text.trim_end())?;
    }
    file.flush()?;
    // Close the descriptor before opening the file in an external editor on Windows.
    let path = file.into_temp_path();
    open_editor(&path).await
}

pub(super) async fn edit_file(path: &Path) -> anyhow::Result<()> {
    let path = std::path::absolute(path)?;
    anyhow::ensure!(path.is_file(), "Not a file: {}", path.display());
    open_editor(&path).await
}

async fn open_editor(path: &Path) -> anyhow::Result<()> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| env::var_os(name))
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".into()
            } else {
                "vi".into()
            }
        });
    #[cfg(unix)]
    let mut command = {
        let mut command = tokio::process::Command::new("sh");
        let mut script = std::ffi::OsString::from("exec ");
        script.push(editor);
        script.push(" \"$1\"");
        command.arg("-c").arg(script).arg("editor");
        command
    };
    #[cfg(not(unix))]
    let mut command = tokio::process::Command::new(editor);
    let status = command.arg(path).kill_on_drop(true).status().await?;
    anyhow::ensure!(status.success(), "Editor exited with {status}");
    Ok(())
}

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, ensure};
use arboard::{Clipboard, Error, ImageData};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use tempfile::TempPath;

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PIXELS: usize = 16 * 1024 * 1024;
// Match the maximum file size accepted by Read.
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug)]
pub(in crate::interactive) enum ClipboardPaste {
    Files(Vec<String>),
    Image(TempPath),
    Text(String),
    Empty,
}

#[derive(Default)]
pub(in crate::interactive) struct ClipboardReader {
    images: Vec<TempPath>,
    read: Option<tokio::task::JoinHandle<anyhow::Result<ClipboardPaste>>>,
    deadline: Option<tokio::time::Instant>,
}

impl ClipboardReader {
    pub(in crate::interactive) fn retain_image(
        &mut self,
        image: TempPath,
    ) -> anyhow::Result<String> {
        let path = absolute_path_text(&image)?;
        self.images.push(image);
        Ok(path)
    }

    pub(in crate::interactive) fn start_read(&mut self) -> anyhow::Result<()> {
        ensure!(self.read.is_none(), "clipboard is still busy");
        self.read = Some(tokio::task::spawn_blocking(read_clipboard));
        self.deadline = Some(tokio::time::Instant::now() + READ_TIMEOUT);
        Ok(())
    }

    pub(in crate::interactive) async fn poll(&mut self) -> Option<anyhow::Result<ClipboardPaste>> {
        let read = self.read.as_ref()?;
        if self
            .deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            // Native clipboard calls cannot be cancelled. Discard late results and prevent overlap.
            self.deadline = None;
            return Some(Err(anyhow::anyhow!("clipboard read timed out")));
        }
        if !read.is_finished() {
            return None;
        }
        let result = self.read.take()?.await;
        self.deadline.take().map(|_| {
            result
                .context("clipboard task failed")
                .and_then(|result| result)
        })
    }
}

fn read_clipboard() -> anyhow::Result<ClipboardPaste> {
    let mut clipboard = Clipboard::new()?;
    resolve_paste(
        clipboard.get().file_list(),
        &mut clipboard,
        Clipboard::get_image,
        Clipboard::get_text,
    )
}

fn absolute_path_text(path: impl AsRef<std::path::Path>) -> anyhow::Result<String> {
    let path = std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("clipboard file path is not UTF-8"))?;
    ensure!(
        !path.chars().any(char::is_control),
        "clipboard file path contains a control character"
    );
    Ok(path)
}

// Follow Pi's InteractiveMode.handleClipboardPaste: paths, file-backed image, then text.
fn resolve_paste<'a, Source>(
    files: Result<Vec<PathBuf>, Error>,
    source: &mut Source,
    read_image: impl FnOnce(&mut Source) -> Result<ImageData<'a>, Error>,
    read_text: impl FnOnce(&mut Source) -> Result<String, Error>,
) -> anyhow::Result<ClipboardPaste> {
    match files {
        Ok(files) if !files.is_empty() => {
            return files
                .into_iter()
                .map(absolute_path_text)
                .collect::<anyhow::Result<Vec<_>>>()
                .map(ClipboardPaste::Files);
        }
        Ok(_) | Err(Error::ContentNotAvailable | Error::ClipboardNotSupported) => {}
        Err(error) => return Err(error.into()),
    }
    match read_image(source) {
        Ok(image) => {
            return Ok(ClipboardPaste::Image(write_image(image)?));
        }
        Err(Error::ContentNotAvailable) => {}
        Err(error) => return Err(error.into()),
    }
    match read_text(source) {
        Ok(text) if !text.is_empty() => Ok(ClipboardPaste::Text(text)),
        Ok(_) | Err(Error::ContentNotAvailable) => Ok(ClipboardPaste::Empty),
        Err(error) => Err(error.into()),
    }
}

fn write_image(image: ImageData<'_>) -> anyhow::Result<TempPath> {
    let pixels = image.width.checked_mul(image.height).unwrap_or_default();
    ensure!(
        (1..=MAX_PIXELS).contains(&pixels),
        "clipboard image dimensions exceed the supported limit"
    );
    ensure!(
        image.bytes.len() == pixels * 4,
        "invalid clipboard image data"
    );
    let mut file = tempfile::Builder::new()
        .prefix(&format!("phi-clipboard-{}", uuid::Uuid::new_v4()))
        .rand_bytes(0)
        .suffix(".png")
        .tempfile()
        .context("could not create temporary clipboard image")?;
    PngEncoder::new(file.as_file_mut()).write_image(
        &image.bytes,
        image.width as u32,
        image.height as u32,
        ExtendedColorType::Rgba8,
    )?;
    ensure!(
        file.as_file().metadata()?.len() <= MAX_IMAGE_BYTES,
        "clipboard image exceeds {} MiB",
        MAX_IMAGE_BYTES / (1024 * 1024)
    );
    Ok(file.into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timed_out_read_discards_late_paste() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut clipboard = ClipboardReader {
            read: Some(tokio::spawn(async move {
                receiver.await.unwrap();
                Ok(ClipboardPaste::Text("late paste".into()))
            })),
            deadline: Some(tokio::time::Instant::now() + READ_TIMEOUT),
            ..Default::default()
        };
        assert!(clipboard.poll().await.is_none());
        assert!(clipboard.start_read().is_err());
        clipboard.deadline = Some(tokio::time::Instant::now());
        assert_eq!(
            clipboard.poll().await.unwrap().unwrap_err().to_string(),
            "clipboard read timed out"
        );
        assert!(clipboard.poll().await.is_none());
        assert!(clipboard.start_read().is_err());
        sender.send(()).unwrap();
        while !clipboard.read.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(clipboard.poll().await.is_none());
        assert!(clipboard.read.is_none());
    }

    #[tokio::test]
    async fn completed_clipboard_read_is_delivered_once() {
        let mut clipboard = ClipboardReader {
            read: Some(tokio::spawn(async {
                Ok(ClipboardPaste::Text("paste".into()))
            })),
            deadline: Some(tokio::time::Instant::now() + READ_TIMEOUT),
            ..Default::default()
        };
        while !clipboard.read.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(
            matches!(clipboard.poll().await, Some(Ok(ClipboardPaste::Text(text))) if text == "paste")
        );
        assert!(clipboard.poll().await.is_none());
    }

    #[test]
    fn clipboard_image_path_stays_readable_until_clipboard_drops() {
        let rgba = [255, 20, 40, 255, 0, 40, 100, 127];
        let paste = resolve_paste(
            Err(Error::ClipboardNotSupported),
            &mut (),
            |_| {
                Ok(ImageData {
                    width: 2,
                    height: 1,
                    bytes: rgba.as_slice().into(),
                })
            },
            |_| panic!("an image must not trigger text fallback"),
        )
        .unwrap();
        let ClipboardPaste::Image(file) = paste else {
            panic!("expected a file-backed image");
        };
        let mut clipboard = ClipboardReader::default();
        let path = PathBuf::from(clipboard.retain_image(file).unwrap());
        assert!(path.is_absolute());
        assert_eq!(path.extension().unwrap(), "png");
        let decoded = image::open(&path).unwrap().into_rgba8();
        drop(clipboard);
        assert!(!path.exists());
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.as_raw(), &rgba);
    }

    #[test]
    fn clipboard_file_paths_take_priority_and_reject_control_characters() {
        let path = std::env::temp_dir().join("a file.png");
        let resolve_files = |files| {
            resolve_paste(
                Ok(files),
                &mut (),
                |_| panic!("copied paths must not read the image clipboard"),
                |_| panic!("copied paths must not read the text clipboard"),
            )
        };
        assert!(matches!(
            resolve_files(vec![path.clone()]).unwrap(),
            ClipboardPaste::Files(paths) if paths == [path.to_str().unwrap()]
        ));
        assert!(resolve_files(vec![path.with_file_name("bad\nname")]).is_err());
    }

    #[test]
    fn clipboard_falls_back_to_text_only_without_an_image() {
        let resolve_text = |text| {
            resolve_paste(
                Err(Error::ContentNotAvailable),
                &mut (),
                |_| Err(Error::ContentNotAvailable),
                |_| text,
            )
        };
        let text = "first\r\nsecond\t";
        assert!(matches!(
            resolve_text(Ok(text.into())).unwrap(),
            ClipboardPaste::Text(actual) if actual == text
        ));
        assert!(matches!(
            resolve_text(Err(Error::ContentNotAvailable)).unwrap(),
            ClipboardPaste::Empty
        ));
        assert!(
            resolve_paste(
                Ok(Vec::new()),
                &mut (),
                |_| Err(Error::ClipboardNotSupported),
                |_| panic!("an image clipboard error must not trigger text fallback"),
            )
            .is_err()
        );
    }
}

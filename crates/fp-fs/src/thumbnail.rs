//! Bounded previews for locally available files inside granted folders.

use std::io::{BufReader, Cursor};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use fp_core::{AppError, AppResult};

use crate::{guard::PathGuard, platform};

pub fn image(root: &Path, relative_path: &str) -> AppResult<Option<String>> {
    let Some((path, metadata)) = guarded_file(root, relative_path)? else {
        return Ok(None);
    };
    const MAX_SOURCE_BYTES: u64 = 20 * 1024 * 1024;
    if metadata.len() > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    let file = std::fs::File::open(path).map_err(|e| AppError::from_io(&e))?;
    if file.metadata().map_err(|e| AppError::from_io(&e))?.len() > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    decode_image(BufReader::new(file))
}

fn guarded_file(
    root: &Path,
    relative_path: &str,
) -> AppResult<Option<(std::path::PathBuf, std::fs::Metadata)>> {
    let guard = PathGuard::new(root).map_err(AppError::from)?;
    let joined = guard.join(relative_path).map_err(AppError::from)?;
    if let Some(parent) = joined.parent() {
        guard.check_existing(parent).map_err(AppError::from)?;
    }
    let metadata = std::fs::symlink_metadata(&joined).map_err(|e| AppError::from_io(&e))?;
    if !metadata.is_file() || platform::attributes(&metadata).placeholder {
        return Ok(None);
    }
    let path = guard.resolve(relative_path).map_err(AppError::from)?;
    Ok(Some((path, metadata)))
}

fn decode_image<R: std::io::BufRead + std::io::Seek>(input: R) -> AppResult<Option<String>> {
    let mut reader = image::ImageReader::new(input)
        .with_guessed_format()
        .map_err(|e| AppError::from_io(&e))?;
    if !matches!(
        reader.format(),
        Some(
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::Gif
                | image::ImageFormat::WebP
        )
    ) {
        return Ok(None);
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_000);
    limits.max_image_height = Some(16_000);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| AppError::invalid_input("This image could not be previewed."))?;
    let mut output = Cursor::new(Vec::new());
    image
        .thumbnail(512, 512)
        .write_to(&mut output, image::ImageFormat::Png)
        .map_err(|_| AppError::internal("Could not create an image preview."))?;
    Ok(Some(format!(
        "data:image/png;base64,{}",
        STANDARD.encode(output.into_inner())
    )))
}

/// Use Quick Look only for formats with native visual previews. Other platforms
/// and formats continue to use file-type icons.
pub fn native(root: &Path, relative_path: &str) -> AppResult<Option<String>> {
    let Some((path, metadata)) = guarded_file(root, relative_path)? else {
        return Ok(None);
    };
    #[cfg(target_os = "macos")]
    {
        let extension = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let supported = matches!(
            extension.as_str(),
            "pdf"
                | "doc"
                | "docx"
                | "ppt"
                | "pptx"
                | "xls"
                | "xlsx"
                | "heic"
                | "heif"
                | "tif"
                | "tiff"
                | "mp4"
                | "m4v"
                | "mov"
                | "avi"
                | "mpeg"
                | "mpg"
        );
        if !supported || metadata.len() > 2 * 1024 * 1024 * 1024 {
            return Ok(None);
        }
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let output = tempfile::tempdir().map_err(|e| AppError::from_io(&e))?;
        let mut child = Command::new("/usr/bin/qlmanage")
            .args(["-t", "-s", "512", "-o"])
            .arg(output.path())
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| AppError::from_io(&e))?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = child.try_wait().map_err(|e| AppError::from_io(&e))? {
                if !status.success() {
                    return Err(AppError::internal(
                        "Could not generate a native file preview.",
                    ));
                }
                break;
            }
            if Instant::now() >= deadline {
                child.kill().map_err(|e| AppError::from_io(&e))?;
                child.wait().map_err(|e| AppError::from_io(&e))?;
                return Err(AppError::internal("The native file preview timed out."));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut name = path
            .file_name()
            .ok_or_else(|| AppError::invalid_input("Invalid file name."))?
            .to_os_string();
        name.push(".png");
        let generated = output.path().join(name);
        let file = match std::fs::File::open(generated) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(AppError::from_io(&error)),
        };
        if file.metadata().map_err(|e| AppError::from_io(&e))?.len() > 10 * 1024 * 1024 {
            return Err(AppError::internal("The native file preview was too large."));
        }
        decode_image(BufReader::new(file))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, metadata);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fp_core::ErrorCode;

    #[test]
    fn image_preview_is_bounded_and_handles_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(800, 600, image::Rgb([20, 80, 140]))
            .save(dir.path().join("photo.png"))
            .unwrap();
        let preview = image(dir.path(), "photo.png").unwrap().unwrap();
        let bytes = STANDARD
            .decode(preview.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let thumbnail = image::load_from_memory(&bytes).unwrap();
        assert!(thumbnail.width() <= 512 && thumbnail.height() <= 512);

        std::fs::write(dir.path().join("bad.png"), b"\x89PNG\r\n\x1a\nbroken").unwrap();
        assert_eq!(
            image(dir.path(), "bad.png").unwrap_err().code,
            ErrorCode::InvalidInput
        );
        std::fs::write(dir.path().join("unsupported.png"), b"not an image").unwrap();
        assert!(image(dir.path(), "unsupported.png").unwrap().is_none());
        std::fs::File::create(dir.path().join("large.png"))
            .unwrap()
            .set_len(20 * 1024 * 1024 + 1)
            .unwrap();
        assert!(image(dir.path(), "large.png").unwrap().is_none());
        assert_eq!(
            image(dir.path(), "../photo.png").unwrap_err().code,
            ErrorCode::PathNotAllowed
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_preview_renders_pdf_and_rejects_unsupported_files() {
        let dir = tempfile::tempdir().unwrap();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>",
            "<< /Length 27 >>\nstream\n0 0 1 rg 20 20 150 150 re f\nendstream",
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", index + 1, object));
        }
        let xref = pdf.len();
        pdf.push_str("xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        std::fs::write(dir.path().join("page.pdf"), pdf).unwrap();
        let preview = native(dir.path(), "page.pdf").unwrap().unwrap();
        let bytes = STANDARD
            .decode(preview.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        assert!(image.width() <= 512 && image.height() <= 512);
        assert!(image
            .to_rgb8()
            .pixels()
            .any(|pixel| pixel[2] > 200 && pixel[0] < 80 && pixel[1] < 80));
        std::fs::write(dir.path().join("notes.txt"), "text").unwrap();
        assert!(native(dir.path(), "notes.txt").unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn image_preview_never_follows_symlinks_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(1, 1, image::Rgb([0, 0, 0]))
            .save(outside.path().join("photo.png"))
            .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("photo.png"),
            dir.path().join("link.png"),
        )
        .unwrap();
        assert!(image(dir.path(), "link.png").unwrap().is_none());
        std::os::unix::fs::symlink(outside.path(), dir.path().join("outside")).unwrap();
        assert_eq!(
            image(dir.path(), "outside/photo.png").unwrap_err().code,
            ErrorCode::PathNotAllowed
        );
    }
}

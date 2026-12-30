use maho_ai::types::{ContentBlock, ImageContent};
pub use maho_tools::media_file::mentioned_media;
use std::path::Path;
pub struct ProcessedFiles {
    pub text: String,
    pub images: Vec<ImageContent>,
    pub content: Vec<ContentBlock>,
}
pub async fn process_file_arguments(
    file_args: &[String],
    cwd: &Path,
    auto_resize_images: Option<bool>,
) -> Result<ProcessedFiles, String> {
    let mut text = String::new();
    let mut images = Vec::new();
    let mut content = Vec::new();
    for file in file_args {
        let path = maho_tools::path_utils::resolve_read_path_async(file, cwd)
            .await
            .map_err(|error| error.to_string())?;
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|_| format!("Error: File not found: {}", path.display()))?;
        if metadata.len() == 0 {
            continue;
        }
        let mime = crate::utils::mime::detect_supported_image_mime_type_from_file(&path)
            .await
            .map_err(|error| error.to_string())?;
        let media_type = if mime.is_none() {
            maho_tools::media_file::media_mime_type(&path.to_string_lossy())
        } else {
            None
        };
        // Checked before the read, so an oversized file is refused without loading it.
        if media_type.is_some()
            && (!metadata.is_file()
                || metadata.len() > maho_tools::media_file::MAX_MEDIA_BYTES as u64)
        {
            return Err("Expected a media file up to 100 MiB.".into());
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| format!("Error: Could not read file {}: {error}", path.display()))?;
        if let Some(media_type) = media_type {
            content
                .push(maho_tools::media_file::media_part(media_type, &bytes)?.into_content_block());
            text.push_str(&format!("<file name=\"{}\"></file>\n", path.display()));
        } else if let Some(mime) = mime {
            match crate::utils::image_process::process_image(
                &bytes,
                mime,
                crate::utils::image_process::ProcessImageOptions {
                    auto_resize_images,
                    ..Default::default()
                },
            )
            .await
            {
                Ok(processed) => {
                    images.push(ImageContent {
                        data: processed.data,
                        mime_type: processed.mime_type,
                    });
                    text.push_str(&format!(
                        "<file name=\"{}\">{}</file>\n",
                        path.display(),
                        processed.hints.join("\n")
                    ));
                }
                Err(message) => text.push_str(&format!(
                    "<file name=\"{}\">{message}</file>\n",
                    path.display()
                )),
            }
        } else {
            // 공백만 있는 파일은 비어 있는 것과 같으므로 확장 텍스트에 넣지 않는다(#3521).
            let content =
                crate::utils::piped_stdin::decode_input(&bytes, &path.display().to_string());
            if let Some(warning) = content.warning {
                maho_core::output_guard::maho_write_stderr(&warning);
            }
            if !content.text.trim().is_empty() {
                text.push_str(&format!(
                    "<file name=\"{}\">\n{}\n</file>\n",
                    path.display(),
                    content.text
                ));
            }
        }
    }
    Ok(ProcessedFiles {
        text,
        images,
        content,
    })
}

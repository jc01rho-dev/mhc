pub use maho_tools::read::detect_supported_image_mime_type;

pub async fn detect_supported_image_mime_type_from_file(
    path: &std::path::Path,
) -> Result<Option<&'static str>, maho_machine_ops::MachineOpError> {
    use tokio::io::AsyncReadExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut file = maho_machine_ops::open_answered(path, &options, None).await?;
    let mut buffer = [0; 4100];
    let count = file.read(&mut buffer).await?;
    Ok(detect_supported_image_mime_type(&buffer[..count]))
}

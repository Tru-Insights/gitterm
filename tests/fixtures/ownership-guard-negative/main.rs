fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = libc::kqueue;
    let _ = libc::kevent;
    let path = std::path::Path::new("guard-negative-fixture");
    let _ = std::process::Command::new("planted");
    let _ = tokio::fs::write(path, b"");
    let _ = tempfile::NamedTempFile::new()?.persist(path);
    let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    let _ = gitterm_core::dictation::Transcriber::load(path);
    let _ = async_process::Command::new("planted");
    let _ = async_fs::write(path, b"");
    let _ = open::that(path);
    let _ = std::fs::DirBuilder::new().create(path);
    Ok(())
}

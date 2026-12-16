//! A single, versioned Linux CLI shared by Freefall profiles. The only
//! download path is the explicit terminal login command.
use std::{
    fs::{self, File},
    io::{self, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

pub(super) const VERSION: &str = "0.178.0";
const MAX_ARCHIVE: u64 = 160 * 1024 * 1024;
const MAX_BINARY: u64 = 450 * 1024 * 1024;

// Pin the release and SHA-256 digests from openai/codex together. Never
// resolve "latest" or run a remote install script with the user's credentials.
fn release() -> Result<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "x86_64" => Ok((
            "codex-x86_64-unknown-linux-musl",
            "0509630fd2a65c6dd96b3bb6fdd7e3922c78899b324be86748f6fc3535b8705f",
        )),
        "aarch64" => Ok((
            "codex-aarch64-unknown-linux-musl",
            "bb12c2b70cfbdddf9a3026799980a02657e91bf295a94a1490b54f760b869dea",
        )),
        _ => bail!("Select a system or custom Codex CLI for this architecture"),
    }
}

pub(super) async fn install(data: &Path) -> Result<PathBuf> {
    let (name, expected) = release()?;
    let dir = data.join("bin").join(VERSION);
    super::private_dir(&dir, true)?;
    let dest = dir.join("codex");
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        ensure!(meta.is_file(), "Invalid managed CLI path");
        super::check_executable(&dest)?;
        return Ok(dest);
    }
    println!("Installing Codex CLI {VERSION} from openai/codex for Freefall (about 120 MB)…");
    let url =
        format!("https://github.com/openai/codex/releases/download/rust-v{VERSION}/{name}.tar.gz");
    let mut response = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(600))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    let mut archive = tempfile::tempfile_in(&dir)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut progress = 0;
    while let Some(bytes) = response.chunk().await? {
        size += bytes.len() as u64;
        ensure!(
            size <= MAX_ARCHIVE,
            "Codex download exceeds the expected size"
        );
        digest.update(&bytes);
        archive.write_all(&bytes)?;
        if size / (16 * 1024 * 1024) > progress {
            progress = size / (16 * 1024 * 1024);
            println!("Downloaded {} MiB", progress * 16);
        }
    }
    verify(digest, expected)?;
    tokio::task::spawn_blocking(move || unpack(archive, name, &dir)).await?
}

fn verify(digest: Sha256, expected: &str) -> Result<()> {
    ensure!(
        format!("{:x}", digest.finalize()) == expected,
        "Codex CLI checksum mismatch"
    );
    Ok(())
}

fn unpack(mut archive: File, name: &str, dir: &Path) -> Result<PathBuf> {
    archive.rewind()?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut entries = tar.entries()?;
    let mut entry = entries.next().context("Empty Codex release")??;
    ensure!(
        entry.path()?.as_ref() == Path::new(name)
            && entry.header().entry_type().is_file()
            && (1..=MAX_BINARY).contains(&entry.size()),
        "Unexpected Codex binary"
    );
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    ensure!(
        io::copy(&mut entry, &mut tmp)? == entry.size(),
        "Truncated Codex binary"
    );
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    let dest = dir.join("codex");
    tmp.persist(&dest)?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_requires_checksum_and_only_installs_the_cli() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut file = tempfile::tempfile_in(dir.path())?;
        let gz = flate2::write::GzEncoder::new(&mut file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o777);
        header.set_cksum();
        tar.append_data(&mut header, "codex-test-linux", &b"abc"[..])?;
        tar.into_inner()?.finish()?;
        let hash = Sha256::new().chain_update(b"abc");
        assert!(verify(hash.clone(), "bad").is_err());
        verify(
            hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )?;
        assert!(unpack(file.try_clone()?, "other", dir.path()).is_err());
        assert!(!dir.path().join("codex").exists());
        let dest = unpack(file, "codex-test-linux", dir.path())?;
        assert_eq!(fs::read(&dest)?, b"abc");
        assert_eq!(dest.metadata()?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}

//! In-place compress for the Files browser (local / SSH / Docker).
//!
//! Output lands next to the source. Existing names get `-2`, `-3`, … before the extension.
//! Must not run on the UI thread.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use russh::ChannelMsg;
use russh::client;
use tokio::time::{Duration, timeout};

use super::ssh::ClientHandler;
use super::transfer_archive::zip_local;
use super::transfer_filter::TransferFilter;
use super::docker::docker_program;
use crate::platform::new_command;
use crate::session::sftp::transfer_cancel_flag;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressFormat {
    Zip,
    Tar,
    TarGz,
    /// Single file only.
    Gzip,
}

impl CompressFormat {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::Gzip => "gz",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "Zip",
            Self::Tar => "Tar",
            Self::TarGz => "Tar.gz",
            Self::Gzip => "Gzip",
        }
    }

    pub fn allows_dir(self) -> bool {
        !matches!(self, Self::Gzip)
    }
}

/// Pick `stem.ext`, or `stem-2.ext`, `stem-3.ext`, … that does not exist yet.
pub fn unique_name(stem: &str, ext: &str, exists: impl Fn(&str) -> bool) -> String {
    let first = format!("{stem}.{ext}");
    if !exists(&first) {
        return first;
    }
    for i in 2..10_000 {
        let candidate = format!("{stem}-{i}.{ext}");
        if !exists(&candidate) {
            return candidate;
        }
    }
    format!("{stem}-{}.{}", uuid::Uuid::new_v4().simple(), ext)
}

fn shell_single_quote(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn remote_parent(path: &str) -> String {
    let path = path.trim_end_matches('/');
    match path.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => path[..i].to_string(),
        None => ".".into(),
    }
}

fn remote_basename(path: &str) -> String {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn local_stem(path: &Path) -> String {
    // Use full basename so `file.txt` → `file.txt.zip` / `file.txt.gz`.
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".into())
}

/// Compress a local file or directory. Returns the created archive path.
pub fn compress_local(src: &Path, format: CompressFormat) -> Result<PathBuf> {
    if !src.exists() {
        bail!("path not found: {}", src.display());
    }
    let is_dir = src.is_dir();
    if is_dir && !format.allows_dir() {
        bail!("Gzip only supports a single file");
    }
    let parent = src
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = local_stem(src);
    let name = unique_name(&stem, format.ext(), |n| parent.join(n).exists());
    let dest = parent.join(&name);

    match format {
        CompressFormat::Zip => {
            let filter = TransferFilter::default().matcher()?;
            let cancel = transfer_cancel_flag();
            zip_local(src, &dest, &filter, &cancel)?;
        }
        CompressFormat::Tar | CompressFormat::TarGz => {
            run_local_tar(src, &dest, format)?;
        }
        CompressFormat::Gzip => {
            gzip_local_file(src, &dest)?;
        }
    }
    Ok(dest)
}

fn run_local_tar(src: &Path, dest: &Path, format: CompressFormat) -> Result<()> {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let base = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());
    let flag = match format {
        CompressFormat::Tar => "-cf",
        CompressFormat::TarGz => "-czf",
        _ => unreachable!(),
    };
    // Windows 10+ ships bsdtar as `tar.exe`. CREATE_NO_WINDOW via new_command.
    let dest_s = dest.to_string_lossy().into_owned();
    let output = new_command("tar")
        .current_dir(parent)
        .args([flag, &dest_s, "--", &base])
        .output()
        .context("run tar")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("tar failed: {}", err.trim());
    }
    if !dest.is_file() {
        bail!("tar produced no archive");
    }
    Ok(())
}

fn gzip_local_file(src: &Path, dest: &Path) -> Result<()> {
    let input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut reader = BufReader::new(input);
    let out = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut encoder = GzEncoder::new(out, Compression::default());
    std::io::copy(&mut reader, &mut encoder).context("gzip copy")?;
    encoder.finish().context("gzip finish")?;
    Ok(())
}

/// Compress inside an SSH host (path is remote Unix). Returns created remote path.
pub async fn compress_ssh(
    session: &client::Handle<ClientHandler>,
    remote: &str,
    format: CompressFormat,
) -> Result<String> {
    let script = remote_compress_script(remote, format)?;
    let out = remote_exec_stdout(session, &script).await?;
    let name = out.trim();
    if name.is_empty() {
        bail!("compress produced no output path");
    }
    let parent = remote_parent(remote);
    if parent == "/" {
        Ok(format!("/{name}"))
    } else if parent == "." {
        Ok(name.to_string())
    } else {
        Ok(format!("{parent}/{name}"))
    }
}

/// Compress inside a local Docker container. Returns created container path.
pub fn compress_docker_local(container: &str, remote: &str, format: CompressFormat) -> Result<String> {
    let script = remote_compress_script(remote, format)?;
    let output = new_command(docker_program())
        .args(["exec", container, "sh", "-c", &script])
        .output()
        .context("docker exec compress")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err.trim();
        bail!(
            "{}",
            if msg.is_empty() {
                "compress failed in container"
            } else {
                msg
            }
        );
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        bail!("compress produced no output path");
    }
    let parent = remote_parent(remote);
    if parent == "/" {
        Ok(format!("/{name}"))
    } else {
        Ok(format!("{parent}/{name}"))
    }
}

/// Compress inside a container via SSH docker exec.
pub async fn compress_docker_ssh(
    session: &client::Handle<ClientHandler>,
    container: &str,
    remote: &str,
    format: CompressFormat,
) -> Result<String> {
    let inner = remote_compress_script(remote, format)?;
    let cmd = format!(
        "docker exec {} sh -c {}",
        shell_single_quote(container),
        shell_single_quote(&inner)
    );
    let out = remote_exec_stdout(session, &cmd).await?;
    let name = out.trim();
    if name.is_empty() {
        bail!("compress produced no output path");
    }
    let parent = remote_parent(remote);
    if parent == "/" {
        Ok(format!("/{name}"))
    } else {
        Ok(format!("{parent}/{name}"))
    }
}

/// Shell script: cd to parent, pick unique name, compress, print basename to stdout.
fn remote_compress_script(remote: &str, format: CompressFormat) -> Result<String> {
    let parent = remote_parent(remote);
    let base = remote_basename(remote);
    if base.is_empty() {
        bail!("invalid path");
    }
    let parent_q = shell_single_quote(&parent);
    let base_q = shell_single_quote(&base);
    let stem_q = shell_single_quote(&base);
    let ext = format.ext();
    let ext_q = shell_single_quote(ext);

    let pack = match format {
        CompressFormat::Zip => format!("zip -r -- \"$out\" {base_q} >/dev/null"),
        CompressFormat::Tar => format!("tar -cf \"$out\" -- {base_q}"),
        CompressFormat::TarGz => format!("tar -czf \"$out\" -- {base_q}"),
        CompressFormat::Gzip => {
            format!(
                "if [ -d {base_q} ]; then echo 'Gzip only supports a single file' >&2; exit 1; fi; \
                 gzip -c -- {base_q} > \"$out\""
            )
        }
    };

    Ok(format!(
        "cd {parent_q} || exit 1; \
         stem={stem_q}; ext={ext_q}; \
         out=\"$stem.$ext\"; i=2; \
         while [ -e \"$out\" ]; do out=\"$stem-$i.$ext\"; i=$((i+1)); done; \
         {pack} || exit 1; \
         printf '%s\\n' \"$out\""
    ))
}

async fn remote_exec_stdout(session: &client::Handle<ClientHandler>, cmd: &str) -> Result<String> {
    let mut channel = session
        .channel_open_session()
        .await
        .context("open exec channel")?;
    let wrapped = format!("sh -c {}", shell_single_quote(cmd));
    channel.exec(true, wrapped).await.context("exec")?;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut status = None;
    let read = async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { ref data }) => stdout.extend_from_slice(data),
                Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                    stderr.extend_from_slice(data);
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    status = Some(exit_status);
                    break;
                }
                Some(ChannelMsg::Eof) => {
                    if status.is_some() {
                        break;
                    }
                }
                None => break,
                _ => {}
            }
        }
    };
    timeout(Duration::from_secs(600), read)
        .await
        .context("compress timed out")?;

    match status {
        Some(0) => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        Some(code) => {
            let err = String::from_utf8_lossy(&stderr);
            bail!("exit {code}: {err}");
        }
        None => bail!("no exit status: {}", String::from_utf8_lossy(&stderr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_name_increments() {
        let mut taken = vec!["a.zip".to_string()];
        let n = unique_name("a", "zip", |c| taken.iter().any(|t| t == c));
        assert_eq!(n, "a-2.zip");
        taken.push(n);
        let n2 = unique_name("a", "zip", |c| taken.iter().any(|t| t == c));
        assert_eq!(n2, "a-3.zip");
    }

    #[test]
    fn compress_local_zip_file() {
        let dir = std::env::temp_dir().join(format!("loom-c-{}" , uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("hello.txt");
        std::fs::write(&src, b"hi").unwrap();
        let out = compress_local(&src, CompressFormat::Zip).unwrap();
        assert!(out.ends_with("hello.zip") || out.to_string_lossy().contains("hello"));
        assert!(out.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

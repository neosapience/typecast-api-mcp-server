use std::{
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose};
use reqwest::{Response, Url, multipart::Part};
use serde_json::{Value, json};
use tokio::{
    fs::{self, File},
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufWriter},
    process::Command,
    task,
};
use tokio_util::io::StreamReader;

use crate::service::Arguments;

const MAX_CLONE_BYTES: usize = 25 * 1024 * 1024;
// Base64's largest supported upload with room for JSON-RPC metadata.
pub const MAX_MCP_BODY_BYTES: usize = MAX_CLONE_BYTES.div_ceil(3) * 4 + 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFormat {
    Wav,
    Mp3,
}

impl AudioFormat {
    pub fn from_name(name: &str) -> Result<Self> {
        match name {
            "wav" => Ok(Self::Wav),
            "mp3" => Ok(Self::Mp3),
            _ => bail!("audio_format must be wav or mp3"),
        }
    }

    fn from_path(path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        Self::from_name(&ext.to_ascii_lowercase())
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Wav => "audio/wav",
            Self::Mp3 => "audio/mpeg",
        }
    }
}

pub struct AudioStore {
    remote: bool,
    directory: PathBuf,
    ttl: Duration,
    public_url: Url,
    last_cleanup: Mutex<Option<Instant>>,
}

impl AudioStore {
    pub fn new(remote: bool, directory: PathBuf, ttl: Duration, public_url: Url) -> Self {
        Self {
            remote,
            directory,
            ttl,
            public_url,
            last_cleanup: Mutex::new(None),
        }
    }

    pub fn public_url(&self) -> &Url {
        &self.public_url
    }

    pub async fn save_response(&self, response: Response, file: &AudioFile<'_>) -> Result<PathBuf> {
        use futures::TryStreamExt;
        let stream = response
            .bytes_stream()
            .map_err(|e| io::Error::other(e.without_url()));
        self.save(StreamReader::new(stream), file).await
    }

    pub async fn save(
        &self,
        mut source: impl AsyncRead + Unpin,
        file: &AudioFile<'_>,
    ) -> Result<PathBuf> {
        let mut directory = fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        if self.remote {
            directory.mode(0o700);
        }
        directory
            .create(&self.directory)
            .await
            .context("Create audio output directory")?;
        if self.remote && self.cleanup_due() {
            self.cleanup().await;
        }
        let directory = self.directory.clone();
        let temp = task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(".typecast-")
                .tempfile_in(directory)
        })
        .await??;
        let (temp_file, temp_path) = temp.into_parts();
        let mut writer = BufWriter::new(File::from_std(temp_file));
        tokio::io::copy(&mut source, &mut writer)
            .await
            .context("Write audio file")?;
        writer.flush().await.context("Flush audio file")?;
        drop(writer);

        let remote = self.remote;
        let suffix = file.format.suffix();
        let local_name = (!remote).then(|| file.local_name());
        let directory = self.directory.clone();
        task::spawn_blocking(move || {
            let mut temp_path = temp_path;
            for attempt in 0..4 {
                let name = match (&local_name, attempt) {
                    (None, _) => {
                        let name = format!("{}.{suffix}", random_token()?);
                        if remote_file_format(&name).is_none() {
                            continue;
                        }
                        name
                    }
                    (Some(local_name), 0) => local_name.clone(),
                    (Some(local_name), _) => {
                        let (stem, _) = local_name.rsplit_once('.').expect("audio file extension");
                        format!("{stem}_{}.{suffix}", random_token()?)
                    }
                };
                let path = directory.join(name);
                match temp_path.persist_noclobber(&path) {
                    Ok(()) => return Ok(path),
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        temp_path = error.path;
                    }
                    Err(error) => return Err(anyhow!(error)),
                }
            }
            bail!("Could not create a unique audio file")
        })
        .await?
    }

    pub fn fields(&self, path: &Path) -> Value {
        if self.remote {
            let name = path.file_name().expect("audio file name").to_string_lossy();
            json!({
                "audio_url": format!("{}/{}", self.public_url.as_str().trim_end_matches('/'), name),
                "expires_in_seconds": self.ttl.as_secs(),
            })
        } else {
            json!({"audio_path": path})
        }
    }

    pub fn result(&self, path: &Path) -> Value {
        if self.remote {
            self.fields(path)
        } else {
            json!(path)
        }
    }

    pub async fn find_download(&self, name: &str) -> Option<(PathBuf, AudioFormat)> {
        let format = remote_file_format(name)?;
        let path = self.directory.join(name);
        let metadata = fs::symlink_metadata(&path).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        if metadata.modified().ok()?.elapsed().unwrap_or_default() > self.ttl {
            let _ = fs::remove_file(&path).await;
            return None;
        }
        Some((path, format))
    }

    fn cleanup_due(&self) -> bool {
        let interval = self.ttl.min(Duration::from_secs(60));
        let mut last = self.last_cleanup.lock().expect("audio cleanup schedule");
        if last.is_some_and(|last| last.elapsed() < interval) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    async fn cleanup(&self) {
        let Ok(mut files) = fs::read_dir(&self.directory).await else {
            return;
        };
        while let Ok(Some(file)) = files.next_entry().await {
            if let Some(name) = file.file_name().to_str() {
                self.find_download(name).await;
            }
        }
    }
}

fn random_token() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("Generate private audio file name: {e}"))?;
    Ok(general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn remote_file_format(name: &str) -> Option<AudioFormat> {
    let (stem, extension) = name.rsplit_once('.')?;
    if !(32..=64).contains(&stem.len())
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    // A local synthesis filename can share this directory. Keep it private.
    let stem = stem.as_bytes();
    if stem[8] == b'-'
        && stem[15] == b'_'
        && stem[..8].iter().all(u8::is_ascii_digit)
        && stem[9..15].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    AudioFormat::from_name(extension).ok()
}

pub struct AudioFile<'a> {
    pub text: &'a str,
    pub voice: &'a str,
    pub variant: &'a str,
    pub format: AudioFormat,
}

impl AudioFile<'_> {
    fn local_name(&self) -> String {
        let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        // Leave space for the collision suffix on filesystems with 255-byte names.
        let mut voice_bytes = 0;
        let voice = sanitized_chars(self.voice.chars())
            .take_while(|c| {
                voice_bytes += c.len_utf8();
                voice_bytes <= 144
            })
            .collect::<String>();
        let text = sanitized_chars(self.text.chars().take(10).filter(|c| !c.is_whitespace()))
            .collect::<String>();
        format!(
            "{timestamp}_{voice}_{text}{}.{}",
            self.variant,
            self.format.suffix()
        )
    }
}

fn sanitized_chars(chars: impl Iterator<Item = char>) -> impl Iterator<Item = char> {
    chars.map(|c| {
        if c <= '\u{1f}' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            '_'
        } else {
            c
        }
    })
}

pub fn home_dir() -> Option<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

pub async fn clone_audio(args: &Arguments, remote: bool) -> Result<(Part, usize)> {
    if let Some(encoded) = args
        .optional_text("audio_base64")
        .filter(|value| !value.is_empty())
    {
        ensure!(
            encoded.len() <= MAX_CLONE_BYTES.div_ceil(3) * 4,
            "Audio file exceeds the 25 MB quick cloning limit."
        );
        // Padded standard base64 is required for clone uploads.
        let bytes = general_purpose::STANDARD
            .decode(encoded)
            .context("audio_base64 must contain valid base64 data")?;
        ensure!(
            bytes.len() <= MAX_CLONE_BYTES,
            "Audio file exceeds the 25 MB quick cloning limit."
        );
        let name = args
            .text("audio_filename")
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        let format = AudioFormat::from_path(Path::new(name))
            .context("audio_filename must end in .wav or .mp3")?;
        return upload_part(name, bytes, format);
    }

    let name = args
        .optional_text("audio_file_path")
        .filter(|value| !value.is_empty())
        .context("Provide audio_file_path locally or audio_base64 when using the remote server.")?;
    ensure!(
        !remote,
        "audio_file_path is not supported remotely; send audio_base64 and audio_filename."
    );
    let path = match name
        .strip_prefix("~/")
        .and_then(|rest| home_dir().map(|home| home.join(rest)))
    {
        Some(path) => path,
        None => PathBuf::from(name),
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A local path can change between inspection and open. Never block on a FIFO.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options
        .open(&path)
        .await
        .with_context(|| format!("Audio file does not exist: {name}"))?;
    let metadata = file.metadata().await?;
    ensure!(metadata.is_file(), "Audio file does not exist: {name}");
    ensure!(
        metadata.len() <= MAX_CLONE_BYTES as u64,
        "Audio file exceeds the 25 MB quick cloning limit; got {} bytes.",
        metadata.len()
    );
    let format =
        AudioFormat::from_path(&path).context("Quick cloning accepts WAV or MP3 audio only.")?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_CLONE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() <= MAX_CLONE_BYTES,
        "Audio file exceeds the 25 MB quick cloning limit."
    );
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("voice");
    upload_part(filename, bytes, format)
}

fn upload_part(name: &str, bytes: Vec<u8>, format: AudioFormat) -> Result<(Part, usize)> {
    let size = bytes.len();
    let part = Part::bytes(bytes)
        .file_name(name.to_owned())
        .mime_str(format.content_type())?;
    Ok((part, size))
}

pub async fn play_audio(file_path: &str) -> Value {
    match play(file_path).await {
        Ok(()) => json!(format!("Successfully played audio file: {file_path}")),
        Err(error) => json!(format!("Failed to play audio file: {error:#}")),
    }
}

async fn play(file_path: &str) -> Result<()> {
    let path = fs::canonicalize(file_path).await?;
    ensure!(
        fs::metadata(&path).await?.is_file(),
        "Audio file is not a regular file"
    );
    let mut command = if cfg!(target_os = "macos") {
        Command::new("/usr/bin/afplay")
    } else {
        let mut player = Command::new("ffplay");
        player.args([
            "-nodisp",
            "-autoexit",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ]);
        player
    };
    let output = command
        .arg(path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("Start audio player")?;
    ensure!(
        output.status.success(),
        "Audio player exited with {}",
        output.status
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[tokio::test]
    async fn audio_writes_publish_only_complete_distinct_files() {
        let directory = tempfile::tempdir().unwrap();
        let store = AudioStore::new(
            false,
            directory.path().into(),
            Duration::from_secs(60),
            Url::parse("http://127.0.0.1/files").unwrap(),
        );
        let file = AudioFile {
            text: "test <speech>",
            voice: "../tc_fixture/",
            variant: "_stream",
            format: AudioFormat::Wav,
        };
        let (a, b) = tokio::join!(
            store.save(&b"123"[..], &file),
            store.save(&b"456"[..], &file)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(directory.path()));
        assert_eq!(b.parent(), Some(directory.path()));
        assert_eq!(fs::read(a).await.unwrap(), b"123");
        assert_eq!(fs::read(b).await.unwrap(), b"456");

        let broken = futures::stream::iter([
            Ok(axum::body::Bytes::from_static(b"partial")),
            Err(io::Error::other("interrupted transfer")),
        ]);
        assert!(store.save(StreamReader::new(broken), &file).await.is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn remote_downloads_expire_without_deleting_unrelated_files() {
        let directory = tempfile::tempdir().unwrap();
        let store = AudioStore::new(
            true,
            directory.path().into(),
            Duration::from_secs(60),
            Url::parse("http://127.0.0.1/files").unwrap(),
        );
        let file = AudioFile {
            text: "fixture",
            voice: "id",
            variant: "",
            format: AudioFormat::Mp3,
        };
        let path = store.save(&b"audio"[..], &file).await.unwrap();
        let name = path.file_name().and_then(|name| name.to_str()).unwrap();
        assert_eq!(name.split_once('.').unwrap().0.len(), 43);
        assert_eq!(
            store.find_download(name).await,
            Some((path.clone(), AudioFormat::Mp3))
        );
        let expired = SystemTime::now() - Duration::from_secs(120);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(expired)
            .unwrap();
        let local_name = "20261219-010203_tc_fixture_a_local_synthesis.mp3";
        let unrelated = directory.path().join(local_name);
        let file = std::fs::File::create(&unrelated).unwrap();
        file.set_modified(expired).unwrap();
        store.cleanup().await;
        assert!(store.find_download(name).await.is_none());
        assert!(!path.exists());
        assert!(unrelated.exists());
        assert!(store.find_download(local_name).await.is_none());
    }
}

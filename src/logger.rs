//! Small session log stored beside settings, with ten rotating archives.

use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime};

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
const MAX_ARCHIVED_LOGS: usize = 10;
const ARCHIVE_TIMESTAMP_FORMAT: &str = "%Y-%m-%d_%H-%M-%S";

/// Attach a short-lived CLI client to the existing log without rotating or
/// truncating the running application's session.
pub fn attach(settings_path: &Path) -> Result<()> {
    let path = settings_path.with_file_name("log.txt");
    if let Some(directory) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(directory)?;
    }
    let _ = LOG_PATH.set(path);
    Ok(())
}

/// Archives the preceding `log.txt`, creates a clean one, and starts a new session.
pub fn initialize(settings_path: &Path) -> Result<PathBuf> {
    let path = settings_path.with_file_name("log.txt");
    // Logging starts before Settings::load_or_create on a fresh install.
    // Rotation enumerates the directory, so it must already exist here.
    if let Some(directory) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(directory)
            .with_context(|| format!("create log directory {}", directory.display()))?;
    }
    rotate_log(&path)?;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let _ = LOG_PATH.set(path.clone());
    info("Candle Tray started");
    info(format!("Log file: {}", path.display()));
    install_panic_hook();
    Ok(path)
}

/// Writes panics to the log before the default hook runs: the app has no
/// console, so a crash would otherwise leave no trace.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        error(format!(
            "panic: {panic}
{}",
            std::backtrace::Backtrace::force_capture()
        ));
        default(panic);
    }));
}

fn rotate_log(path: &Path) -> Result<()> {
    if path.exists() {
        let archive = next_archive_path(path, Local::now())?;
        fs::rename(path, &archive)
            .with_context(|| format!("archive {} as {}", path.display(), archive.display()))?;
    }
    prune_archived_logs(path)?;
    Ok(())
}

fn next_archive_path(path: &Path, now: DateTime<Local>) -> Result<PathBuf> {
    let directory = path.parent().context("log path has no parent")?;
    let timestamp = now.format(ARCHIVE_TIMESTAMP_FORMAT);
    let mut suffix = 0usize;
    loop {
        let name = if suffix == 0 {
            format!("{timestamp}-log.txt")
        } else {
            format!("{timestamp}-{suffix}-log.txt")
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return Ok(candidate);
        }
        suffix += 1;
    }
}

fn prune_archived_logs(path: &Path) -> Result<()> {
    let directory = path.parent().context("log path has no parent")?;
    let mut archives = fs::read_dir(directory)
        .with_context(|| format!("list {}", directory.display()))?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let key = archive_key(entry.file_name().to_str()?)?;
            Some((key, entry))
        })
        .collect::<Vec<_>>();
    archives.sort_by_key(|(key, _)| *key);
    let excess = archives.len().saturating_sub(MAX_ARCHIVED_LOGS);
    for (_, archive) in archives.into_iter().take(excess) {
        fs::remove_file(archive.path())
            .with_context(|| format!("remove old log archive {}", archive.path().display()))?;
    }
    Ok(())
}

fn archive_key(name: &str) -> Option<(NaiveDateTime, usize)> {
    let stem = name.strip_suffix("-log.txt")?;
    let (stamp, suffix) = stem.split_at_checked(19)?;
    let date = NaiveDateTime::parse_from_str(stamp, ARCHIVE_TIMESTAMP_FORMAT).ok()?;
    if date.format(ARCHIVE_TIMESTAMP_FORMAT).to_string() != stamp {
        return None;
    }
    let counter = if suffix.is_empty() {
        0
    } else {
        let suffix = suffix.strip_prefix('-')?;
        if suffix.is_empty()
            || suffix.starts_with('0')
            || !suffix.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        suffix.parse().ok()?
    };
    Some((date, counter))
}

pub fn path() -> Option<&'static Path> {
    LOG_PATH.get().map(PathBuf::as_path)
}

/// Appends one timestamped event. Logging must never disrupt monitor polling.
pub fn error(message: impl AsRef<str>) {
    eprintln!("{}", message.as_ref());
    info(format!("ERROR: {}", message.as_ref()));
}

pub fn info(message: impl AsRef<str>) {
    let Some(path) = path() else {
        return;
    };
    let line = format!(
        "[{}] {}\n",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        message.as_ref()
    );
    if let Err(error) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
    {
        eprintln!("failed to write {}: {error}", path.display());
    }
}

/// Bytes read from the end of the log for the live tail; a long session
/// can grow to megabytes, and the Settings page polls twice a second.
const TAIL_BYTES: u64 = 256 * 1024;

/// Reads only the requested tail, keeping the UI responsive even after a long run.
pub fn tail_lines(max_lines: usize) -> Result<String> {
    let Some(path) = path() else {
        return Ok("Log is not initialized yet.".into());
    };
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    if max_lines == 0 {
        return Ok(String::new());
    }
    let length = file
        .metadata()
        .with_context(|| format!("read {}", path.display()))?
        .len();
    let skip = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(skip))
        .with_context(|| format!("read {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    // A read that starts mid-file begins inside a line.
    if skip > 0 {
        lines.next();
    }
    let mut tail = VecDeque::with_capacity(max_lines);
    for line in lines {
        if tail.len() == max_lines {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    Ok(tail.into_iter().collect::<Vec<_>>().join("\n"))
}

/// Size of the current log, used to skip re-reading an unchanged file.
pub fn len() -> Option<u64> {
    fs::metadata(path()?).ok().map(|metadata| metadata.len())
}

/// Opens `log.txt` in the default text editor.
pub fn open() {
    if let Some(path) = path() {
        crate::updater::open_url(&path.to_string_lossy());
    }
}

/// Opens the folder with the current and archived logs.
pub fn open_folder() {
    if let Some(directory) = path().and_then(Path::parent) {
        crate::updater::open_url(&directory.to_string_lossy());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_install_creates_log_directory_before_settings_exist() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory
            .path()
            .join("nested")
            .join("config")
            .join("settings.toml");
        assert!(!settings.parent().unwrap().exists());

        let log = initialize(&settings).unwrap();

        assert!(log.is_file());
        assert!(!settings.exists());
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .contains("Candle Tray started")
        );
        // A subsequent launch still archives its predecessor and preserves settings.
        fs::write(&settings, "version = 36\n").unwrap();
        initialize(&settings).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), "version = 36\n");
        let archives = fs::read_dir(log.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| archive_key(&entry.file_name().to_string_lossy()).is_some())
            .count();
        assert_eq!(archives, 1);
    }

    #[test]
    fn startup_reports_an_unusable_log_directory() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("config");
        fs::write(&blocked, "existing file").unwrap();
        assert!(initialize(&blocked.join("settings.toml")).is_err());
        assert_eq!(fs::read_to_string(blocked).unwrap(), "existing file");
    }

    #[test]
    fn startup_archives_the_previous_log_and_keeps_ten_archives() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("log.txt");
        fs::write(&log, "previous session").unwrap();
        for second in 0..10 {
            fs::write(
                directory
                    .path()
                    .join(format!("2026-07-28_23-00-{second:02}-log.txt")),
                "old",
            )
            .unwrap();
        }
        let unrelated = directory.path().join("0000-user-diagnostics-log.txt");
        fs::write(&unrelated, "keep me").unwrap();

        rotate_log(&log).unwrap();

        assert!(!log.exists());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep me");
        let archives = fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| archive_key(&entry.file_name().to_string_lossy()).is_some())
            .count();
        assert_eq!(archives, MAX_ARCHIVED_LOGS);
    }
}

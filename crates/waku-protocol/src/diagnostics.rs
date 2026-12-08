//! Always-on diagnostics written beside the app executable.
//!
//! Waku has no logging framework, so diagnostics are `eprintln!` — and a
//! release build discards them. `waku.exe` is compiled for the Windows GUI
//! subsystem, so it has no console, and `waku-daemon` inherits that dead stderr
//! handle through `Stdio::inherit`. A disconnect therefore left no evidence
//! anywhere, which is why a dropped connection could only be guessed at.
//!
//! Every line is mirrored into `waku.log` next to the app executable, which is
//! where a packaged build keeps everything else. The daemon finds the app
//! through [`APP_EXECUTABLE_ENV`], which the supervisor sets; the app uses its
//! own image path.
//!
//! The location degrades rather than failing: a macOS `.app` bundle is skipped
//! because writing inside it breaks the signature seal, an unwritable directory
//! falls back to the per-user data directory, and finally to the temp
//! directory. `WAKU_LOG_FILE` overrides all of it.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;

use crate::APP_EXECUTABLE_ENV;

const LOG_FILE_NAME: &str = "waku.log";
/// Cap the file so a long-running session cannot fill the disk. Past this the
/// file is restarted with a marker.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
/// How much of a message's JSON is read to learn its name. A wire type tag is
/// `{"type":"` plus a variant name, which has never come near this.
const MESSAGE_NAME_PREFIX_BYTES: usize = 96;

static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());

/// Record a diagnostic line. Mirrors to stderr, which debug builds and the dev
/// watcher already rely on, and appends to the log file.
pub fn log(message: impl AsRef<str>) {
    let message = message.as_ref();
    eprintln!("{message}");
    let Some(path) = log_path() else {
        return;
    };
    // A poisoned lock only means another thread panicked mid-write; the log is
    // diagnostic, so proceed rather than propagate that.
    let _guard = LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let _ = std::fs::write(path, b"--- Waku log restarted ---\n");
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    // The app and its daemon share one file, so name the writer.
    let _ = writeln!(file, "[{}] {message}", std::process::id());
}

/// A wire message's name, such as `saveTaskState`, for a diagnostic that must
/// name a message without serializing it.
///
/// Read from the first bytes of its JSON and nothing more. The messages that
/// most need naming in a log are the ones too large to send, and describing
/// one of those by serializing it would repeat the work being reported.
pub fn wire_kind<T: Serialize>(message: &T) -> String {
    let prefix =
        String::from_utf8_lossy(&json_prefix(message, MESSAGE_NAME_PREFIX_BYTES)).into_owned();
    // Every wire enum is tagged with `type`, and the tag is written first.
    match prefix.find("\"type\":\"").map(|start| &prefix[start + 8..]) {
        Some(rest) => rest.split('"').next().unwrap_or_default().to_owned(),
        None => prefix,
    }
}

/// The first bytes of `message`'s JSON, however large the message is.
///
/// `serde_json` stops at the first write error, so refusing bytes past
/// `limit` ends the serialization inside whichever field is being written
/// there, and nothing after it is visited.
fn json_prefix<T: Serialize>(message: &T, limit: usize) -> Vec<u8> {
    struct Prefix {
        buffer: Vec<u8>,
        remaining: usize,
    }
    impl io::Write for Prefix {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("prefix limit reached"));
            }
            let length = bytes.len().min(self.remaining);
            self.buffer.extend_from_slice(&bytes[..length]);
            self.remaining -= length;
            Ok(length)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut prefix = Prefix {
        buffer: Vec::with_capacity(limit),
        remaining: limit,
    };
    let _ = serde_json::to_writer(&mut prefix, message);
    prefix.buffer
}

/// The resolved log path, or `None` when nothing is writable. Resolved once, so
/// the writability probe does not repeat per line.
fn log_path() -> Option<&'static PathBuf> {
    LOG_PATH.get_or_init(resolve_path).as_ref()
}

fn resolve_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("WAKU_LOG_FILE").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    // Next to the app, so a packaged build keeps its log beside its binaries.
    if let Some(directory) = app_directory().filter(|directory| is_writable(directory)) {
        return Some(directory.join(LOG_FILE_NAME));
    }
    // A per-user directory always belongs to the user, so it is the reliable
    // fallback when the app lives somewhere read-only.
    if let Some(data) = dirs::data_local_dir() {
        let directory = data.join("waku");
        if std::fs::create_dir_all(&directory).is_ok() {
            return Some(directory.join(LOG_FILE_NAME));
        }
    }
    Some(std::env::temp_dir().join(LOG_FILE_NAME))
}

/// The directory holding the running app's executable. The daemon learns it
/// from [`APP_EXECUTABLE_ENV`]; the app itself uses its own image path.
fn app_directory() -> Option<PathBuf> {
    let executable = std::env::var_os(APP_EXECUTABLE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())?;
    let directory = executable.parent()?.to_path_buf();
    // Writing inside a bundle breaks its signature seal, so treat it as
    // unwritable even though the owner could technically append there.
    if is_inside_app_bundle(&directory) {
        return None;
    }
    Some(directory)
}

fn is_inside_app_bundle(directory: &Path) -> bool {
    let mut components = directory.components().rev();
    // `Foo.app/Contents/MacOS`
    matches!(
        (
            components.next().map(|part| part.as_os_str().to_string_lossy().into_owned()),
            components.next().map(|part| part.as_os_str().to_string_lossy().into_owned()),
            components.next().map(|part| part.as_os_str().to_string_lossy().into_owned()),
        ),
        (Some(bin), Some(contents), Some(bundle))
            if bin == "MacOS" && contents == "Contents" && bundle.ends_with(".app")
    )
}

fn is_writable(directory: &Path) -> bool {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(LOG_FILE_NAME))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Command;
    use serde::Serializer;
    use serde::ser::SerializeSeq;
    use std::cell::Cell;

    /// A payload long enough that serializing all of it would be the work
    /// naming a message is supposed to avoid. Counts what was visited.
    struct CountedPayload(Cell<usize>);

    impl Serialize for CountedPayload {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut sequence = serializer.serialize_seq(Some(1_000))?;
            for index in 0..1_000 {
                self.0.set(self.0.get() + 1);
                sequence.serialize_element(&format!("element {index}"))?;
            }
            sequence.end()
        }
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum Probe<'a> {
        CarriesPayload { payload: &'a CountedPayload },
    }

    /// The name is read, and the work stays bounded by the prefix rather than
    /// growing with the message.
    #[test]
    fn a_message_is_named_from_a_bounded_prefix_of_its_json() {
        let payload = CountedPayload(Cell::new(0));
        let message = Probe::CarriesPayload { payload: &payload };

        assert_eq!(wire_kind(&message), "carriesPayload");
        let visited = payload.0.get();
        assert!(
            visited > 0 && visited < 25,
            "expected a few of the 1,000 elements to be visited, not {visited}"
        );
    }

    #[test]
    fn a_command_is_named_as_it_appears_on_the_wire() {
        let command = Command::StoreBlob {
            mime_type: "image/png".into(),
            bytes: vec![0; 1 << 20],
        };

        assert_eq!(wire_kind(&command), "storeBlob");
    }
}

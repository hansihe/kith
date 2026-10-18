//! The server's secret key.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use iroh::SecretKey;
use tracing::{info, warn};

use crate::file_store::private_file_options;

/// Loads the server's secret key from `path`, or creates a new one there.
///
/// **The key is the app's identity and its browser origin.** Phones load
/// the app at `http://<endpoint id>.alt`, and the endpoint id comes from
/// this key; cookies, storage, service workers and pairings all hang off
/// it. If the file is lost or replaced, every phone sees a new app: empty
/// storage, and no pairing, so every phone has to be invited again. Keep it
/// with the rest of the server's state and back it up.
///
/// The file holds the key in hex. It is created with `create_new`, so an
/// existing key is never overwritten, and on unix it (and any parent
/// directories this creates) is accessible only by its owner. An existing
/// file that doesn't parse is an error, not a reason to make a new key.
pub fn load_or_create_secret_key(path: impl AsRef<Path>) -> io::Result<SecretKey> {
    let path = path.as_ref();
    match fs::read_to_string(path) {
        Ok(text) => return parse(path, &text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }

    let key = SecretKey::generate();
    let mut file = match private_file_options()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        // Someone else created it between our read and now: use theirs.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return parse(path, &fs::read_to_string(path)?);
        }
        Err(e) => return Err(e),
    };
    let hex = data_encoding::HEXLOWER.encode(&key.to_bytes());
    file.write_all(format!("{hex}\n").as_bytes())?;
    file.sync_all()?;
    info!(path = %path.display(), id = %key.public(), "created new server key");
    Ok(key)
}

fn parse(path: &Path, text: &str) -> io::Result<SecretKey> {
    warn_if_readable_by_others(path);
    text.trim().parse().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a secret key: {e}", path.display()),
        )
    })
}

#[cfg(unix)]
fn warn_if_readable_by_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        warn!(path = %path.display(), "server key is accessible by other users");
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_path: &Path) {}

/// Creates `dir` and missing parents; new directories are owner-only on
/// unix. Existing directories are left as they are.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_then_loads_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/key");
        let key = load_or_create_secret_key(&path).unwrap();
        assert_eq!(
            load_or_create_secret_key(&path).unwrap().public(),
            key.public()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mode = fs::metadata(dir.path().join("a"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn refuses_to_replace_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        fs::write(&path, "not a key").unwrap();
        let err = load_or_create_secret_key(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a key");
    }
}

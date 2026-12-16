//! Secrets in files, which can change while slopfarm runs.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ring::digest::Digest;
use subtle::ConstantTimeEq;

use crate::config::ConfigError;

/// How often files are checked for changes.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// A value made from the contents of files. When a file changes, the value is made
/// again, so rotated keys take effect within a second. If a file is unreadable or the
/// value cannot be made, the previous value stays.
pub(crate) struct Watched<T> {
    files: Vec<PathBuf>,
    make: Make<T>,
    state: Mutex<State<T>>,
}

/// Makes the value from the files' contents.
type Make<T> = Box<dyn Fn(&[String]) -> Result<T, ConfigError> + Send + Sync>;

struct State<T> {
    value: Arc<T>,
    stamps: Vec<Stamp>,
    checked: Instant,
}

/// What tells that a file changed.
type Stamp = Option<(SystemTime, u64)>;

impl<T> Watched<T> {
    pub(crate) fn new(
        files: Vec<PathBuf>,
        make: impl Fn(&[String]) -> Result<T, ConfigError> + Send + Sync + 'static,
    ) -> Result<Self, ConfigError> {
        let stamps = files.iter().map(|path| stamp(path)).collect();
        let value = make(&read_all(&files)?)?;
        Ok(Self {
            files,
            make: Box::new(make),
            state: Mutex::new(State {
                value: Arc::new(value),
                stamps,
                checked: Instant::now(),
            }),
        })
    }

    /// The current value.
    pub(crate) fn get(&self) -> Arc<T> {
        self.refresh(false)
    }

    /// The current value, with the files checked now.
    pub(crate) fn reload(&self) -> Arc<T> {
        self.refresh(true)
    }

    fn refresh(&self, now: bool) -> Arc<T> {
        let mut state = crate::lock(&self.state);
        if !now && state.checked.elapsed() < CHECK_INTERVAL {
            return state.value.clone();
        }
        state.checked = Instant::now();
        let stamps: Vec<_> = self.files.iter().map(|path| stamp(path)).collect();
        if stamps != state.stamps {
            state.stamps = stamps;
            match read_all(&self.files).and_then(|texts| (self.make)(&texts)) {
                Ok(value) => {
                    tracing::info!(files = ?self.files, "secrets changed");
                    state.value = Arc::new(value);
                }
                // A writer may be in the middle of replacing the file; its next change is
                // read again.
                Err(error) => tracing::warn!(%error, "keeping the previous secrets"),
            }
        }
        state.value.clone()
    }
}

impl<T> std::fmt::Debug for Watched<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watched")
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

fn stamp(path: &Path) -> Stamp {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn read_all(files: &[PathBuf]) -> Result<Vec<String>, ConfigError> {
    files.iter().map(|path| read_secret(path)).collect()
}

/// Reads a secret from a file, without surrounding whitespace.
pub(crate) fn read_secret(path: &Path) -> Result<String, ConfigError> {
    let secret = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })?;
    let secret = secret.trim();
    if secret.is_empty() {
        return Err(ConfigError::Invalid(format!("{} is empty", path.display())));
    }
    Ok(secret.to_owned())
}

/// The password of the dashboard, from a file that is created with a random password if
/// it is missing. A changed file takes effect within a second.
pub struct Password(Watched<Digest>);

impl Password {
    pub fn new(path: &Path) -> Result<Self, ConfigError> {
        if create_key(path)? {
            tracing::info!(file = %path.display(), "created a new password for the dashboard");
        }
        let password = Watched::new(vec![path.to_owned()], |texts| Ok(digest(&texts[0])))?;
        Ok(Self(password))
    }

    /// Whether `given` is the password. Their digests are compared, so the time it takes
    /// tells nothing about the password, not even its length.
    pub fn is(&self, given: &str) -> bool {
        (*self.0.get()).as_ref().ct_eq(digest(given).as_ref()).into()
    }
}

/// The SHA-256 digest of a text.
fn digest(text: &str) -> Digest {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
}

/// Creates the directory of a file that only the owner may read, if it is missing.
pub(crate) fn private_parent(path: &Path) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new(""));
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Creates the file with a new random key if it does not exist; only the owner can
/// read it. True if it created the file.
pub(crate) fn create_key(path: &Path) -> Result<bool, ConfigError> {
    let key = random_hex(24).map_err(|e| ConfigError::Invalid(format!("no randomness for a new key: {e}")))?;
    create_file(path, &format!("sf-{key}\n"))
}

/// Creates the file with these contents if it does not exist; only the owner can read
/// it. True if it created the file.
pub(crate) fn create_file(path: &Path, contents: &str) -> Result<bool, ConfigError> {
    let failed = |e: io::Error| ConfigError::Invalid(format!("cannot create {}: {e}", path.display()));
    private_parent(path).map_err(failed)?;
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(failed(e)),
    };
    file.write_all(contents.as_bytes()).map_err(failed)?;
    Ok(true)
}

/// As many random bytes as asked for, in hexadecimal: the material of new keys.
pub(crate) fn random_hex(bytes: usize) -> Result<String, getrandom::Error> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random)?;
    Ok(random.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_take_effect_and_bad_contents_keep_the_old_value() {
        let dir = crate::temp_dir();
        let file = dir.join("key");
        fs::write(&file, "one\n").unwrap();
        let watched = Watched::new(vec![file.clone()], |texts| Ok(texts.join(","))).unwrap();
        assert_eq!(*watched.get(), "one");

        fs::write(&file, "second").unwrap();
        let second = watched.reload();
        assert_eq!(*second, "second");
        assert!(Arc::ptr_eq(&watched.reload(), &second), "nothing changed");

        fs::write(&file, "  \n").unwrap();
        assert!(Arc::ptr_eq(&watched.reload(), &second));
        fs::remove_file(&file).unwrap();
        assert!(Arc::ptr_eq(&watched.reload(), &second));

        fs::write(&file, "third").unwrap();
        assert_eq!(*watched.reload(), "third");
        assert_eq!(*watched.get(), "third");
    }

    #[test]
    fn files_that_make_no_value_are_read_again_once_they_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = crate::temp_dir();
        let file = dir.join("key");
        fs::write(&file, "first").unwrap();
        let made = Arc::new(AtomicUsize::new(0));
        let counted = made.clone();
        let watched = Watched::new(vec![file.clone()], move |texts| {
            counted.fetch_add(1, Ordering::Relaxed);
            match texts[0].as_str() {
                "broken!" => Err(ConfigError::Invalid("broken".into())),
                text => Ok(text.to_owned()),
            }
        })
        .unwrap();
        fs::write(&file, "broken!").unwrap();
        for _ in 0..3 {
            assert_eq!(*watched.reload(), "first");
        }
        assert_eq!(made.load(Ordering::Relaxed), 2, "once at start, once for the change");
        fs::write(&file, "good").unwrap();
        assert_eq!(*watched.reload(), "good");
    }

    #[test]
    fn a_missing_password_is_created_and_an_existing_one_kept() {
        let dir = crate::temp_dir();
        let created = dir.join("created");
        let password = Password::new(&created).unwrap();
        let text = fs::read_to_string(&created).unwrap();
        assert!(password.is(text.trim()));
        assert!(!password.is(&text.trim()[1..]) && !password.is(""));

        let kept = dir.join("kept");
        fs::write(&kept, "my password\n").unwrap();
        assert!(Password::new(&kept).unwrap().is("my password"));
        assert_eq!(fs::read_to_string(&kept).unwrap(), "my password\n");
    }

    #[test]
    fn new_keys_are_random_and_private() {
        let dir = crate::temp_dir();
        let path = dir.join("keys/alice");
        assert!(create_key(&path).unwrap());
        assert!(!create_key(&path).unwrap(), "an existing key stays");
        let key = read_secret(&path).unwrap();
        assert!(key.starts_with("sf-") && key.len() == 51, "{key}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(dir.join("keys")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        create_key(&dir.join("bob")).unwrap();
        assert_ne!(read_secret(&dir.join("bob")).unwrap(), key);
        let error = create_key(&path.join("not-a-directory")).unwrap_err().to_string();
        assert!(error.starts_with("cannot create"), "{error}");
    }
}

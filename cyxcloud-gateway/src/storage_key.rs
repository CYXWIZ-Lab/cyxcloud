//! The gateway's storage master key: every file the gateway stores on the
//! storage nodes is sealed (cyxcloud_core::sealed_file) with its own random
//! data key, and that data key is kept in the file's record, sealed under a
//! key derived from this master key and the file's id (TOFIX176 phase 3).
//!
//! The master key lives in a file only the gateway's account can read
//! (`--storage-key`). It never goes into the database, the logs or a
//! config file; what is recorded and printed is its key id, a one-way
//! fingerprint that names it without revealing it.

use cyxcloud_core::crypto::EncryptionKey;
use cyxcloud_core::sealed_file::{self, hkdf_sha256 as hkdf32, Opener, SealError, Sealer};
use std::fmt;
use std::path::Path;
use uuid::Uuid;

/// The only line of a master key file starts with this.
const PREFIX: &str = "cyxcloud-storage-key-v1:";
const KEY_ID_INFO: &[u8] = b"cyxcloud storage master key id v1";
const WRAP_INFO: &[u8] = b"cyxcloud storage file key wrap v1";

/// How a file's bytes are kept on the storage nodes (`files.encryption`).
pub const PLAIN: &str = "plain";
/// Sealed by the gateway with the file's data key (format version 1).
pub const SEALED_V1: &str = "sealed-v1";

/// Why a master key or a wrapped data key was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    Missing(String),
    NotOwnerOnly(String),
    NotAKey(String),
    Exists(String),
    Io(String),
    /// The wrapped key does not open with this master key for this file.
    Unwrap,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::Missing(path) => write!(
                f,
                "the storage key file {} does not exist; make one with `cyxcloud-gateway storage-key new {}` (first start only) or restore it from your backup",
                path, path
            ),
            KeyError::NotOwnerOnly(why) => write!(
                f,
                "the storage key file is not private: {}; the gateway does not use a key others can read",
                why
            ),
            KeyError::NotAKey(why) => write!(f, "not a storage key file: {}", why),
            KeyError::Exists(path) => write!(
                f,
                "{} already exists; a storage key is never replaced (the files sealed with it would be lost)",
                path
            ),
            KeyError::Io(why) => write!(f, "{}", why),
            KeyError::Unwrap => write!(
                f,
                "the file's data key does not open with this storage key for this file (wrong key, or a record moved to another file)"
            ),
        }
    }
}

impl std::error::Error for KeyError {}

/// The storage master key and its id.
#[derive(Clone)]
pub struct MasterKey {
    key: EncryptionKey,
    id: String,
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MasterKey(id {})", self.id)
    }
}

impl MasterKey {
    fn from_key(key: EncryptionKey) -> Self {
        let id = hex::encode(&hkdf32(key.as_bytes(), &[], KEY_ID_INFO)[..16]);
        Self { key, id }
    }

    /// The key's id: 32 hex characters, safe to print and store.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Writes a new random key to `path`, readable by its owner only; never
    /// replaces a file.
    pub fn create(path: &Path) -> Result<Self, KeyError> {
        let key = EncryptionKey::generate();
        let text = format!("{}{}\n", PREFIX, hex::encode(key.as_bytes()));
        match cyxcloud_core::owner_only::create_owner_only_new(path, text.as_bytes()) {
            Ok(true) => Ok(Self::from_key(key)),
            Ok(false) => Err(KeyError::Exists(path.display().to_string())),
            Err(e) => Err(KeyError::Io(format!(
                "cannot write {}: {}",
                path.display(),
                e
            ))),
        }
    }

    /// Reads the key in `path`, after checking that only its owner can read
    /// it.
    pub fn load(path: &Path) -> Result<Self, KeyError> {
        if !path.exists() {
            return Err(KeyError::Missing(path.display().to_string()));
        }
        cyxcloud_core::owner_only::check_owner_only(path).map_err(KeyError::NotOwnerOnly)?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| KeyError::Io(format!("cannot read {}: {}", path.display(), e)))?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Self, KeyError> {
        let hex_key = text
            .trim()
            .strip_prefix(PREFIX)
            .ok_or_else(|| KeyError::NotAKey(format!("it does not start with {}", PREFIX)))?;
        let bytes = hex::decode(hex_key)
            .map_err(|_| KeyError::NotAKey("the key is not hexadecimal".into()))?;
        if bytes.len() != 32 {
            return Err(KeyError::NotAKey(format!(
                "the key is {} bytes, not 32 (a short or cut file)",
                bytes.len()
            )));
        }
        let key = EncryptionKey::from_slice(&bytes)
            .map_err(|_| KeyError::NotAKey("the key is not 32 bytes".into()))?;
        Ok(Self::from_key(key))
    }

    /// The key that seals one file's data key: bound to the file's id, so a
    /// wrapped key copied into another file's record does not open.
    fn wrapping_key(&self, file_id: Uuid) -> EncryptionKey {
        EncryptionKey::from_bytes(hkdf32(self.key.as_bytes(), file_id.as_bytes(), WRAP_INFO))
    }

    /// `data_key` sealed for the record of file `file_id`.
    pub fn wrap(&self, file_id: Uuid, data_key: &EncryptionKey) -> Vec<u8> {
        let wrapping = self.wrapping_key(file_id);
        let mut sealer = Sealer::new(&wrapping);
        let mut out = sealer
            .push(data_key.as_bytes())
            .expect("a 32-byte key is one segment");
        out.extend(sealer.finish().expect("a 32-byte key is one segment"));
        out
    }

    /// The data key in `wrapped`, the record of file `file_id`.
    pub fn unwrap(&self, file_id: Uuid, wrapped: &[u8]) -> Result<EncryptionKey, KeyError> {
        let wrapping = self.wrapping_key(file_id);
        let mut opener = Opener::new(&wrapping);
        let mut key = opener.push(wrapped).map_err(|_| KeyError::Unwrap)?;
        key.extend(opener.finish().map_err(|_| KeyError::Unwrap)?);
        let result = EncryptionKey::from_slice(&key).map_err(|_| KeyError::Unwrap);
        key.iter_mut().for_each(|b| *b = 0);
        result
    }
}

/// How a file is kept on the nodes, read from its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredAs {
    Plain,
    Sealed {
        wrapped_key: Vec<u8>,
        key_id: String,
    },
}

impl StoredAs {
    /// From the record's `encryption`, `wrapped_key` and `key_id`.
    pub fn from_record(
        encryption: &str,
        wrapped_key: Option<&[u8]>,
        key_id: Option<&str>,
    ) -> Result<Self, String> {
        match (encryption, wrapped_key, key_id) {
            (PLAIN, _, _) => Ok(StoredAs::Plain),
            (SEALED_V1, Some(w), Some(k)) => Ok(StoredAs::Sealed {
                wrapped_key: w.to_vec(),
                key_id: k.to_string(),
            }),
            (SEALED_V1, _, _) => Err("the record says sealed but has no wrapped key".into()),
            (other, _, _) => Err(format!(
                "the record's encryption '{}' is unknown to this gateway (update it)",
                other
            )),
        }
    }

    /// The bytes the nodes hold for a file of `plain_len` bytes.
    pub fn stored_len(&self, plain_len: u64) -> u64 {
        match self {
            StoredAs::Plain => plain_len,
            StoredAs::Sealed { .. } => sealed_file::sealed_len(plain_len),
        }
    }

    pub fn encryption(&self) -> &'static str {
        match self {
            StoredAs::Plain => PLAIN,
            StoredAs::Sealed { .. } => SEALED_V1,
        }
    }
}

/// A file ready for the nodes: the bytes to cut into chunks and how its
/// record describes them.
pub struct ForNodes {
    pub stored_as: StoredAs,
    pub bytes: bytes::Bytes,
}

/// `plain` as the nodes will hold it: sealed under a new random data key
/// when a master key is configured, as is otherwise. `plain` is consumed, so
/// the caller's copy is freed once sealing is done (peak: plain + sealed).
pub fn for_nodes(
    master: Option<&MasterKey>,
    file_id: Uuid,
    plain: bytes::Bytes,
) -> Result<ForNodes, SealError> {
    let Some(master) = master else {
        return Ok(ForNodes {
            stored_as: StoredAs::Plain,
            bytes: plain,
        });
    };
    let data_key = EncryptionKey::generate();
    let mut sealer = Sealer::new(&data_key);
    let mut sealed = Vec::with_capacity(sealed_file::sealed_len(plain.len() as u64) as usize);
    sealed.extend(sealer.push(&plain)?);
    drop(plain);
    sealed.extend(sealer.finish()?);
    Ok(ForNodes {
        stored_as: StoredAs::Sealed {
            wrapped_key: master.wrap(file_id, &data_key),
            key_id: master.id().to_string(),
        },
        bytes: bytes::Bytes::from(sealed),
    })
}

/// Turns the decoded chunks of a stored file back into its bytes, chunk by
/// chunk in order, so a sealed file is never held twice.
pub enum PlainReader {
    Plain,
    Sealed(Box<Opener>),
}

impl PlainReader {
    /// A reader for file `file_id` kept as `stored_as`; a sealed file needs
    /// the master key whose id its record names.
    pub fn new(
        stored_as: &StoredAs,
        file_id: Uuid,
        master: Option<&MasterKey>,
    ) -> Result<Self, String> {
        match stored_as {
            StoredAs::Plain => Ok(PlainReader::Plain),
            StoredAs::Sealed {
                wrapped_key,
                key_id,
            } => {
                let master = master.ok_or_else(|| {
                    "the file is encrypted and this gateway has no storage key (--storage-key)"
                        .to_string()
                })?;
                if master.id() != key_id {
                    return Err(format!(
                        "the file is encrypted with storage key {}, this gateway has key {}",
                        key_id,
                        master.id()
                    ));
                }
                let data_key = master
                    .unwrap(file_id, wrapped_key)
                    .map_err(|e| e.to_string())?;
                Ok(PlainReader::Sealed(Box::new(Opener::new(&data_key))))
            }
        }
    }

    /// The file's bytes for the next decoded chunk.
    pub fn push(&mut self, decoded: &[u8]) -> Result<Vec<u8>, SealError> {
        match self {
            PlainReader::Plain => Ok(decoded.to_vec()),
            PlainReader::Sealed(opener) => opener.push(decoded),
        }
    }

    /// The last bytes, once every chunk is in; refuses a file cut short.
    pub fn finish(self) -> Result<Vec<u8>, SealError> {
        match self {
            PlainReader::Plain => Ok(Vec::new()),
            PlainReader::Sealed(opener) => opener.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_key() -> (tempfile::TempDir, std::path::PathBuf, MasterKey) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.key");
        let key = MasterKey::create(&path).unwrap();
        (dir, path, key)
    }

    #[test]
    fn a_new_key_loads_back_with_the_same_id_and_is_never_replaced() {
        let (_dir, path, key) = temp_key();
        let loaded = MasterKey::load(&path).unwrap();
        assert_eq!(loaded.id(), key.id());
        assert_eq!(key.id().len(), 32);
        assert!(matches!(MasterKey::create(&path), Err(KeyError::Exists(_))));
        // The id names the key without being it.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(key.id()));
    }

    #[test]
    fn missing_short_and_foreign_key_files_are_refused_with_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let missing = MasterKey::load(&dir.path().join("none")).unwrap_err();
        assert!(missing.to_string().contains("storage-key new"), "{missing}");

        let short = dir.path().join("short.key");
        cyxcloud_core::owner_only::write_owner_only(&short, format!("{}abcd\n", PREFIX)).unwrap();
        let err = MasterKey::load(&short).unwrap_err();
        assert!(err.to_string().contains("not 32"), "{err}");

        let other = dir.path().join("other.key");
        cyxcloud_core::owner_only::write_owner_only(&other, "-----BEGIN PRIVATE KEY-----").unwrap();
        assert!(matches!(MasterKey::load(&other), Err(KeyError::NotAKey(_))));
    }

    #[test]
    fn a_key_others_can_read_is_refused() {
        let (_dir, path, _) = temp_key();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        #[cfg(windows)]
        {
            assert!(std::process::Command::new("icacls")
                .arg(&path)
                .arg("/grant")
                .arg("*S-1-5-32-545:R")
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success());
        }
        let err = MasterKey::load(&path).unwrap_err();
        assert!(matches!(err, KeyError::NotOwnerOnly(_)), "{err}");
    }

    #[test]
    fn a_wrapped_key_opens_only_for_its_file_and_its_master_key() {
        let (_dir, _path, master) = temp_key();
        let (_dir2, _path2, other_master) = temp_key();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let data_key = EncryptionKey::generate();
        let wrapped = master.wrap(a, &data_key);
        assert_eq!(
            master.unwrap(a, &wrapped).unwrap().as_bytes(),
            data_key.as_bytes()
        );
        // Moved to another file's record.
        assert_eq!(master.unwrap(b, &wrapped).unwrap_err(), KeyError::Unwrap);
        // Another master key.
        assert_eq!(
            other_master.unwrap(a, &wrapped).unwrap_err(),
            KeyError::Unwrap
        );
        // Changed.
        let mut bad = wrapped.clone();
        bad[80] ^= 1;
        assert_eq!(master.unwrap(a, &bad).unwrap_err(), KeyError::Unwrap);
    }

    #[test]
    fn records_name_how_a_file_is_kept() {
        assert_eq!(
            StoredAs::from_record("plain", None, None),
            Ok(StoredAs::Plain)
        );
        assert!(StoredAs::from_record("sealed-v1", None, Some("k")).is_err());
        assert!(StoredAs::from_record("sealed-v9", Some(b"x"), Some("k")).is_err());
        let sealed = StoredAs::from_record("sealed-v1", Some(b"x"), Some("k")).unwrap();
        assert_eq!(sealed.stored_len(0), sealed_file::sealed_len(0));
        assert_eq!(StoredAs::Plain.stored_len(10), 10);
    }

    #[test]
    fn a_reader_needs_the_right_master_key() {
        let (_dir, _p, master) = temp_key();
        let (_dir2, _p2, other) = temp_key();
        let id = Uuid::new_v4();
        let form = for_nodes(Some(&master), id, bytes::Bytes::from_static(b"hello")).unwrap();
        assert!(PlainReader::new(&form.stored_as, id, None).is_err());
        let err = PlainReader::new(&form.stored_as, id, Some(&other))
            .err()
            .unwrap();
        assert!(
            err.contains(master.id()) && err.contains(other.id()),
            "{err}"
        );
        let mut reader = PlainReader::new(&form.stored_as, id, Some(&master)).unwrap();
        let mut out = reader.push(&form.bytes).unwrap();
        out.extend(reader.finish().unwrap());
        assert_eq!(out, b"hello");
    }
}

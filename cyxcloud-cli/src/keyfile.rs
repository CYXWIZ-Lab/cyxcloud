//! Key files: a 256-bit key the CLI encrypts datasets with before upload and
//! decrypts them with after download (`--key-file`). The key never leaves
//! this machine; CyxCloud keeps no copy (TOFIX176 phase 3).

use anyhow::{bail, Context, Result};
use cyxcloud_core::EncryptionKey;
use std::path::Path;

/// The first part of a key file's only line.
const PREFIX: &str = "cyxcloud-key-v1:";

/// Writes a new random key to `path`, readable by this user only; refuses to
/// replace an existing file (that would lose the data sealed with it).
pub fn create(path: &Path) -> Result<()> {
    let key = EncryptionKey::generate();
    let text = format!("{}{}\n", PREFIX, hex::encode(key.as_bytes()));
    let created = cyxcloud_core::owner_only::create_owner_only_new(path, text.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))?;
    if !created {
        bail!(
            "{} already exists; a key file is never replaced (the data encrypted with it would be lost). Choose another name",
            path.display()
        );
    }
    Ok(())
}

/// Reads the key in `path`.
pub fn load(path: &Path) -> Result<EncryptionKey> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the key file {}", path.display()))?;
    parse(&text).with_context(|| format!("{} is not a CyxCloud key file", path.display()))
}

fn parse(text: &str) -> Result<EncryptionKey> {
    let Some(hex_key) = text.trim().strip_prefix(PREFIX) else {
        bail!("it does not start with {}", PREFIX);
    };
    let bytes = hex::decode(hex_key).map_err(|_| anyhow::anyhow!("the key is not hex"))?;
    EncryptionKey::from_slice(&bytes).map_err(|_| anyhow::anyhow!("the key is not 32 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_reads_back_and_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.key");
        create(&path).unwrap();
        let first = load(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(PREFIX) && text.trim().len() == PREFIX.len() + 64);

        let err = create(&path).unwrap_err().to_string();
        assert!(err.contains("never replaced"), "{err}");
        assert_eq!(load(&path).unwrap().as_bytes(), first.as_bytes());

        let other = dir.path().join("other.key");
        create(&other).unwrap();
        assert_ne!(load(&other).unwrap().as_bytes(), first.as_bytes());
    }

    #[test]
    fn other_files_are_not_keys() {
        assert!(parse("").is_err());
        assert!(parse("cyxcloud-key-v1:abcd").is_err());
        assert!(parse(&format!("cyxcloud-key-v1:{}", "zz".repeat(32))).is_err());
        assert!(parse(&format!("other:{}", "00".repeat(32))).is_err());
        assert!(parse(&format!("  cyxcloud-key-v1:{}\r\n", "ab".repeat(32))).is_ok());
    }
}

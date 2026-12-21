use std::path::Path;
use std::sync::Arc;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

use crate::crypto::random_bytes;

const NONCE: usize = 12;

/// Encrypts secret values with a key that lives next to the database, not in it.
#[derive(Clone)]
pub struct Vault {
    cipher: Arc<ChaCha20Poly1305>,
}

impl Vault {
    pub fn open(dir: &Path) -> std::io::Result<Vault> {
        let path = dir.join("secrets.key");
        let key = match std::fs::read(&path) {
            Ok(k) if k.len() == 32 => k,
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "{} is not a 32 byte key",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let k = random_bytes::<32>().to_vec();
                write_private(&path, &k)?;
                k
            }
            Err(e) => return Err(e),
        };
        Ok(Vault::from_key(&key))
    }

    fn from_key(key: &[u8]) -> Vault {
        Vault {
            cipher: Arc::new(ChaCha20Poly1305::new(Key::from_slice(key))),
        }
    }

    #[cfg(test)]
    pub fn ephemeral() -> Vault {
        Vault::from_key(&random_bytes::<32>())
    }

    pub fn seal(&self, plain: &str) -> Vec<u8> {
        let nonce = random_bytes::<NONCE>();
        let mut out = nonce.to_vec();
        out.extend(
            self.cipher
                .encrypt(Nonce::from_slice(&nonce), plain.as_bytes())
                .expect("encryption does not fail for in-memory data"),
        );
        out
    }

    pub fn unseal(&self, sealed: &[u8]) -> Option<String> {
        if sealed.len() < NONCE {
            return None;
        }
        let (nonce, data) = sealed.split_at(NONCE);
        let plain = self.cipher.decrypt(Nonce::from_slice(nonce), data).ok()?;
        String::from_utf8(plain).ok()
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_tamper() {
        let v = Vault::ephemeral();
        let sealed = v.seal("hunter22");
        assert_ne!(&sealed[NONCE..], b"hunter22");
        assert_eq!(v.unseal(&sealed).as_deref(), Some("hunter22"));
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(v.unseal(&bad), None);
        assert_eq!(Vault::ephemeral().unseal(&sealed), None);
    }

    #[test]
    fn key_file_is_reused() {
        let dir = std::env::temp_dir().join(format!(
            "berth-vault-{}",
            crate::crypto::hex(&random_bytes::<6>())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sealed = Vault::open(&dir).unwrap().seal("x");
        assert_eq!(
            Vault::open(&dir).unwrap().unseal(&sealed).as_deref(),
            Some("x")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

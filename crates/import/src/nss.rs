//! Decrypts passwords saved by Firefox and Firefox-based browsers (Zen,
//! LibreWolf, Floorp, Waterfox). They are encrypted by NSS with a key kept
//! in the profile's key4.db, which is itself encrypted with the primary
//! password (empty unless the person set one).

use std::path::Path;

use aes::Aes256;
use base64::Engine as _;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use des::TdesEde3;
use hmac::{Hmac, Mac};
use sha1::{Digest, Sha1};

use crate::der::Node;

const PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const HMAC_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x07];
const PBE_SHA1_3DES: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x05, 0x01, 0x03,
];
const DES_EDE3_CBC: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x03, 0x07];
const AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    /// The profile has a primary password, and it was not given (or wrong).
    PrimaryPassword,
    /// key4.db is missing or not in a form this reader knows.
    Unreadable(String),
}

/// The decryption keys of one profile.
pub struct Keys {
    /// (key id, key) pairs.
    keys: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Keys {
    /// Reads the keys from `key4`, the profile's key4.db (or a copy).
    pub fn open(key4: &Path, primary_password: &str) -> Result<Self, KeyError> {
        let unreadable = |e: rusqlite::Error| KeyError::Unreadable(e.to_string());
        let db =
            rusqlite::Connection::open_with_flags(key4, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(unreadable)?;
        let (global_salt, check): (Vec<u8>, Vec<u8>) = db
            .query_row(
                "SELECT item1, item2 FROM metadata WHERE id = 'password'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(unreadable)?;
        let password = primary_password.as_bytes();
        match decrypt_pbe(&check, &global_salt, password) {
            Some(plain) if plain.starts_with(b"password-check") => {}
            Some(_) => return Err(KeyError::PrimaryPassword),
            None => return Err(KeyError::Unreadable("unknown key format".into())),
        }

        let mut statement = db
            .prepare("SELECT a11, a102 FROM nssPrivate")
            .map_err(unreadable)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(unreadable)?;
        let mut keys = Vec::new();
        for (encrypted, id) in rows.flatten() {
            if let Some(key) = decrypt_pbe(&encrypted, &global_salt, password) {
                keys.push((id, key));
            }
        }
        if keys.is_empty() {
            return Err(KeyError::Unreadable("no password key".into()));
        }
        Ok(Self { keys })
    }

    /// Decrypts one `encryptedUsername` / `encryptedPassword` value from
    /// logins.json.
    pub fn decrypt(&self, base64_value: &str) -> Option<String> {
        let data = base64::engine::general_purpose::STANDARD
            .decode(base64_value.trim())
            .ok()?;
        let top = Node::parse(&data)?;
        let [id, algorithm, ciphertext] = top.children()?.try_into().ok()?;
        let id = id.octets()?;
        let [oid, iv] = algorithm.children()?.try_into().ok()?;
        let (oid, iv, ciphertext) = (oid.oid()?, iv.octets()?, ciphertext.octets()?);
        let key = self
            .keys
            .iter()
            .find(|(key_id, _)| key_id == id)
            .or_else(|| self.keys.first())
            .map(|(_, key)| key.as_slice())?;
        let plain = if oid == DES_EDE3_CBC {
            decrypt_3des(key.get(..24)?, iv, ciphertext)?
        } else if oid == AES256_CBC {
            decrypt_aes(key.get(..32)?, iv, ciphertext)?
        } else {
            return None;
        };
        String::from_utf8(unpad(plain)).ok()
    }
}

/// Decrypts a password-based-encryption blob from key4.db.
fn decrypt_pbe(der: &[u8], global_salt: &[u8], password: &[u8]) -> Option<Vec<u8>> {
    let top = Node::parse(der)?;
    let [algorithm, ciphertext] = top.children()?.try_into().ok()?;
    let ciphertext = ciphertext.octets()?;
    let mut algorithm = algorithm.children()?.into_iter();
    let oid = algorithm.next()?.oid()?;
    let params = algorithm.next()?;

    if oid == PBES2 {
        let [kdf, cipher] = params.children()?.try_into().ok()?;
        let mut kdf = kdf.children()?.into_iter();
        if kdf.next()?.oid()? != PBKDF2 {
            return None;
        }
        let mut kdf = kdf.next()?.children()?.into_iter();
        let salt = kdf.next()?.octets()?;
        let iterations = u32::try_from(kdf.next()?.integer()?).ok()?;
        let mut key_len = 32;
        let mut sha1_prf = false;
        for node in kdf {
            if let Some(len) = node.integer() {
                key_len = usize::try_from(len).ok()?.min(64);
            } else if let Some(prf) = node.children() {
                sha1_prf = prf.first().and_then(Node::oid) == Some(HMAC_SHA1);
            }
        }
        let [cipher_oid, iv] = cipher.children()?.try_into().ok()?;
        if cipher_oid.oid()? != AES256_CBC {
            return None;
        }
        let iv = iv.octets()?;
        // NSS stores a 14-byte IV and decrypts with the DER header in front.
        let iv: Vec<u8> = if iv.len() == 14 {
            [&[0x04, 0x0e][..], iv].concat()
        } else {
            iv.to_vec()
        };
        let base = Sha1::digest([global_salt, password].concat());
        let mut key = vec![0u8; key_len];
        if sha1_prf {
            pbkdf2::pbkdf2_hmac::<Sha1>(&base, salt, iterations, &mut key);
        } else {
            pbkdf2::pbkdf2_hmac::<sha2::Sha256>(&base, salt, iterations, &mut key);
        }
        return decrypt_aes(key.get(..32)?, &iv, ciphertext).map(unpad);
    }

    if oid == PBE_SHA1_3DES {
        // The older key3-style scheme, still found in some key4.db files.
        let [salt, _iterations] = params.children()?.try_into().ok()?;
        let salt = salt.octets()?;
        let hp = Sha1::digest([global_salt, password].concat());
        let mut pes = salt.to_vec();
        pes.resize(20.max(salt.len()), 0);
        let chp = Sha1::digest([&hp[..], salt].concat());
        let hmac = |data: &[u8]| {
            let mut mac = Hmac::<Sha1>::new_from_slice(&chp).expect("any key length");
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        };
        let k1 = hmac(&[&pes[..], salt].concat());
        let tk = hmac(&pes);
        let k2 = hmac(&[&tk[..], salt].concat());
        let k = [k1, k2].concat();
        let (key, iv) = (&k[..24], &k[k.len() - 8..]);
        return decrypt_3des(key, iv, ciphertext).map(unpad);
    }
    None
}

fn decrypt_aes(key: &[u8], iv: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let mut buf = data.to_vec();
    let len = cbc::Decryptor::<Aes256>::new_from_slices(key, iv)
        .ok()?
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .ok()?
        .len();
    buf.truncate(len);
    Some(buf)
}

fn decrypt_3des(key: &[u8], iv: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let mut buf = data.to_vec();
    let len = cbc::Decryptor::<TdesEde3>::new_from_slices(key, iv)
        .ok()?
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .ok()?
        .len();
    buf.truncate(len);
    Some(buf)
}

/// Removes PKCS#7 padding when there is valid padding.
fn unpad(mut data: Vec<u8>) -> Vec<u8> {
    if let Some(&n) = data.last() {
        let n = usize::from(n);
        if (1..=16).contains(&n)
            && n <= data.len()
            && data[data.len() - n..].iter().all(|&b| usize::from(b) == n)
        {
            data.truncate(data.len() - n);
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/firefox/key4.db")
    }

    // The fixture was made by NSS itself (certutil -N --empty-password, then
    // PK11SDR_Encrypt), so this checks against the real format.
    #[test]
    fn decrypts_nss_values() {
        let keys = Keys::open(&fixture(), "").unwrap();
        let user = "MEIEEPgAAAAAAAAAAAAAAAAAAAEwFAYIKoZIhvcNAwcECKz/fjOntdNZBBjkJwE4j2vdUWUihZ5E+ESIcndh7VTiTHY=";
        let pass =
            "MDoEEPgAAAAAAAAAAAAAAAAAAAEwFAYIKoZIhvcNAwcECOmMdcYNyPWoBBC7fPdbyTyRHXRip2plLsNu";
        let empty = "MDIEEPgAAAAAAAAAAAAAAAAAAAEwFAYIKoZIhvcNAwcECKFBPtv73M/6BAgTiclGjzNgWg==";
        assert_eq!(keys.decrypt(user).as_deref(), Some("anna@example.com"));
        assert_eq!(keys.decrypt(pass).as_deref(), Some("hunter2 é✓"));
        assert_eq!(keys.decrypt(empty).as_deref(), Some(""));
        assert_eq!(keys.decrypt("bm90IGRlcg=="), None);
    }

    #[test]
    fn wrong_primary_password_is_reported() {
        assert_eq!(
            Keys::open(&fixture(), "guess").err(),
            Some(KeyError::PrimaryPassword)
        );
    }
}

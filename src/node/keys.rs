use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use zeroize::Zeroizing;

pub type Key = Zeroizing<[u8; 32]>;

pub fn random_key() -> Key {
    let mut key = Zeroizing::new([0; 32]);
    OsRng.fill_bytes(key.as_mut());
    key
}

pub fn encode_key(key: &[u8; 32]) -> Zeroizing<String> {
    Zeroizing::new(STANDARD.encode(key))
}

pub fn decode_key(value: &str) -> Result<Key> {
    let bytes = Zeroizing::new(STANDARD.decode(value)?);
    ensure!(bytes.len() == 32, "key must contain 32 bytes");
    let mut key = Zeroizing::new([0; 32]);
    key.copy_from_slice(&bytes);
    Ok(key)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Credential,
    Backup,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub tenant: String,
    pub purpose: Purpose,
    pub version: u32,
    ciphertext: String,
}

impl Envelope {
    fn aad(tenant: &str, purpose: Purpose, version: u32) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(tenant, purpose, version))?)
    }

    pub fn wrap(
        tenant: &str,
        purpose: Purpose,
        version: u32,
        wrapping: &[u8; 32],
        key: &[u8; 32],
    ) -> Result<Self> {
        ensure!(!tenant.is_empty() && version > 0, "invalid key identity");
        let cipher = Aes256Gcm::new(wrapping.into());
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = Self::aad(tenant, purpose, version)?;
        let mut ciphertext = nonce.to_vec();
        ciphertext.extend(
            cipher
                .encrypt(
                    &nonce,
                    Payload {
                        msg: key,
                        aad: &aad,
                    },
                )
                .map_err(|_| anyhow::anyhow!("key wrapping failed"))?,
        );
        Ok(Self {
            tenant: tenant.into(),
            purpose,
            version,
            ciphertext: STANDARD.encode(ciphertext),
        })
    }

    pub fn unwrap(
        &self,
        tenant: &str,
        purpose: Purpose,
        version: u32,
        wrapping: &[u8; 32],
    ) -> Result<Key> {
        ensure!(
            self.tenant == tenant && self.purpose == purpose && self.version == version,
            "key identity mismatch"
        );
        let bytes = STANDARD.decode(&self.ciphertext)?;
        ensure!(bytes.len() == 12 + 32 + 16, "invalid key envelope");
        let aad = Self::aad(tenant, purpose, version)?;
        let cipher = Aes256Gcm::new(wrapping.into());
        #[allow(deprecated)]
        let nonce = Nonce::from_slice(&bytes[..12]);
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: &bytes[12..],
                        aad: &aad,
                    },
                )
                .map_err(|_| anyhow::anyhow!("key unwrap failed"))?,
        );
        ensure!(plaintext.len() == 32, "invalid unwrapped key");
        let mut key = Zeroizing::new([0; 32]);
        key.copy_from_slice(&plaintext);
        Ok(key)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantKeys {
    pub credential: Envelope,
    pub backup: Envelope,
}

impl TenantKeys {
    pub fn unwrap(&self, tenant: &str, version: u32, key: &[u8; 32]) -> Result<(Key, Key)> {
        Ok((
            self.credential
                .unwrap(tenant, Purpose::Credential, version, key)?,
            self.backup.unwrap(tenant, Purpose::Backup, version, key)?,
        ))
    }

    fn wrap(tenant: &str, version: u32, key: &[u8; 32], values: &(Key, Key)) -> Result<Self> {
        Ok(Self {
            credential: Envelope::wrap(tenant, Purpose::Credential, version, key, &values.0)?,
            backup: Envelope::wrap(tenant, Purpose::Backup, version, key, &values.1)?,
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    pub tenants: BTreeMap<String, TenantKeys>,
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::config::write_atomic(path, &serde_json::to_string(self)?, true)?;
        Ok(())
    }

    pub fn create(
        &mut self,
        tenant: &str,
        version: u32,
        wrapping: &[u8; 32],
        recovery: &[u8; 32],
    ) -> Result<TenantKeys> {
        ensure!(
            !self.tenants.contains_key(tenant),
            "tenant already has keys"
        );
        let values = (random_key(), random_key());
        let wrapped = TenantKeys::wrap(tenant, version, wrapping, &values)?;
        let vault_copy = TenantKeys::wrap(tenant, 1, recovery, &values)?;
        self.tenants.insert(tenant.into(), wrapped);
        Ok(vault_copy)
    }

    pub fn rotate(
        &mut self,
        old_version: u32,
        old: &[u8; 32],
        new_version: u32,
        new: &[u8; 32],
    ) -> Result<()> {
        if new_version <= old_version {
            bail!("wrapping key version must increase");
        }
        let mut next = BTreeMap::new();
        for (tenant, record) in &self.tenants {
            let values = record.unwrap(tenant, old_version, old)?;
            next.insert(
                tenant.clone(),
                TenantKeys::wrap(tenant, new_version, new, &values)?,
            );
        }
        self.tenants = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities_rotation_and_recovery() {
        let (old, new, recovery) = (random_key(), random_key(), random_key());
        let mut registry = Registry::default();
        let vault = registry.create("one", 1, &old, &recovery).unwrap();
        registry.create("two", 1, &old, &recovery).unwrap();
        let original = registry.tenants["one"].unwrap("one", 1, &old).unwrap();
        assert_ne!(original.0, original.1);
        assert!(registry.tenants["two"].unwrap("one", 1, &old).is_err());
        let record = &registry.tenants["one"].credential;
        assert!(record.unwrap("one", Purpose::Backup, 1, &old).is_err());
        assert!(record.unwrap("one", Purpose::Credential, 2, &old).is_err());
        assert!(record.unwrap("one", Purpose::Credential, 1, &new).is_err());
        for (tenant, purpose, version) in [
            ("two", Purpose::Credential, 1),
            ("one", Purpose::Backup, 1),
            ("one", Purpose::Credential, 2),
        ] {
            let mut swapped = record.clone();
            swapped.tenant = tenant.into();
            swapped.purpose = purpose;
            swapped.version = version;
            assert!(swapped.unwrap(tenant, purpose, version, &old).is_err());
        }
        assert!(registry.rotate(1, &new, 2, &new).is_err());
        assert_eq!(
            registry.tenants["one"].unwrap("one", 1, &old).unwrap(),
            original
        );
        registry.rotate(1, &old, 2, &new).unwrap();
        assert_eq!(
            registry.tenants["one"].unwrap("one", 2, &new).unwrap(),
            original
        );
        assert!(registry.tenants["one"].unwrap("one", 1, &old).is_err());
        let archive = serde_json::to_vec(&vault).unwrap();
        drop(registry);
        let restored: TenantKeys = serde_json::from_slice(&archive).unwrap();
        assert_eq!(restored.unwrap("one", 1, &recovery).unwrap(), original);
    }

    #[test]
    fn registry_reports_persistence_failure() {
        let path = std::env::temp_dir().join(format!("key-registry-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        assert!(Registry::default().save(&path).is_err());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn registry_persists_only_envelopes() {
        let path = std::env::temp_dir().join(format!("key-registry-{}", rand::random::<u64>()));
        let (wrapping, recovery) = (random_key(), random_key());
        let mut registry = Registry::default();
        registry.create("tenant", 1, &wrapping, &recovery).unwrap();
        let original = registry.tenants["tenant"]
            .unwrap("tenant", 1, &wrapping)
            .unwrap();
        registry.save(&path).unwrap();
        let bytes = std::fs::read_to_string(&path).unwrap();
        assert!(!bytes.contains(&*encode_key(&original.0)));
        assert!(!bytes.contains(&*encode_key(&original.1)));
        let loaded = Registry::load(&path).unwrap();
        assert_eq!(
            loaded.tenants["tenant"]
                .unwrap("tenant", 1, &wrapping)
                .unwrap(),
            original
        );
        std::fs::remove_file(path).unwrap();
    }
}

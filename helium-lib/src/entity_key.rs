use crate::{error::DecodeError, helium_entity_manager};
use solana_sdk::bs58;
use std::{fmt::Display, hash::Hash};

/// Convert a value to its on-chain entity key byte representation.
pub trait AsEntityKey {
    /// Return the entity key bytes used for PDA derivation.
    fn as_entity_key(&self) -> Vec<u8>;
}

impl AsEntityKey for String {
    fn as_entity_key(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
}

impl AsEntityKey for &str {
    fn as_entity_key(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
}

impl AsEntityKey for &[u8] {
    fn as_entity_key(&self) -> Vec<u8> {
        self.to_vec()
    }
}

impl AsEntityKey for Vec<u8> {
    fn as_entity_key(&self) -> Vec<u8> {
        self.clone()
    }
}

impl AsEntityKey for helium_crypto::PublicKey {
    fn as_entity_key(&self) -> Vec<u8> {
        // Entity keys are (regrettably) encoded through the bytes of the b58
        // string form of the helium public key
        bs58::decode(self.to_string()).into_vec().unwrap() // Safe to unwrap
    }
}

impl AsEntityKey for helium_crypto::PublicKeyBinary {
    fn as_entity_key(&self) -> Vec<u8> {
        self.to_string().as_entity_key()
    }
}

pub use helium_entity_manager::types::KeySerialization;

/// Parse an entity key string using the specified encoding (UTF-8 or base58).
pub fn from_str(str: &str, encoding: KeySerialization) -> Result<Vec<u8>, DecodeError> {
    let entity_key = match encoding {
        KeySerialization::UTF8 => str.as_entity_key(),
        KeySerialization::B58 => bs58::decode(str)
            .into_vec()
            .map_err(|_| DecodeError::other(format!("invalid entity key {str}")))?,
    };
    Ok(entity_key)
}

/// The entity key the blockchain-api reads from a request's hotspot key: base58
/// when the string decodes as base58, its UTF-8 bytes otherwise.
pub fn from_api_str(key: &str) -> Vec<u8> {
    bs58::decode(key)
        .into_vec()
        .unwrap_or_else(|_| key.as_entity_key())
}

/// Encoding format for entity keys (base58 or UTF-8).
#[derive(Debug, Clone, serde::Serialize, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum EntityKeyEncoding {
    #[default]
    B58,
    UTF8,
}

impl Display for EntityKeyEncoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UTF8 => f.write_str("utf8"),
            Self::B58 => f.write_str("b58"),
        }
    }
}

impl From<EntityKeyEncoding> for KeySerialization {
    fn from(value: EntityKeyEncoding) -> Self {
        match value {
            EntityKeyEncoding::B58 => KeySerialization::B58,
            EntityKeyEncoding::UTF8 => KeySerialization::UTF8,
        }
    }
}

/// An entity key paired with its encoding.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "clap", derive(clap::Args))]
pub struct EncodedEntityKey {
    #[cfg_attr(feature="clap", clap(long, default_value_t = EntityKeyEncoding::UTF8))]
    /// Encoding of entity key
    pub encoding: EntityKeyEncoding,
    /// Entity key of asset
    pub entity_key: String,
}

impl EncodedEntityKey {
    /// Decode this encoded entity key into raw bytes.
    pub fn as_entity_key(&self) -> Result<Vec<u8>, DecodeError> {
        from_str(&self.entity_key, self.encoding.into())
    }
}

impl Display for EncodedEntityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.entity_key)
    }
}

impl From<&helium_crypto::PublicKey> for EncodedEntityKey {
    fn from(value: &helium_crypto::PublicKey) -> Self {
        Self {
            encoding: EntityKeyEncoding::B58,
            entity_key: value.to_string(),
        }
    }
}

impl AsRef<EncodedEntityKey> for EncodedEntityKey {
    fn as_ref(&self) -> &EncodedEntityKey {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_api_key_that_is_base58_reads_as_its_decoded_bytes() {
        assert_eq!(from_api_str("2NEpo7TZRRrLZSi2U"), b"Hello World!");
    }

    #[test]
    fn an_api_key_that_is_not_base58_reads_as_its_utf8_bytes() {
        // '-' and '0' are outside the base58 alphabet.
        assert_eq!(from_api_str("not-a-key-0"), b"not-a-key-0");
    }
}

//! The device key: an Ed25519 key and an ML-DSA-65 key that always sign together, so forging a device takes breaking
//! both. A device is known by its id, the SHA-256 of both public keys. A server's Ed25519 half is its iroh endpoint.

use std::fmt;
use std::str::FromStr;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::signature::{KeyPair, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::schema::spelled;

const PREFIX: &str = "octopus:";
const ID_LABEL: &[u8] = b"octopus device";
const SEED_BYTES: usize = 32;
const ED25519_KEY_BYTES: usize = 32;
const ML_DSA_KEY_BYTES: usize = 1952;
const ML_DSA_SIGNATURE_BYTES: usize = 3309;
pub(crate) const PUBLIC_KEYS_BYTES: usize = ED25519_KEY_BYTES + ML_DSA_KEY_BYTES;
pub(crate) const SIGNATURE_BYTES: usize = iroh::Signature::LENGTH + ML_DSA_SIGNATURE_BYTES;

/// What a device is known by, spelled `octopus:<hex>`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    pub(crate) fn from_hex(encoded: &str) -> Result<Self, String> {
        let bytes = hex::decode(encoded).map_err(|error| format!("{encoded:?}: {error}"))?;
        Ok(Self(bytes.try_into().map_err(|_| format!("{encoded:?} is not 32 bytes"))?))
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", self.hex())
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for DeviceId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::from_hex(text.strip_prefix(PREFIX).ok_or_else(|| format!("{text:?} does not start with {PREFIX}"))?)
    }
}

spelled!(DeviceId);

/// Both public keys of a device, spelled in base64.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKeys {
    ed25519: iroh::EndpointId,
    ml_dsa: Box<[u8; ML_DSA_KEY_BYTES]>,
}

impl PublicKeys {
    pub fn id(&self) -> DeviceId {
        let hash = digest(&SHA256, &[ID_LABEL, &self.to_bytes()].concat());
        DeviceId(hash.as_ref().try_into().expect("a SHA-256 is 32 bytes"))
    }

    /// Where a server holding these keys is dialled.
    pub fn endpoint(&self) -> iroh::EndpointId {
        self.ed25519
    }

    /// Whether both keys signed `message`.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> bool {
        let ml_dsa = UnparsedPublicKey::new(&ML_DSA_65, self.ml_dsa.as_slice());
        self.ed25519.verify(message, &signature.ed25519).is_ok()
            && ml_dsa.verify(message, signature.ml_dsa.as_slice()).is_ok()
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        [self.ed25519.as_bytes().as_slice(), self.ml_dsa.as_slice()].concat()
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (ed25519, ml_dsa) =
            bytes.split_first_chunk::<ED25519_KEY_BYTES>().ok_or("a device's keys are cut short")?;
        Ok(Self {
            ed25519: iroh::EndpointId::from_bytes(ed25519).map_err(|_| "not an Ed25519 key")?,
            ml_dsa: boxed(ml_dsa).ok_or("not an ML-DSA-65 key")?,
        })
    }
}

impl fmt::Debug for PublicKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKeys({})", self.id())
    }
}

/// A signature by both keys of a device, spelled in base64.
#[derive(Clone, PartialEq, Eq)]
pub struct Signature {
    ed25519: iroh::Signature,
    ml_dsa: Box<[u8; ML_DSA_SIGNATURE_BYTES]>,
}

impl Signature {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        [self.ed25519.to_bytes().as_slice(), self.ml_dsa.as_slice()].concat()
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (ed25519, ml_dsa) =
            bytes.split_first_chunk::<{ iroh::Signature::LENGTH }>().ok_or("a signature is cut short")?;
        Ok(Self {
            ed25519: iroh::Signature::from_bytes(ed25519),
            ml_dsa: boxed(ml_dsa).ok_or("not an ML-DSA-65 signature")?,
        })
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature({}…)", hex::encode(&self.ed25519.to_bytes()[..4]))
    }
}

fn boxed<const N: usize>(bytes: &[u8]) -> Option<Box<[u8; N]>> {
    bytes.to_vec().into_boxed_slice().try_into().ok()
}

macro_rules! in_base64 {
    ($($type:ident),*) => {$(
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&BASE64.encode(self.to_bytes()))
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let bytes = BASE64.decode(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)?;
                Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
            }
        }
    )*};
}

in_base64!(PublicKeys, Signature);

/// This device's key, kept as the two seeds it grows from.
pub struct DeviceKey {
    seeds: [u8; 2 * SEED_BYTES],
    ed25519: iroh::SecretKey,
    ml_dsa: PqdsaKeyPair,
    public: PublicKeys,
}

impl DeviceKey {
    pub fn generate() -> Self {
        let mut seeds = [0; 2 * SEED_BYTES];
        aws_lc_rs::rand::fill(&mut seeds).expect("the system RNG works");
        Self::from_seeds(&seeds).expect("fresh seeds make a key")
    }

    pub fn from_seeds(seeds: &[u8]) -> Result<Self, String> {
        let seeds: [u8; 2 * SEED_BYTES] = seeds.try_into().map_err(|_| "a device key is two 32-byte seeds")?;
        let (first, second) = seeds.split_first_chunk::<SEED_BYTES>().expect("two seeds hold one");
        let ed25519 = iroh::SecretKey::from_bytes(first);
        let ml_dsa = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, second).map_err(|_| "not an ML-DSA-65 seed")?;
        let public = PublicKeys {
            ed25519: ed25519.public(),
            ml_dsa: boxed(ml_dsa.public_key().as_ref()).ok_or("not an ML-DSA-65 key")?,
        };
        Ok(Self { seeds, ed25519, ml_dsa, public })
    }

    pub fn seeds(&self) -> &[u8] {
        &self.seeds
    }

    pub fn id(&self) -> DeviceId {
        self.public.id()
    }

    pub fn public(&self) -> &PublicKeys {
        &self.public
    }

    /// The secret of the endpoint a server holding this key listens on.
    pub(crate) fn endpoint_secret(&self) -> &iroh::SecretKey {
        &self.ed25519
    }

    pub fn sign(&self, message: &[u8]) -> Signature {
        let mut ml_dsa = Box::new([0; ML_DSA_SIGNATURE_BYTES]);
        let written = self.ml_dsa.sign(message, ml_dsa.as_mut_slice()).expect("ML-DSA signs any message");
        assert_eq!(written, ML_DSA_SIGNATURE_BYTES, "an ML-DSA-65 signature fills its size");
        Signature { ed25519: self.ed25519.sign(message), ml_dsa }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_counts_only_when_both_keys_made_it() {
        let (device, other) = (DeviceKey::generate(), DeviceKey::generate());
        let signed = device.sign(b"hello");
        assert!(device.public().verify(b"hello", &signed) && !device.public().verify(b"hullo", &signed));
        let others = other.sign(b"hello");
        let no_ed25519 = Signature { ed25519: others.ed25519, ml_dsa: signed.ml_dsa.clone() };
        let no_ml_dsa = Signature { ed25519: signed.ed25519, ml_dsa: others.ml_dsa };
        assert!(!device.public().verify(b"hello", &no_ed25519) && !device.public().verify(b"hello", &no_ml_dsa));
    }

    #[test]
    fn a_key_comes_back_whole_from_its_seeds_and_its_spellings() {
        let device = DeviceKey::generate();
        let again = DeviceKey::from_seeds(device.seeds()).expect("its own seeds");
        assert_eq!(again.id(), device.id());
        assert_eq!(device.id().to_string().parse(), Ok(device.id()));
        let keys = serde_json::to_string(device.public()).expect("keys serialize");
        assert_eq!(&serde_json::from_str::<PublicKeys>(&keys).expect("keys parse"), device.public());
        assert!(DeviceKey::from_seeds(&[0; 85]).is_err());
    }
}

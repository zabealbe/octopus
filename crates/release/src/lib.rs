//! The second signature each app update carries, by an ML-DSA-65 key no quantum computer forges, beside the updater's
//! own Ed25519 one. It covers the version too, so an old build never passes for a new one.

use anyhow::{Context, anyhow};
use aws_lc_rs::signature::{KeyPair, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

/// The public key of the updates octopus installs, in base64.
pub const KEY: &str = include_str!("../update.pub");
const LABEL: &[u8] = b"octopus update";

fn claim(version: &str, update: &[u8]) -> Vec<u8> {
    let length = u64::try_from(version.len()).expect("a length fits 64 bits").to_be_bytes();
    [LABEL, &length, version.as_bytes(), update].concat()
}

fn decoded(what: &str, text: &str) -> anyhow::Result<Vec<u8>> {
    BASE64.decode(text.trim()).with_context(|| format!("{what} is not base64"))
}

/// Checks that the holder of `key` signed `update` as `version`.
pub fn verify(key: &str, version: &str, update: &[u8], signature: &str) -> anyhow::Result<()> {
    UnparsedPublicKey::new(&ML_DSA_65, decoded("the update key", key)?)
        .verify(&claim(version, update), &decoded("the update's signature", signature)?)
        .map_err(|_| anyhow!("the update is not signed as octopus {version}"))
}

/// The private key, kept as the 32-byte seed it grows from.
pub struct Signer(PqdsaKeyPair);

impl Signer {
    /// The key of `seed`, in base64.
    pub fn new(seed: &str) -> anyhow::Result<Self> {
        let pair = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &decoded("the seed", seed)?);
        Ok(Self(pair.map_err(|_| anyhow!("the seed is not 32 bytes"))?))
    }

    pub fn public(&self) -> String {
        BASE64.encode(self.0.public_key().as_ref())
    }

    pub fn sign(&self, version: &str, update: &[u8]) -> anyhow::Result<String> {
        let mut signature = vec![0; ML_DSA_65_SIGNING.signature_len()];
        let written =
            self.0.sign(&claim(version, update), &mut signature).map_err(|_| anyhow!("the key signed nothing"))?;
        Ok(BASE64.encode(&signature[..written]))
    }
}

#[cfg(test)]
mod tests {
    use super::{BASE64, Signer, verify};
    use base64::Engine;

    #[test]
    fn an_update_passes_only_whole_as_its_own_version_and_under_the_key_that_signed_it() {
        let [ours, theirs] = [1, 2].map(|byte| Signer::new(&BASE64.encode([byte; 32])).expect("a seed"));
        let signature = ours.sign("0.5.0", b"app").expect("sign");
        let passes = |signer: &Signer, version, update| verify(&signer.public(), version, update, &signature).is_ok();
        assert!(passes(&ours, "0.5.0", b"app"));
        assert!(!passes(&ours, "0.6.0", b"app"), "an old build under a new version");
        assert!(!passes(&ours, "0.5.0", b"apq"), "a changed build");
        assert!(!passes(&ours, "0.5.0a", b"pp"), "bytes moved between the version and the build");
        assert!(!passes(&theirs, "0.5.0", b"app"), "another key");
    }
}

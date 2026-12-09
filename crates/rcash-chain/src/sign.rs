//! secp256k1 keys and deploy signing.
//!
//! Uses `rchain_crypto`'s hash and secp256k1 functions: prost-encode, BLAKE2b-256
//! prehash, RFC-6979 DER low-S, 65-byte uncompressed public key. A deploy id is the hex
//! DER signature.
//!
//! Since Rholo D-1 the signed statement is the length-framed, genesis-bound preimage
//! `u16_be(tag_len) || tag || kind [|| genesis] || DeployData`. The framing is mirrored
//! here rather than pulled from `rchain-models`, exactly as `DeployData` is; the shared
//! vector in `tests/parity/deploy-signing-d1.json` pins the bytes against the node.

use rchain_crypto::private_key::PrivateKey;
use rchain_crypto::signatures::signatures_alg::from_algorithm;
use rchain_shared::base16;
use rchain_shared::serialize::Serialize as RhoSerialize;
use zeroize::Zeroize;

use crate::address::rev_address_from_public_key;
use crate::deploy::DeployData;
use crate::error::ChainError;
use crate::identity::{GenesisHash, SignatureScheme};

/// The domain tag of a signed deploy.
pub const DEPLOY_SIGNATURE_TAG: &[u8] = b"rchain-deploy-signature-v1";
/// The tag length, written as a big-endian `u16`.
pub const DEPLOY_SIGNATURE_TAG_LEN: usize = DEPLOY_SIGNATURE_TAG.len();
const _: () = assert!(DEPLOY_SIGNATURE_TAG_LEN == 26);

/// **The signing domain of a deploy.** Genesis assembly signs under
/// [`Self::GenesisBuild`] because the genesis hash does not exist while it is built;
/// every ingress deploy signs under [`Self::Chain`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeployDomain {
    GenesisBuild,
    Chain { genesis_hash: GenesisHash },
}

impl DeployDomain {
    pub const KIND_GENESIS_BUILD: u8 = 0;
    pub const KIND_CHAIN: u8 = 1;

    pub fn kind(&self) -> u8 {
        match self {
            Self::GenesisBuild => Self::KIND_GENESIS_BUILD,
            Self::Chain { .. } => Self::KIND_CHAIN,
        }
    }

    pub fn genesis_hash(&self) -> Option<GenesisHash> {
        match self {
            Self::GenesisBuild => None,
            Self::Chain { genesis_hash } => Some(*genesis_hash),
        }
    }
}

/// The exact bytes a deploy signature is computed over:
///
/// ```text
/// u16_be(tag_len) || tag || 1-byte kind [|| 32-byte genesis hash] || DeployData proto bytes
/// ```
///
/// Length-prefixing the tag and the fixed-width domain keep the boundaries unambiguous.
pub fn deploy_signature_preimage(domain: &DeployDomain, data: &DeployData) -> Vec<u8> {
    let serialized = <DeployData as RhoSerialize<DeployData>>::encode(data);
    let mut out = Vec::with_capacity(2 + DEPLOY_SIGNATURE_TAG_LEN + 1 + 32 + serialized.len());
    out.extend_from_slice(&(DEPLOY_SIGNATURE_TAG_LEN as u16).to_be_bytes());
    out.extend_from_slice(DEPLOY_SIGNATURE_TAG);
    out.push(domain.kind());
    if let Some(genesis) = domain.genesis_hash() {
        out.extend_from_slice(genesis.as_bytes());
    }
    out.extend_from_slice(&serialized);
    out
}

/// A secp256k1 key pair held in memory. The secret is zeroized on drop.
pub struct KeyPair {
    secret: Vec<u8>,
    public: Vec<u8>,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeyPair(<secret redacted>)")
    }
}

impl Drop for KeyPair {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl KeyPair {
    /// Build from a 32-byte secret.
    pub fn from_secret_bytes(secret: &[u8]) -> Result<Self, ChainError> {
        if secret.len() != 32 {
            return Err(ChainError::BadKey(format!(
                "secret key is {} bytes, expected 32",
                secret.len()
            )));
        }
        let alg = algorithm()?;
        if !rchain_crypto::signatures::secp256k1::Secp256k1::sec_key_verify(secret) {
            return Err(ChainError::BadKey("not a valid secp256k1 scalar".into()));
        }
        let public = alg
            .to_public(&PrivateKey::new(secret.to_vec()))
            .map_err(|e| ChainError::Crypto(e.to_string()))?;
        Ok(Self {
            secret: secret.to_vec(),
            public: public.bytes().to_vec(),
        })
    }

    /// Build from a hex-encoded 32-byte secret.
    pub fn from_secret_hex(hex: &str) -> Result<Self, ChainError> {
        let bytes = base16::decode(hex).ok_or_else(|| ChainError::BadHex(hex.to_string()))?;
        Self::from_secret_bytes(&bytes)
    }

    /// Generate a fresh key pair.
    pub fn generate() -> Result<Self, ChainError> {
        let (secret, public) = algorithm()?.new_key_pair();
        Ok(Self {
            secret: secret.bytes().to_vec(),
            public: public.bytes().to_vec(),
        })
    }

    /// The hex-encoded secret. Handle with care; never log it.
    pub fn secret_hex(&self) -> String {
        base16::encode(&self.secret)
    }

    /// The raw secret bytes, for the encrypted keystore. Never log or return these to JS.
    pub fn secret_bytes(&self) -> &[u8] {
        &self.secret
    }

    /// The hex-encoded 65-byte uncompressed public key.
    pub fn public_hex(&self) -> String {
        base16::encode(&self.public)
    }

    /// The raw 65-byte public key.
    pub fn public_bytes(&self) -> &[u8] {
        &self.public
    }

    /// The REV address of this key.
    pub fn rev_address(&self) -> Result<String, ChainError> {
        rev_address_from_public_key(&self.public)
    }

    /// Sign a deploy for `domain`, producing the wire form.
    ///
    /// The deploy id is the signature, so the same data signed on another chain's genesis
    /// is a different id and does not verify there.
    pub fn sign_deploy(
        &self,
        data: DeployData,
        domain: &DeployDomain,
    ) -> Result<SignedDeploy, ChainError> {
        let preimage = deploy_signature_preimage(domain, &data);
        self.sign_deploy_preimage(data, preimage, SignatureScheme::DomainV1, Some(*domain))
    }

    /// Sign the historical protobuf-only preimage.
    ///
    /// **Only for an explicitly selected pre-D-1 endpoint.** A D-1 node refuses this
    /// signature.
    pub fn sign_deploy_legacy(&self, data: DeployData) -> Result<SignedDeploy, ChainError> {
        let preimage = <DeployData as RhoSerialize<DeployData>>::encode(&data);
        self.sign_deploy_preimage(data, preimage, SignatureScheme::LegacyPreD1, None)
    }

    fn sign_deploy_preimage(
        &self,
        data: DeployData,
        preimage: Vec<u8>,
        scheme: SignatureScheme,
        domain: Option<DeployDomain>,
    ) -> Result<SignedDeploy, ChainError> {
        let alg = algorithm()?;
        let hash = rchain_crypto::signatures::signed::signature_hash(alg.name(), &preimage);
        let sig = rchain_crypto::signatures::secp256k1::Secp256k1::sign_bytes(&hash, &self.secret)
            .map_err(|e| ChainError::Crypto(e.to_string()))?;
        let pk = alg
            .to_public(&PrivateKey::new(self.secret.clone()))
            .map_err(|e| ChainError::Crypto(e.to_string()))?;
        let signature_hex = base16::encode(&sig);
        Ok(SignedDeploy {
            data,
            deployer_hex: base16::encode(pk.bytes()),
            deploy_id: signature_hex.clone(),
            signature_hex,
            sig_algorithm: alg.name().to_string(),
            scheme,
            domain,
        })
    }

    /// Verify a signed deploy under the scheme and domain it records.
    pub fn verify_signed_deploy(&self, signed: &SignedDeploy) -> bool {
        let preimage = signed.preimage_bytes();
        let hash =
            rchain_crypto::signatures::signed::signature_hash(&signed.sig_algorithm, &preimage);
        let Some(signature) = base16::decode(&signed.signature_hex) else {
            return false;
        };
        rchain_crypto::signatures::secp256k1::Secp256k1::verify_bytes(
            &hash,
            &signature,
            &self.public,
        )
    }

    /// Sign a 32-byte prehash (oracle and admin payloads use this shape).
    /// Sign an arbitrary protocol payload: BLAKE2b-256, then RFC-6979 over the prehash.
    /// This matches `tools/sign_payload.py` and the on-chain `Verifier.sigOk` path.
    pub fn sign_payload(&self, payload: &[u8]) -> Result<Vec<u8>, ChainError> {
        let digest = rchain_crypto::hash::blake2b256::hash(payload);
        self.sign_prehash(&digest)
    }

    pub fn sign_prehash(&self, prehash: &[u8]) -> Result<Vec<u8>, ChainError> {
        if prehash.len() != 32 {
            return Err(ChainError::Crypto(format!(
                "prehash is {} bytes, expected 32",
                prehash.len()
            )));
        }
        rchain_crypto::signatures::secp256k1::Secp256k1::sign_bytes(prehash, &self.secret)
            .map_err(|e| ChainError::Crypto(e.to_string()))
    }

    /// Verify a DER signature over a 32-byte prehash with this key's public half.
    pub fn verify_prehash(&self, prehash: &[u8], signature: &[u8]) -> bool {
        rchain_crypto::signatures::secp256k1::Secp256k1::verify_bytes(
            prehash,
            signature,
            &self.public,
        )
    }
}

fn algorithm(
) -> Result<&'static dyn rchain_crypto::signatures::signatures_alg::SignaturesAlg, ChainError> {
    from_algorithm("secp256k1").ok_or_else(|| ChainError::Crypto("secp256k1 unavailable".into()))
}

/// A deploy ready to POST to the node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedDeploy {
    pub data: DeployData,
    pub deployer_hex: String,
    pub signature_hex: String,
    pub sig_algorithm: String,
    /// The deploy id: hex of the DER signature.
    pub deploy_id: String,
    pub scheme: SignatureScheme,
    /// The D-1 domain that was signed; `None` for the explicit legacy preimage.
    pub domain: Option<DeployDomain>,
}

impl SignedDeploy {
    /// The node's `DeployData` protobuf encoding (without the D-1 framing).
    pub fn proto_bytes(&self) -> Vec<u8> {
        <DeployData as RhoSerialize<DeployData>>::encode(&self.data)
    }

    /// Hex of the protobuf encoding, for golden fixture comparison.
    pub fn proto_hex(&self) -> String {
        base16::encode(&self.proto_bytes())
    }

    /// The exact bytes that were signed: the D-1 preimage, or the bare proto bytes for a
    /// legacy deploy.
    pub fn preimage_bytes(&self) -> Vec<u8> {
        match &self.domain {
            Some(domain) => deploy_signature_preimage(domain, &self.data),
            None => self.proto_bytes(),
        }
    }

    /// Hex of the signed bytes, for golden fixture comparison.
    pub fn preimage_hex(&self) -> String {
        base16::encode(&self.preimage_bytes())
    }

    /// The protobuf bytes. Kept for wire fixtures and existing callers.
    pub fn encoded_bytes(&self) -> Vec<u8> {
        self.proto_bytes()
    }

    /// Hex of the protobuf bytes. Kept for wire fixtures and existing callers.
    pub fn encoded_hex(&self) -> String {
        self.proto_hex()
    }

    /// The request body `POST /api/v1/deploy` expects.
    pub fn request_body(&self) -> serde_json::Value {
        serde_json::json!({
            "data": self.data,
            "deployer": self.deployer_hex,
            "signature": self.signature_hex,
            "sigAlgorithm": self.sig_algorithm,
        })
    }

    /// Whether this deploy was signed for the D-1 domain (as opposed to legacy).
    pub fn is_domain_v1(&self) -> bool {
        self.scheme == SignatureScheme::DomainV1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::DeployOptions;

    fn test_genesis() -> GenesisHash {
        GenesisHash::parse_hex(&"ab".repeat(32)).unwrap()
    }

    fn test_domain() -> DeployDomain {
        DeployDomain::Chain {
            genesis_hash: test_genesis(),
        }
    }

    #[test]
    fn signing_is_deterministic_and_verifies() {
        let key = KeyPair::from_secret_hex(
            "a68a6e6cca30f81bd24a719f3145d20e8424bd7b396309b0708a16c7d8000b76",
        )
        .unwrap();
        let data = DeployOptions::new("Nil")
            .timestamp(1_700_000_000_000)
            .phlo(1_000_000, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let a = key.sign_deploy(data.clone(), &test_domain()).unwrap();
        let b = key.sign_deploy(data, &test_domain()).unwrap();
        assert_eq!(a.signature_hex, b.signature_hex);
        assert_eq!(a.deploy_id, a.signature_hex);
        assert_eq!(a.sig_algorithm, "secp256k1");
        assert_eq!(a.deployer_hex, key.public_hex());
        assert_eq!(a.scheme, SignatureScheme::DomainV1);
        assert_eq!(a.domain, Some(test_domain()));
        assert!(key.verify_signed_deploy(&a));
    }

    #[test]
    fn a_deploy_does_not_verify_under_another_genesis() {
        let key = KeyPair::from_secret_hex(&"01".repeat(32)).unwrap();
        let data = DeployOptions::new("Nil")
            .timestamp(0)
            .phlo(1, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let signed = key.sign_deploy(data, &test_domain()).unwrap();
        let other = DeployDomain::Chain {
            genesis_hash: GenesisHash::from_bytes([0xcd; 32]),
        };
        let mut tampered = signed.clone();
        tampered.domain = Some(other);
        assert!(!key.verify_signed_deploy(&tampered));
    }

    #[test]
    fn signing_under_another_genesis_changes_the_signature() {
        let key = KeyPair::from_secret_hex(&"01".repeat(32)).unwrap();
        let data = DeployOptions::new("Nil")
            .timestamp(0)
            .phlo(1, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let a = key.sign_deploy(data.clone(), &test_domain()).unwrap();
        let other = DeployDomain::Chain {
            genesis_hash: GenesisHash::from_bytes([0xcd; 32]),
        };
        let b = key.sign_deploy(data, &other).unwrap();
        assert_ne!(a.signature_hex, b.signature_hex);
        assert_ne!(a.deploy_id, b.deploy_id);
        assert!(key.verify_signed_deploy(&a));
        // The other-genesis signature does not verify under the first domain.
        let mut as_a = b;
        as_a.domain = Some(test_domain());
        assert!(!key.verify_signed_deploy(&as_a));
    }

    #[test]
    fn flipping_one_genesis_bit_changes_the_deploy_id() {
        let key = KeyPair::from_secret_hex(&"01".repeat(32)).unwrap();
        let data = DeployOptions::new("Nil")
            .timestamp(0)
            .phlo(1, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let mut genesis = [0xab; 32];
        let a = key
            .sign_deploy(
                data.clone(),
                &DeployDomain::Chain {
                    genesis_hash: GenesisHash::from_bytes(genesis),
                },
            )
            .unwrap();
        genesis[31] ^= 0x01;
        let b = key
            .sign_deploy(
                data,
                &DeployDomain::Chain {
                    genesis_hash: GenesisHash::from_bytes(genesis),
                },
            )
            .unwrap();
        assert_ne!(a.deploy_id, b.deploy_id);
    }

    /// The canonical vector produced by rholo `SignedDeployData::sign` at `5a96fe48a`.
    /// Shared with the Rust node and the independent TypeScript signer.
    #[test]
    fn the_d1_canonical_vector_matches_the_node() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Vector {
            data: DeployData,
            secret: String,
            genesis_hash: String,
            proto_hex: String,
            preimage_hex: String,
            deployer: String,
            signature: String,
        }

        let vector: Vector =
            serde_json::from_str(include_str!("../../../tests/parity/deploy-signing-d1.json"))
                .unwrap();
        let key = KeyPair::from_secret_hex(&vector.secret).unwrap();
        let domain = DeployDomain::Chain {
            genesis_hash: GenesisHash::parse_hex(&vector.genesis_hash).unwrap(),
        };
        let signed = key.sign_deploy(vector.data.clone(), &domain).unwrap();

        assert_eq!(signed.proto_hex(), vector.proto_hex);
        assert_eq!(signed.preimage_hex(), vector.preimage_hex);
        assert_eq!(signed.deployer_hex, vector.deployer);
        assert_eq!(signed.signature_hex, vector.signature);
        assert_eq!(signed.deploy_id, vector.signature);
        assert_eq!(signed.scheme, SignatureScheme::DomainV1);
        assert!(key.verify_signed_deploy(&signed));
    }

    #[test]
    fn genesis_build_framing_omits_the_genesis_and_uses_kind_zero() {
        let data = DeployOptions::new("Nil")
            .timestamp(0)
            .phlo(1, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let proto = <DeployData as RhoSerialize<DeployData>>::encode(&data);
        let genesis = deploy_signature_preimage(&DeployDomain::GenesisBuild, &data);
        let chain = deploy_signature_preimage(&test_domain(), &data);

        assert_eq!(
            genesis.len(),
            2 + DEPLOY_SIGNATURE_TAG_LEN + 1 + proto.len()
        );
        assert_eq!(&genesis[..2], &(26u16).to_be_bytes());
        assert_eq!(&genesis[2..2 + 26], DEPLOY_SIGNATURE_TAG);
        assert_eq!(genesis[2 + 26], DeployDomain::KIND_GENESIS_BUILD);
        assert_eq!(&genesis[3 + 26..], proto.as_slice());

        let kind = 2 + DEPLOY_SIGNATURE_TAG_LEN;
        assert_eq!(chain[kind], DeployDomain::KIND_CHAIN);
        assert_eq!(&chain[kind + 1..kind + 33], test_genesis().as_bytes());
        assert_eq!(&chain[kind + 33..], proto.as_slice());
    }

    #[test]
    fn legacy_signing_uses_the_bare_proto_bytes() {
        let key = KeyPair::from_secret_hex(&"01".repeat(32)).unwrap();
        let data = DeployOptions::new("Nil")
            .timestamp(0)
            .phlo(1, 1)
            .shard_id("/root")
            .build()
            .unwrap();
        let signed = key.sign_deploy_legacy(data.clone()).unwrap();
        assert_eq!(signed.scheme, SignatureScheme::LegacyPreD1);
        assert_eq!(signed.domain, None);
        assert_eq!(signed.preimage_bytes(), signed.proto_bytes());
        let digest = rchain_crypto::hash::blake2b256::hash(&signed.proto_bytes());
        let signature = base16::decode(&signed.signature_hex).unwrap();
        assert!(key.verify_prehash(&digest, &signature));
        let framed = rchain_crypto::hash::blake2b256::hash(&deploy_signature_preimage(
            &test_domain(),
            &data,
        ));
        assert!(!key.verify_prehash(&framed, &signature));
    }

    /// The node's own known-answer test (`crypto/src/signatures/secp256k1.rs`).
    #[test]
    fn the_node_secp256k1_vector_is_reproduced() {
        let data = rchain_crypto::hash::sha256::hash(b"testing");
        let secret =
            base16::decode("67E56582298859DDAE725F972992A07C6C4FB9F62A8FFF58CE3CA926A1063530")
                .unwrap();
        let signature =
            rchain_crypto::signatures::secp256k1::Secp256k1::sign_bytes(&data, &secret).unwrap();
        assert_eq!(
            base16::encode(&signature).to_uppercase(),
            "30440220182A108E1448DC8F1FB467D06A0F3BB8EA0533584CB954EF8DA112F1D60E39A202201C66F36DA211C087F3AF88B50EDF4F9BDAA6CF5FD6817E74DCA34DB12390C6E9"
        );
    }

    #[test]
    fn bad_secrets_are_refused() {
        assert!(KeyPair::from_secret_bytes(&[1; 31]).is_err());
        assert!(KeyPair::from_secret_bytes(&[0; 32]).is_err());
        assert!(KeyPair::from_secret_hex("zz").is_err());
    }

    #[test]
    fn generated_keys_have_65_byte_public_keys() {
        let key = KeyPair::generate().unwrap();
        assert_eq!(key.public_bytes().len(), 65);
        assert_eq!(key.public_bytes()[0], 0x04);
        assert!(key.rev_address().unwrap().starts_with("1111"));
    }

    /// A deterministic generator, so the property-style loops need no extra dependency
    /// (the language gate forbids the native crates some property crates pull in).
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    #[test]
    fn preimage_framing_is_exact_for_generated_deploys() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for case in 0..64 {
            let term = format!("Nil{case}{}", next(&mut state) % 1_000_000);
            let timestamp = next(&mut state) as i64;
            let mut genesis = [0u8; 32];
            for byte in &mut genesis {
                *byte = next(&mut state) as u8;
            }
            let data = DeployOptions::new(&term)
                .timestamp(timestamp)
                .phlo(1, 1)
                .shard_id("/root")
                .build()
                .unwrap();
            let proto = <DeployData as RhoSerialize<DeployData>>::encode(&data);
            let domain = DeployDomain::Chain {
                genesis_hash: GenesisHash::from_bytes(genesis),
            };
            let preimage = deploy_signature_preimage(&domain, &data);
            let kind = 2 + DEPLOY_SIGNATURE_TAG_LEN;
            assert_eq!(
                &preimage[..2],
                &(DEPLOY_SIGNATURE_TAG_LEN as u16).to_be_bytes()
            );
            assert_eq!(&preimage[2..kind], DEPLOY_SIGNATURE_TAG);
            assert_eq!(preimage[kind], DeployDomain::KIND_CHAIN);
            assert_eq!(&preimage[kind + 1..kind + 33], &genesis);
            assert_eq!(&preimage[kind + 33..], proto.as_slice());
        }
    }

    #[test]
    fn identity_round_trips_generated_32_byte_hashes() {
        let mut state = 0x0bad_c0de_dead_beefu64;
        for _ in 0..64 {
            let mut bytes = [0u8; 32];
            for byte in &mut bytes {
                *byte = next(&mut state) as u8;
            }
            let hash = GenesisHash::from_bytes(bytes);
            assert_eq!(GenesisHash::parse_hex(&hash.to_hex()).unwrap(), hash);
            assert_eq!(
                GenesisHash::parse_hex(&format!("0x{}", hash.to_hex())).unwrap(),
                hash
            );
        }
    }
}

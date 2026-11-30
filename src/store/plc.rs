use crate::config::StorageConfig;
use crate::store::cid::{cid_from_bytes, encode_base32_lower};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const P256_MULTICODEC_PREFIX: [u8; 2] = [0x80, 0x24];

#[derive(Debug, Clone)]
pub struct PlcCreated {
    pub did: String,
    pub signing_key_enc: Vec<u8>,
    pub rotation_key_enc: Vec<u8>,
}

fn encode_base58btc(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let leading_zeros = input.iter().take_while(|&&b| b == 0).count();
    let mut digits = Vec::with_capacity(input.len() * 138 / 100 + 1);
    for &byte in input {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(leading_zeros + digits.len());
    for _ in 0..leading_zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(BASE58_ALPHABET[usize::from(d)] as char);
    }
    out
}

fn p256_uncompressed_to_did_key(uncompressed: &[u8]) -> Result<String, String> {
    if uncompressed.len() != 65 || uncompressed[0] != 0x04 {
        return Err("Unexpected P-256 public key encoding".into());
    }
    let x = &uncompressed[1..33];
    let y_last = uncompressed[64];
    let prefix_byte = if (y_last & 1) == 0 { 0x02 } else { 0x03 };

    let mut multikey = Vec::with_capacity(2 + 33);
    multikey.extend_from_slice(&P256_MULTICODEC_PREFIX);
    multikey.push(prefix_byte);
    multikey.extend_from_slice(x);

    Ok(format!("did:key:z{}", encode_base58btc(&multikey)))
}

fn generate_p256_keypair(rng: &SystemRandom) -> Result<(Vec<u8>, String), String> {
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, rng)
        .map_err(|_| "Failed to generate P-256 keypair".to_owned())?;
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), rng)
        .map_err(|_| "Failed to parse generated P-256 keypair".to_owned())?;
    let did_key = p256_uncompressed_to_did_key(pair.public_key().as_ref())?;
    Ok((pkcs8.as_ref().to_vec(), did_key))
}

fn sign_with_pkcs8(pkcs8: &[u8], payload: &[u8], rng: &SystemRandom) -> Result<String, String> {
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8, rng)
        .map_err(|_| "Failed to load P-256 signing key".to_owned())?;
    let sig = pair
        .sign(rng, payload)
        .map_err(|_| "Failed to sign PLC operation".to_owned())?;
    Ok(URL_SAFE_NO_PAD.encode(sig.as_ref()))
}

fn encrypt_key_material(kek: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| "Failed to generate AEAD nonce".to_owned())?;
    let unbound = UnboundKey::new(&AES_256_GCM, kek)
        .map_err(|_| "Failed to initialize AES-256-GCM key".to_owned())?;
    let key = LessSafeKey::new(unbound);
    let mut in_out = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad),
        &mut in_out,
    )
    .map_err(|_| "Failed to encrypt key material".to_owned())?;

    let mut out = Vec::with_capacity(NONCE_LEN + in_out.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

/// Create a spec-compliant `did:plc:<24-base32>` identity matching `open-campus-server`.
pub fn create_plc_identity(
    conn: &Connection,
    storage: &StorageConfig,
    handle: &str,
) -> Result<PlcCreated, String> {
    create_plc_identity_at(conn, storage, handle, &Utc::now().to_rfc3339())
}

pub(crate) fn create_plc_identity_at(
    conn: &Connection,
    storage: &StorageConfig,
    handle: &str,
    now: &str,
) -> Result<PlcCreated, String> {
    let rng = SystemRandom::new();
    let (signing_pkcs8, signing_did_key) = generate_p256_keypair(&rng)?;
    let (rotation_pkcs8, rotation_did_key) = generate_p256_keypair(&rng)?;

    let unsigned_op = json!({
        "type": "plc_operation",
        "rotationKeys": [rotation_did_key],
        "verificationMethods": {
            "atproto": signing_did_key
        },
        "alsoKnownAs": [format!("at://{handle}")],
        "services": {
            "atproto_pds": {
                "type": "AtprotoPersonalDataServer",
                "endpoint": storage.public_url
            }
        },
        "prev": Value::Null
    });
    let unsigned_bytes = serde_json::to_vec(&unsigned_op)
        .map_err(|e| format!("Failed to serialize PLC genesis op: {e}"))?;
    let sig = sign_with_pkcs8(&rotation_pkcs8, &unsigned_bytes, &rng)?;

    let mut signed_op = unsigned_op;
    signed_op["sig"] = json!(sig);
    let signed_bytes = serde_json::to_vec(&signed_op)
        .map_err(|e| format!("Failed to serialize signed PLC genesis op: {e}"))?;

    let digest = Sha256::digest(&signed_bytes);
    let b32 = encode_base32_lower(&digest);
    let did = format!("did:plc:{}", &b32[..24]);
    let cid = cid_from_bytes(&signed_bytes);

    let kek = storage.derive_kek();
    let signing_key_enc = encrypt_key_material(&kek, &signing_pkcs8, did.as_bytes())?;
    let rotation_key_enc = encrypt_key_material(&kek, &rotation_pkcs8, did.as_bytes())?;

    let op_json = String::from_utf8(signed_bytes)
        .map_err(|e| format!("Invalid UTF-8 in PLC genesis op: {e}"))?;
    conn.execute(
        "INSERT INTO plc_operations (did, cid, prev_cid, operation_json, nullified, created_at)
         VALUES (?1, ?2, NULL, ?3, 0, ?4)",
        params![did, cid, op_json, now],
    )
    .map_err(|e| format!("Failed to store PLC genesis op: {e}"))?;

    Ok(PlcCreated {
        did,
        signing_key_enc,
        rotation_key_enc,
    })
}

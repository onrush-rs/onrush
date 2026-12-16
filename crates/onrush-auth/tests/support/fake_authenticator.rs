// A software ES256 WebAuthn authenticator, for tests only.
//
// One source for two users: the unit tests of `passkey.rs` and the router tests in
// `tests/router_passkeys.rs` both include this file with `include!`. The parent module must
// have these names in scope: `super::*` of `passkey.rs` does, and `router_passkeys.rs` imports
// them. It makes a real P-256 key and answers with a registration or an assertion that the real
// `webauthn-rs` verification accepts (origin, RP id, signature and sign count).

use super::*;
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::sign::Signer;
use rand::Rng;
use sha2::Digest;

// --- A tiny, purpose-built CBOR encoder ---------------------------------
//
// Only what's needed to hand-build a COSE EC2/ES256 key and a "fmt: none"
// attestationObject the exact way webauthn-rs-core's own parser expects
// (verified against its source: integer COSE keys 1/3/-1/-2/-3 for
// kty/alg/crv/x/y, and a 3-key string-keyed outer map for
// fmt/attStmt/authData). Not a general CBOR library — deliberately just
// enough for these two fixed shapes.

fn head(major: u8, val: u64) -> Vec<u8> {
    let mb = major << 5;
    if val < 24 {
        vec![mb | val as u8]
    } else if val <= 0xFF {
        vec![mb | 24, val as u8]
    } else if val <= 0xFFFF {
        let b = (val as u16).to_be_bytes();
        vec![mb | 25, b[0], b[1]]
    } else {
        let b = (val as u32).to_be_bytes();
        let mut v = vec![mb | 26];
        v.extend_from_slice(&b);
        v
    }
}
fn cbor_uint(n: u64) -> Vec<u8> {
    head(0, n)
}
// Encodes the CBOR negative integer `-(n_plus_1 + 1)`... i.e. pass the
// magnitude minus one: cbor_nint(6) encodes -7.
fn cbor_nint(n: u64) -> Vec<u8> {
    head(1, n)
}
fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut v = head(2, b.len() as u64);
    v.extend_from_slice(b);
    v
}
fn cbor_text(s: &str) -> Vec<u8> {
    let mut v = head(3, s.len() as u64);
    v.extend_from_slice(s.as_bytes());
    v
}
fn cbor_map_header(pairs: u64) -> Vec<u8> {
    head(5, pairs)
}

fn cose_ec2_es256(x: &[u8; 32], y: &[u8; 32]) -> Vec<u8> {
    let mut v = cbor_map_header(5);
    v.extend(cbor_uint(1));
    v.extend(cbor_uint(2)); // kty: EC2
    v.extend(cbor_uint(3));
    v.extend(cbor_nint(6)); // alg: ES256 (-7)
    v.extend(cbor_nint(0));
    v.extend(cbor_uint(1)); // crv: P-256
    v.extend(cbor_nint(1));
    v.extend(cbor_bytes(x)); // x
    v.extend(cbor_nint(2));
    v.extend(cbor_bytes(y)); // y
    v
}

fn attestation_object_none(auth_data: &[u8]) -> Vec<u8> {
    let mut v = cbor_map_header(3);
    v.extend(cbor_text("fmt"));
    v.extend(cbor_text("none"));
    v.extend(cbor_text("attStmt"));
    v.extend(cbor_map_header(0));
    v.extend(cbor_text("authData"));
    v.extend(cbor_bytes(auth_data));
    v
}

fn build_auth_data(rp_id: &str, flags: u8, counter: u32, acd: Option<&[u8]>) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&sha2::Sha256::digest(rp_id.as_bytes()));
    v.push(flags);
    v.extend_from_slice(&counter.to_be_bytes());
    if let Some(acd) = acd {
        v.extend_from_slice(acd);
    }
    v
}

const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;

fn bignum_to_32(n: &openssl::bn::BigNumRef) -> [u8; 32] {
    let raw = n.to_vec();
    let mut out = [0u8; 32];
    out[32 - raw.len()..].copy_from_slice(&raw);
    out
}

/// A minimal software ES256 authenticator, for tests only. Generates a
/// real P-256 keypair and produces syntactically- and
/// cryptographically-valid registration/assertion responses, so tests
/// exercise the actual `webauthn-rs` verification path (origin, RP id,
/// signature, sign-count) rather than a path that never touches it.
pub struct FakeAuthenticator {
    keypair: PKey<Private>,
    pub cred_id: Vec<u8>,
    x: [u8; 32],
    y: [u8; 32],
}

impl FakeAuthenticator {
    pub fn new() -> Self {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let eckey = EcKey::generate(&group).unwrap();
        let mut ctx = BigNumContext::new().unwrap();
        let mut x = BigNum::new().unwrap();
        let mut y = BigNum::new().unwrap();
        eckey
            .public_key()
            .affine_coordinates_gfp(&group, &mut x, &mut y, &mut ctx)
            .unwrap();
        let x = bignum_to_32(&x);
        let y = bignum_to_32(&y);
        let mut cred_id = [0u8; 16];
        rand::rng().fill_bytes(&mut cred_id);
        let keypair = PKey::from_ec_key(eckey).unwrap();
        FakeAuthenticator {
            keypair,
            cred_id: cred_id.to_vec(),
            x,
            y,
        }
    }

    fn client_data(&self, ty: &str, challenge: &[u8], origin: &str) -> Vec<u8> {
        let json = serde_json::json!({
            "type": ty,
            "challenge": URL_SAFE_NO_PAD.encode(challenge),
            "origin": origin,
            "crossOrigin": false,
        });
        serde_json::to_vec(&json).unwrap()
    }

    /// Produce a `RegisterPublicKeyCredential` answering `ccr`, claiming
    /// origin `origin` and hashing against `rp_id_for_hash` (pass the
    /// *wrong* RP id here to build a wrong-RP-ID-hash test case).
    pub fn register(
        &self,
        ccr: &CreationChallengeResponse,
        origin: &str,
        rp_id_for_hash: &str,
        counter: u32,
    ) -> RegisterPublicKeyCredential {
        let client_data = self.client_data(
            "webauthn.create",
            ccr.public_key.challenge.as_slice(),
            origin,
        );
        let cose_key = cose_ec2_es256(&self.x, &self.y);
        let mut acd = Vec::new();
        acd.extend_from_slice(&[0u8; 16]); // aaguid
        acd.extend_from_slice(&(self.cred_id.len() as u16).to_be_bytes());
        acd.extend_from_slice(&self.cred_id);
        acd.extend_from_slice(&cose_key);
        let auth_data = build_auth_data(
            rp_id_for_hash,
            FLAG_UP | FLAG_UV | FLAG_AT,
            counter,
            Some(&acd),
        );
        let att_obj = attestation_object_none(&auth_data);

        let json = serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode(&self.cred_id),
            "rawId": URL_SAFE_NO_PAD.encode(&self.cred_id),
            "response": {
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
            },
            "type": "public-key",
        });
        serde_json::from_value(json).unwrap()
    }

    /// Produce a `PublicKeyCredential` answering `rcr`, with the given
    /// assertion `counter` (pass a regressed/zero value to build the
    /// clone-detection test cases) and claimed origin/RP id. Always
    /// asserts both user-presence and user-verification flags — see
    /// [`authenticate_with_flags`](Self::authenticate_with_flags) to
    /// control that independently (e.g. to build the "device
    /// downgrades from UV to presence-only" test case).
    pub fn authenticate(
        &self,
        rcr: &RequestChallengeResponse,
        origin: &str,
        rp_id_for_hash: &str,
        counter: u32,
    ) -> PublicKeyCredential {
        self.authenticate_with_flags(
            rcr,
            origin,
            rp_id_for_hash,
            counter,
            FLAG_UP | FLAG_UV,
        )
    }

    /// Like [`authenticate`](Self::authenticate), with the
    /// authenticator-data flags byte under direct control — the only
    /// way to produce an assertion that asserts presence *without*
    /// verification (`FLAG_UP` alone), which `authenticate` can never
    /// build since it always hardcodes both flags on.
    pub fn authenticate_with_flags(
        &self,
        rcr: &RequestChallengeResponse,
        origin: &str,
        rp_id_for_hash: &str,
        counter: u32,
        flags: u8,
    ) -> PublicKeyCredential {
        let client_data =
            self.client_data("webauthn.get", rcr.public_key.challenge.as_slice(), origin);
        let auth_data = build_auth_data(rp_id_for_hash, flags, counter, None);
        let client_data_hash = sha2::Sha256::digest(&client_data);
        let mut to_sign = auth_data.clone();
        to_sign.extend_from_slice(&client_data_hash);

        let mut signer = Signer::new(MessageDigest::sha256(), &self.keypair).unwrap();
        let signature = signer.sign_oneshot_to_vec(&to_sign).unwrap();

        let json = serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode(&self.cred_id),
            "rawId": URL_SAFE_NO_PAD.encode(&self.cred_id),
            "response": {
                "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                "signature": URL_SAFE_NO_PAD.encode(&signature),
            },
            "type": "public-key",
        });
        serde_json::from_value(json).unwrap()
    }
}

#[test]
fn cbor_head_encoding_matches_rfc8949_for_the_ranges_this_module_uses() {
    assert_eq!(head(0, 2), vec![0x02]);
    assert_eq!(head(1, 6), vec![0x26]); // -7
    assert_eq!(head(2, 32), vec![0x58, 0x20]);
    assert_eq!(head(5, 3), vec![0xA3]);
}

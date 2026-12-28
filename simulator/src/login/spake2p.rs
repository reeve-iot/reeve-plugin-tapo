// From the tests of the crate tapo 0.13.0, Copyright (c) 2022-2025 Mihai Dinculescu, under the MIT licence.
// See THIRD-PARTY-NOTICES.md.

use p256::elliptic_curve::Generate;
use p256::elliptic_curve::ff::FromUniformBytes;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{NonZeroScalar, ProjectivePoint, PublicKey, Scalar};

use super::crypto;

const M: &str = "02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f";
const N: &str = "03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49";

pub struct Verifier {
    w0: Scalar,
    l: ProjectivePoint,
    y: Scalar,
    share: Vec<u8>,
    context: [u8; 32],
}

impl Verifier {
    pub fn new(credential: &str, salt: &[u8], iterations: u32, user_random: &[u8], device_random: &[u8]) -> Self {
        let key = crypto::pbkdf2_hmac_sha256(credential.as_bytes(), salt, iterations, 80);
        let (w0, w1) = key.split_at(40);
        let (w0, w1) = (scalar(w0), scalar(w1));

        let y = *NonZeroScalar::generate_from_rng(&mut rand::rng());
        let share = ProjectivePoint::GENERATOR * y + point(N) * w0;

        Self {
            w0,
            l: ProjectivePoint::GENERATOR * w1,
            y,
            share: uncompressed(&share),
            context: crypto::sha256(&[b"PAKE V1", user_random, device_random].concat()),
        }
    }

    pub fn share(&self) -> &[u8] {
        &self.share
    }

    pub fn confirm(&self, prover_share: &[u8], prover_confirm: &[u8]) -> Option<([u8; 32], Vec<u8>)> {
        let unmasked = PublicKey::from_sec1_bytes(prover_share).ok()?.to_projective() - point(M) * self.w0;
        let z = unmasked * self.y;
        let v = self.l * self.y;

        if z == ProjectivePoint::IDENTITY || v == ProjectivePoint::IDENTITY {
            return None;
        }

        let transcript = transcript(&[
            &self.context,
            b"",
            b"",
            &uncompressed(&point(M)),
            &uncompressed(&point(N)),
            prover_share,
            &self.share,
            &uncompressed(&z),
            &uncompressed(&v),
            &self.w0.to_bytes(),
        ]);
        let main_key = crypto::sha256(&transcript);

        let confirm_keys = crypto::hkdf_sha256(&main_key, &[], b"ConfirmationKeys", 64);
        let (prover_confirm_key, verifier_confirm_key) = confirm_keys.split_at(32);

        if crypto::hmac_sha256(prover_confirm_key, &self.share) != prover_confirm {
            return None;
        }

        Some((crypto::hmac_sha256(verifier_confirm_key, prover_share), crypto::hkdf_sha256(&main_key, &[], b"SharedKey", 32)))
    }
}

fn scalar(bytes: &[u8]) -> Scalar {
    let mut wide = [0u8; 64];
    wide[64 - bytes.len()..].copy_from_slice(bytes);

    Scalar::from_uniform_bytes(&wide)
}

fn transcript(items: &[&[u8]]) -> Vec<u8> {
    items.iter().flat_map(|item| [&(item.len() as u64).to_le_bytes(), *item].concat()).collect()
}

fn point(hex: &str) -> ProjectivePoint {
    PublicKey::from_sec1_bytes(&base16ct::lower::decode_vec(hex).expect("the point is hex"))
        .expect("the point is on the curve")
        .to_projective()
}

fn uncompressed(point: &ProjectivePoint) -> Vec<u8> {
    point.to_sec1_point(false).as_bytes().to_vec()
}

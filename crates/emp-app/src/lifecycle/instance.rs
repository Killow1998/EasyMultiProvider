use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::path::Path;

pub(crate) const CHALLENGE: &str = "x-emp-instance-challenge";
pub(crate) const PROOF: &str = "x-emp-instance-proof";

pub(crate) fn proof(config: &Path, key: &str, challenge: &str) -> Option<String> {
    if challenge.len() != 32 || !challenge.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut signer = Hmac::<Sha256>::new_from_slice(key.as_bytes()).ok()?;
    signer.update(b"emp-instance-v1:");
    signer.update(challenge.as_bytes());
    let canonical = config.canonicalize().ok();
    signer.update(
        canonical
            .as_deref()
            .unwrap_or(config)
            .as_os_str()
            .as_encoded_bytes(),
    );
    Some(format!("{:x}", signer.finalize().into_bytes()))
}

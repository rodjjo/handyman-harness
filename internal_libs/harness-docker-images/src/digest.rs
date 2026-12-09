//! Content digests, in the OCI spelling: `sha256:<64 lower-case hex>`.
//!
//! Everything in the store is named by one of these — blobs, manifests, image configurations and the
//! ids an allow list is written against — so the type exists to make "a digest" something that cannot
//! be confused with the path fragment, the short id a person reads or a tag.

use std::fmt;
use std::io::Read;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The only algorithm OCI requires of a registry and the only one this store accepts.
pub const ALGORITHM: &str = "sha256";

/// A content digest: `sha256:<hex>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest {
    hex: String,
}

impl Digest {
    /// Parse `sha256:<64 hex>` (the leading `sha256:` may be left out — bare hex is what a person
    /// pastes from a `docker images` listing).
    pub fn parse(value: &str) -> Result<Digest, String> {
        let trimmed = value.trim();
        let hex = match trimmed.split_once(':') {
            Some((algorithm, hex)) => {
                if algorithm != ALGORITHM {
                    return Err(format!("'{trimmed}' is not a sha256 digest (the harness stores {ALGORITHM})"));
                }
                hex
            }
            None => trimmed,
        };
        let hex = hex.to_ascii_lowercase();
        if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("'{value}' is not a sha256 digest (64 hex characters)"));
        }
        Ok(Digest { hex })
    }

    /// The digest of some bytes.
    pub fn of_bytes(bytes: &[u8]) -> Digest {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Digest { hex: format!("{:x}", hasher.finalize()) }
    }

    /// The digest of everything a reader yields, streaming (a layer is far too big to hold).
    pub fn of_reader(reader: &mut impl Read) -> Result<Digest, String> {
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = reader.read(&mut buffer).map_err(|err| format!("cannot read while hashing: {err}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(Digest { hex: format!("{:x}", hasher.finalize()) })
    }

    /// The bare hex, without the algorithm — what the file names and directories use.
    pub fn hex(&self) -> &str {
        &self.hex
    }

    /// The first twelve characters, for a message a person reads (`docker images` prints the same
    /// shape, so an operator can match what we say to what their client shows).
    pub fn short(&self) -> &str {
        &self.hex[..12]
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{ALGORITHM}:{}", self.hex)
    }
}

impl TryFrom<String> for Digest {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Digest::parse(&value)
    }
}

impl From<Digest> for String {
    fn from(digest: Digest) -> String {
        digest.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_is_named_by_the_digest_of_its_bytes() {
        // The empty string's SHA-256 is the value every hashing tool prints for it, so this pins the
        // algorithm and the encoding rather than whatever our own code happens to compute.
        assert_eq!(
            Digest::of_bytes(b"").to_string(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(Digest::of_bytes(b"abc").short(), "ba7816bf8f01");
    }

    #[test]
    fn a_reader_and_a_slice_agree_on_the_same_bytes() {
        let bytes = b"a layer that does not fit in one read".repeat(4096);
        let mut cursor = std::io::Cursor::new(bytes.clone());
        assert_eq!(Digest::of_reader(&mut cursor).expect("a digest"), Digest::of_bytes(&bytes));
    }

    #[test]
    fn both_spellings_of_a_digest_are_accepted_and_one_is_printed() {
        let bare = Digest::parse("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").expect("bare hex");
        let full = Digest::parse("sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD")
            .expect("upper case with the algorithm");
        assert_eq!(bare, full);
        assert_eq!(bare.to_string(), "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(Digest::parse("  sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  ")
            .expect("surrounding space is trimmed"), bare);
    }

    #[test]
    fn anything_that_is_not_a_sha256_is_refused() {
        for value in ["", "sha256:", "md5:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", "ba7816bf", "sha256:zzzz16bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"] {
            assert!(Digest::parse(value).is_err(), "'{value}' is not a digest");
        }
        assert_eq!(
            Digest::parse("md5:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .expect_err("md5 is refused"),
            "'md5:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad' is not a sha256 digest (the harness stores sha256)"
        );
    }

    #[test]
    fn a_digest_survives_a_yaml_round_trip_in_its_readable_spelling() {
        let digest = Digest::of_bytes(b"a manifest");
        let text = serde_yaml::to_string(&digest).expect("yaml");
        assert!(text.contains("sha256:"), "{text}");
        let back: Digest = serde_yaml::from_str(&text).expect("a digest");
        assert_eq!(back, digest);
        assert!(serde_yaml::from_str::<Digest>("\"not a digest\"").is_err());
    }
}

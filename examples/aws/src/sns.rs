//! Is it from Amazon SNS? Anyone can send to our address, so a message counts
//! only if Amazon signed it, for a topic we take, and not long ago.

use base64ct::{Base64, Encoding};
use combd_sdk::Value;
use num_bigint::BigUint;
use pkcs1::{der::Decode, RsaPublicKey};
use sha2::{Digest, Sha256};
use x509_cert::{der::DecodePem, Certificate};

const HOUR_MS: i64 = 3_600_000;

/// An address of SNS itself, in `region`: where a certificate may come from,
/// and a subscription be confirmed. Any other would be the sender's choice.
pub fn amazons(url: &str, region: &str) -> bool {
    url.strip_prefix(&format!("https://sns.{region}.amazonaws.com/")).is_some()
}

/// What can be told before the certificate is fetched.
pub fn check(m: &Value, topics: &str, region: &str, now: i64) -> Result<(), &'static str> {
    let of = |k: &str| m[k].as_str().unwrap_or("");
    if of("TopicArn").is_empty() || !topics.split(',').any(|t| t.trim() == of("TopicArn")) {
        return Err("not a topic of ours");
    }
    // (Version 1 is SHA-1. A topic's `SignatureVersion` attribute sets it.)
    if of("SignatureVersion") != "2" {
        return Err("set the topic's SignatureVersion to 2");
    }
    // Its certificates' own path: not whatever else SNS answers with.
    let cert = of("SigningCertURL");
    if !amazons(cert, region) || !cert.contains(".com/SimpleNotificationService-") || !cert.ends_with(".pem") || cert.contains(['?', '#']) {
        return Err("the certificate isn't at Amazon");
    }
    let at = of("Timestamp");
    if at.len() != 24 || at < &crate::iso(now - HOUR_MS)[..] || at > &crate::iso(now + HOUR_MS)[..] {
        return Err("too old");
    }
    Ok(())
}

/// Whether the key of `cert` (PEM) signed `m`.
pub fn signed(m: &Value, cert: &str, now: i64) -> Result<(), &'static str> {
    let fields: &[&str] = match m["Type"].as_str() {
        Some("Notification") => &["Message", "MessageId", "Subject", "Timestamp", "TopicArn", "Type"],
        Some("SubscriptionConfirmation") => &["Message", "MessageId", "SubscribeURL", "Timestamp", "Token", "TopicArn", "Type"],
        _ => return Err("not a type we know"),
    };
    // A field that isn't there (`Subject`) isn't signed either.
    let text: String = fields.iter().filter_map(|f| Some(format!("{f}\n{}\n", m[f].as_str()?))).collect();
    let cert = Certificate::from_pem(cert).map_err(|_| "a bad certificate")?.tbs_certificate;
    if cert.validity.not_after.to_unix_duration().as_millis() < now as u128 {
        return Err("the certificate is out of date");
    }
    let key = RsaPublicKey::from_der(cert.subject_public_key_info.subject_public_key.raw_bytes()).map_err(|_| "not an RSA key")?;
    let sig = Base64::decode_vec(m["Signature"].as_str().unwrap_or("")).map_err(|_| "a bad signature")?;
    let n = key.modulus.as_bytes();
    if n.len() < 256 || sig.len() != n.len() {
        return Err("a bad signature");
    }
    // RSA with SHA-256 (PKCS #1 v1.5): what was signed must be exactly this,
    // every byte, so nothing in it is parsed.
    const SHA256: [u8; 19] = [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];
    let hash = Sha256::digest(text);
    let want = [&[0, 1][..], &vec![0xff; n.len() - 3 - SHA256.len() - hash.len()], &[0], &SHA256, &hash].concat();
    let got = BigUint::from_bytes_be(&sig).modpow(&BigUint::from_bytes_be(key.public_exponent.as_bytes()), &BigUint::from_bytes_be(n));
    if got == BigUint::from_bytes_be(&want) { Ok(()) } else { Err("a bad signature") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_100_196_000;
    const TOPIC: &str = "arn:aws:sns:us-east-1:123456789012:news";

    /// `testdata/` was made with openssl: see the script there.
    fn given(name: &str) -> Value {
        std::fs::read_to_string(format!("testdata/{name}")).unwrap().parse().unwrap()
    }

    #[test]
    fn only_what_was_signed_counts() {
        let cert = std::fs::read_to_string("testdata/cert.pem").unwrap();
        for f in ["note.json", "subject.json", "confirm.json"] {
            let m = given(f);
            assert_eq!(check(&m, &format!("other, {TOPIC}"), "us-east-1", NOW), Ok(()));
            assert_eq!(signed(&m, &cert, NOW), Ok(()), "{f}");
            // Any field that's signed, changed; one added; or another's signature.
            for k in ["Message", "MessageId", "Timestamp", "TopicArn", "Type", "Signature"] {
                let mut bad = m.clone();
                let was = bad[k].as_str().unwrap();
                bad[k] = format!("{}{}", if was.starts_with('A') { 'B' } else { 'A' }, &was[1..]).into();
                assert!(signed(&bad, &cert, NOW).is_err(), "{f} {k}");
            }
            assert!(signed(&m, &cert, 9_000_000_000_000).is_err());
        }
        let mut m = given("note.json");
        m["Subject"] = "hi".into();
        assert!(signed(&m, &cert, NOW).is_err());
        for s in ["", "AA==", "!"] {
            m["Signature"] = s.into();
            assert!(signed(&m, &cert, NOW).is_err());
        }
        assert!(signed(&given("note.json"), "no", NOW).is_err());
    }

    #[test]
    fn a_stranger_is_turned_away_before_anything_is_fetched() {
        let m = given("note.json");
        let not = |k: &str, v: &str| {
            let mut m = m.clone();
            m[k] = v.into();
            check(&m, TOPIC, "us-east-1", NOW).unwrap_err()
        };
        for url in ["http://sns.us-east-1.amazonaws.com/c.pem", "https://sns.us-east-1.amazonaws.com.evil.example/c.pem", "https://sns.us-east-1.amazonaws.com@evil.example/", "https://bucket.s3.amazonaws.com/c.pem", "https://sns.eu-west-1.amazonaws.com/c.pem", "https://sns.us-east-1.amazonaws.com/?Action=X&A=/SimpleNotificationService-1.pem", "https://sns.us-east-1.amazonaws.com/c.pem"] {
            assert_eq!(not("SigningCertURL", url), "the certificate isn't at Amazon");
        }
        assert_eq!(not("TopicArn", "arn:aws:sns:us-east-1:123456789012:other"), "not a topic of ours");
        assert_eq!(not("SignatureVersion", "1"), "set the topic's SignatureVersion to 2");
        assert_eq!(not("Timestamp", "2026-12-24T07:16:35.999Z"), "too old");
        assert_eq!(not("Timestamp", "9"), "too old");
        let mut none = m.clone();
        none["TopicArn"] = "".into();
        assert_eq!(check(&none, "", "us-east-1", NOW), Err("not a topic of ours"));
    }
}

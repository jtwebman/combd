//! AWS's signature on a request (Signature Version 4), for SQS.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub struct Keys {
    pub id: String,
    pub secret: String,
    pub region: String,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    Hmac::<Sha256>::new_from_slice(key).unwrap().chain_update(text).finalize().into_bytes().to_vec()
}

/// The headers for a `POST /` to SQS on `host`, doing `action`, at `now`.
pub fn headers(keys: &Keys, host: &str, action: &str, body: &str, now: i64) -> Vec<(&'static str, String)> {
    let date = format!("{}Z", &crate::iso(now).replace(['-', ':'], "")[..15]);
    let (kind, target) = ("application/x-amz-json-1.0", format!("AmazonSQS.{action}"));
    let names = "content-type;host;x-amz-date;x-amz-target";
    let request = format!("POST\n/\n\ncontent-type:{kind}\nhost:{host}\nx-amz-date:{date}\nx-amz-target:{target}\n\n{names}\n{}", hex(&Sha256::digest(body)));
    let scope = format!("{}/{}/sqs/aws4_request", &date[..8], keys.region);
    let text = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hex(&Sha256::digest(request)));
    let key = [&keys.region, "sqs", "aws4_request"].iter().fold(hmac(format!("AWS4{}", keys.secret).as_bytes(), &date[..8]), |k, part| hmac(&k, part));
    let auth = format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}", keys.id, hex(&hmac(&key, &text)));
    vec![("content-type", kind.into()), ("x-amz-date", date), ("x-amz-target", target), ("authorization", auth)]
}

/// The same request as curl's `--aws-sigv4` signed it.
#[test]
fn it_signs_as_curl_does() {
    let keys = Keys { id: "AKIDEXAMPLE".into(), secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(), region: "us-east-1".into() };
    let h = headers(&keys, "127.0.0.1:18999", "ReceiveMessage", "{\"QueueUrl\":\"q\"}", 1_798_100_196_000);
    assert_eq!(h[1].1, "20261224T081636Z");
    assert!(h[3].1.ends_with("Signature=4361be7bc025d05bf8081e6281ee3a810e920c35c8541aac853d46f4c8b28797"), "{}", h[3].1);
}

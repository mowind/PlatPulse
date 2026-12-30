//! Structured redaction for diagnostics and logs.
//!
//! This helper is intentionally conservative: it removes values following
//! common credential/secret keys and masks cookie/authorization-like tokens.

use std::borrow::Cow;

use sha2::{Digest, Sha256};

pub fn redact_json_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(value) => serde_json::Value::String(redact_sensitive(value)),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(redact_json_value).collect())
        }
        serde_json::Value::Object(values) => serde_json::Value::Object(
            values
                .iter()
                .map(|(key, value)| {
                    let value = if sensitive_json_key(key) {
                        serde_json::Value::String("[REDACTED]".to_owned())
                    } else {
                        redact_json_value(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        value => value.clone(),
    }
}

/// Whether a structured log field *name* is itself a credential key, so its
/// value is replaced whatever its type (the log egress calls this per field).
pub fn is_sensitive_field(name: &str) -> bool {
    sensitive_json_key(name)
}

fn sensitive_normalized_key(normalized: &str) -> bool {
    matches!(
        normalized,
        "cookie" | "setcookie" | "csrf" | "authorization" | "rpcurl" | "rpcendpoint" | "key"
    ) || normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("passwordhash")
        || normalized.ends_with("passwd")
        || normalized.ends_with("passphrase")
        || normalized.ends_with("credential")
        || normalized.ends_with("credentialdigest")
        || normalized.ends_with("tokendigest")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("secretkey")
        || normalized.ends_with("signingkey")
        || normalized.ends_with("encryptionkey")
        || normalized.ends_with("masterkey")
        || normalized.ends_with("pepper")
}

fn sensitive_json_key(key: &str) -> bool {
    if key.len() <= 64 {
        let mut buf = [0u8; 64];
        let mut len = 0usize;
        for byte in key.bytes() {
            if byte.is_ascii_alphanumeric() {
                buf[len] = byte.to_ascii_lowercase();
                len += 1;
            }
        }
        // Every byte in `buf[..len]` is ASCII alphanumeric.
        if let Ok(normalized) = std::str::from_utf8(&buf[..len]) {
            return sensitive_normalized_key(normalized);
        }
    }
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect::<String>();
    sensitive_normalized_key(&normalized)
}

const REDACTED_PEER_PREFIX: &str = "[REDACTED_PEER_";

/// Truncate `input` to at most `max_bytes` bytes without splitting a UTF-8
/// code point.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Redact sensitive material and clamp the result to `max_bytes` on a UTF-8
/// character boundary so redaction expansion never overflows bounded columns.
pub fn redact_sensitive_bounded(input: &str, max_bytes: usize) -> String {
    let mut redacted = redact_sensitive(input);
    let len = truncate_utf8_bytes(&redacted, max_bytes).len();
    redacted.truncate(len);
    redacted
}

/// Redact a Peer identity without collapsing distinct untrusted identities.
///
/// Plain Peer IDs remain readable for diagnostics; identities that contain
/// sensitive material or share the redacted prefix receive a deterministic,
/// non-reversible fingerprint so current-state primary keys and presence
/// comparisons cannot collide.
pub fn redact_peer_identity_cow(input: &str) -> Cow<'_, str> {
    if !input.is_empty() && input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Cow::Borrowed(input);
    }
    let redacted = redact_sensitive_cow(input);
    if redacted.as_ref() == input && !input.starts_with(REDACTED_PEER_PREFIX) {
        return Cow::Borrowed(input);
    }
    let digest = format!("{:x}", Sha256::digest(input.as_bytes()));
    Cow::Owned(format!("{REDACTED_PEER_PREFIX}{}]", &digest[..32]))
}

pub fn redact_peer_identity(input: &str) -> String {
    redact_peer_identity_cow(input).into_owned()
}

fn redact_sensitive_cow(input: &str) -> Cow<'_, str> {
    let creds = redact_credentials_cow(input);
    match creds {
        Cow::Borrowed(text) => redact_ip_literals(text),
        Cow::Owned(text) => match redact_ip_literals(&text) {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(redacted) => Cow::Owned(redacted),
        },
    }
}

fn redact_credentials_cow(input: &str) -> Cow<'_, str> {
    let auth_masked = redact_auth_scheme_tokens(input);
    let keyed_masked = match auth_masked {
        Cow::Borrowed(text) => redact_sensitive_key_values(text),
        Cow::Owned(text) => match redact_sensitive_key_values(&text) {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(out) => Cow::Owned(out),
        },
    };
    match keyed_masked {
        Cow::Borrowed(text) => redact_url_credentials(text),
        Cow::Owned(text) => match redact_url_credentials(&text) {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(out) => Cow::Owned(out),
        },
    }
}

pub fn redact_sensitive(input: &str) -> String {
    redact_sensitive_cow(input).into_owned()
}

/// Remove keyed secrets and URL userinfo but keep IP literals. Only for
/// operator-supplied configuration such as the listen address.
pub fn redact_credentials(input: &str) -> String {
    redact_credentials_cow(input).into_owned()
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < start + needle.len() {
        return None;
    }
    let last = haystack.len() - needle.len();
    for pos in start..=last {
        if haystack[pos].eq_ignore_ascii_case(&needle[0])
            && haystack[pos..pos + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(pos);
        }
    }
    None
}

/// Mask the credential that follows an HTTP auth scheme word
/// (`Bearer <token>`, `Basic <b64>`). Keyed redaction stops at the first space,
/// so `authorization=Bearer abc` would otherwise keep `abc`.
fn redact_auth_scheme_tokens(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut output: Option<String> = None;
    let mut cursor = 0;
    let mut search = 0;
    loop {
        let next = [b"bearer ".as_slice(), b"basic ".as_slice()]
            .iter()
            .filter_map(|scheme| {
                find_ascii_case_insensitive(bytes, scheme, search).map(|at| (at, scheme.len()))
            })
            .min_by_key(|(at, _)| *at);
        let Some((start, scheme_len)) = next else {
            break;
        };
        // Only a scheme in header position counts: at the start, or after
        // `=`, `:` or a quote. Prose such as "basic auth" is left alone.
        let header_position = input[..start]
            .trim_end_matches(' ')
            .as_bytes()
            .last()
            .is_none_or(|byte| matches!(byte, b'=' | b':' | b'"' | b'\''));
        if !header_position {
            search = start + scheme_len;
            continue;
        }
        let mut token_start = start + scheme_len;
        while token_start < bytes.len() && bytes[token_start] == b' ' {
            token_start += 1;
        }
        let mut token_end = token_start;
        while token_end < bytes.len()
            && !matches!(
                bytes[token_end],
                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'"' | b'}' | b'&'
            )
        {
            token_end += 1;
        }
        let token = &input[token_start..token_end];
        // `Basic` carries base64 credentials; prose such as "Basic config"
        // is not one, so only a base64-shaped token of credential length is.
        let credential_shaped = scheme_len != "basic ".len()
            || (token.len() >= 8
                && token.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
                }));
        if !token.is_empty() && token != "[REDACTED]" && credential_shaped {
            let buf = output.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[cursor..token_start]);
            buf.push_str("[REDACTED]");
            cursor = token_end;
        }
        search = token_end.max(start + scheme_len);
    }
    match output {
        Some(mut buf) => {
            buf.push_str(&input[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn redact_url_credentials(input: &str) -> Cow<'_, str> {
    if !input.contains("://") {
        return Cow::Borrowed(input);
    }
    let mut output: Option<String> = None;
    let mut cursor = 0;
    let mut search = 0;
    while let Some(relative) = input[search..].find("://") {
        let scheme_end = search + relative;
        let authority_start = scheme_end + 3;
        let authority_end = input[authority_start..]
            .find(['/', '?', '#', ' ', '\n', '\r', '\t'])
            .map(|offset| authority_start + offset)
            .unwrap_or(input.len());
        // The last '@' ends the userinfo: a password may itself contain '@'.
        if let Some(at_relative) = input[authority_start..authority_end].rfind('@') {
            let at = authority_start + at_relative;
            let buf = output.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[cursor..authority_start]);
            buf.push_str("[REDACTED]@");
            cursor = at + 1;
        }
        search = authority_end;
    }
    match output {
        Some(mut buf) => {
            buf.push_str(&input[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn is_ip_candidate(byte: u8) -> bool {
    byte.is_ascii_hexdigit() || matches!(byte, b'.' | b':' | b'%')
}

/// The longest textual IPv4/IPv6 literal is 45 bytes
/// (`0000:0000:0000:0000:0000:ffff:255.255.255.255`); nothing longer can
/// parse as an address, so the prefix search never needs to look further.
const MAX_IP_LITERAL_LEN: usize = 45;

fn redact_ip_literals(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut output: Option<String> = None;
    let mut cursor = 0;
    let mut index = 0;
    while index < bytes.len() {
        if !is_ip_candidate(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        // A valid IPv4 literal has at least 3 dots and a valid IPv6 literal
        // has at least 2 colons. Runs without either (hex hashes, version
        // strings like "1.4.0") cannot contain an IP literal and are skipped
        // without calling IpAddr::parse.
        let mut dot_count = 0usize;
        let mut colon_count = 0usize;
        while index < bytes.len() && is_ip_candidate(bytes[index]) {
            match bytes[index] {
                b'.' => dot_count += 1,
                b':' => colon_count += 1,
                _ => {}
            }
            index += 1;
        }
        if dot_count < 3 && colon_count < 2 {
            continue;
        }
        let run_end = index;
        // An IP literal may still start part-way into the run (for example
        // adjacent to an alphanumeric prefix), so try each byte; the bounded
        // prefix length keeps the search linear in the run length.
        let mut scan = start;
        while scan < run_end {
            if let Some(ip_len) = parse_ip_prefix(&input[scan..run_end]) {
                let buf = output.get_or_insert_with(|| String::with_capacity(input.len()));
                buf.push_str(&input[cursor..scan]);
                buf.push_str("[REDACTED_IP]");
                cursor = scan + ip_len;
                scan = cursor;
            } else {
                scan += 1;
            }
        }
    }
    match output {
        Some(mut buf) => {
            buf.push_str(&input[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

// Test-only count of IP prefix parse attempts. The redaction path runs over
// every stored text value on each backup, so an unbounded attempt count is a
// performance regression even when the output is correct.
#[cfg(test)]
thread_local! {
    static IP_PARSE_ATTEMPTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn parse_ip_prefix(candidate: &str) -> Option<usize> {
    #[cfg(test)]
    IP_PARSE_ATTEMPTS.with(|count| count.set(count.get() + 1));
    let max_end = candidate.len().min(MAX_IP_LITERAL_LEN);
    for end in (1..=max_end).rev() {
        let prefix = &candidate[..end];
        let address = prefix.split('%').next().unwrap_or(prefix);
        if address.parse::<std::net::IpAddr>().is_ok() {
            return Some(address.len());
        }
    }
    None
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn redact_sensitive_key_values(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut output: Option<String> = None;
    let mut cursor = 0;
    let mut index = 0;
    while index < bytes.len() {
        if !is_word_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_word_byte(bytes[index]) {
            index += 1;
        }
        let key_end = index;
        if !sensitive_json_key(&input[start..key_end]) {
            continue;
        }

        let mut value_start = key_end;
        if bytes.get(value_start) == Some(&b'"') {
            value_start += 1;
        }
        let whitespace_start = value_start;
        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        let has_whitespace = value_start > whitespace_start;
        let has_separator = bytes
            .get(value_start)
            .is_some_and(|byte| matches!(byte, b'=' | b':'));
        if has_separator {
            value_start += 1;
            while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
                value_start += 1;
            }
        } else if !has_whitespace
            || bytes
                .get(value_start)
                .is_none_or(|byte| matches!(byte, b'"' | b',' | b'}' | b'&'))
        {
            continue;
        }

        let quoted = bytes.get(value_start) == Some(&b'"');
        let value_end = if quoted {
            let content_start = value_start + 1;
            input[content_start..]
                .find('"')
                .map(|offset| content_start + offset + 1)
                .unwrap_or(bytes.len())
        } else {
            let mut end = value_start;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b',' | b'}' | b'&' | b'\n' | b'\r' | b'"'
                )
            {
                end += 1;
            }
            end
        };
        if value_end <= value_start {
            continue;
        }
        let buf = output.get_or_insert_with(|| String::with_capacity(input.len()));
        buf.push_str(&input[cursor..value_start]);
        if quoted {
            buf.push_str("\"[REDACTED]\"");
        } else {
            buf.push_str("[REDACTED]");
        }
        cursor = value_end;
        index = value_end;
    }
    match output {
        Some(mut buf) => {
            buf.push_str(&input[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::{
        REDACTED_PEER_PREFIX, redact_json_value, redact_peer_identity, redact_peer_identity_cow,
        redact_sensitive, redact_sensitive_bounded, truncate_utf8_bytes,
    };

    #[test]
    fn truncate_utf8_bytes_respects_code_point_boundaries() {
        let text = "a界b"; // 1 + 3 + 1 = 5 bytes
        assert_eq!(truncate_utf8_bytes(text, 0), "");
        assert_eq!(truncate_utf8_bytes(text, 1), "a");
        assert_eq!(truncate_utf8_bytes(text, 2), "a");
        assert_eq!(truncate_utf8_bytes(text, 3), "a");
        assert_eq!(truncate_utf8_bytes(text, 4), "a界");
        assert_eq!(truncate_utf8_bytes(text, 10), "a界b");
    }

    #[test]
    fn redact_sensitive_bounded_clamps_redaction_expansion() {
        let mut input = "节点".to_owned();
        while input.len() + 6 <= 128 {
            input.push_str("1.1.1.1 ");
        }
        let bounded = redact_sensitive_bounded(&input, 128);
        assert!(bounded.len() <= 128);
        assert!(bounded.contains("[REDACTED_IP]"));
        assert!(!bounded.contains("1.1.1.1"));
    }

    #[test]
    fn redacts_peer_identities_without_collisions() {
        let first = redact_peer_identity("8.8.8.8");
        let second = redact_peer_identity("1.1.1.1");
        assert_ne!(first, second);
        assert!(!first.contains("8.8.8.8"));
        assert!(!second.contains("1.1.1.1"));
        assert_eq!(redact_peer_identity("peer-a"), "peer-a");

        // A peer literally claiming the redacted token of another peer must
        // stay distinct from that redacted peer.
        let spoofed = redact_peer_identity(&first);
        assert_ne!(first, spoofed);
    }
    #[test]
    fn redacts_report_credentials_tokens_cookies_csrf_and_rpc_secrets() {
        let input = r#"report_body={"credential":"pp_agent_secret","token":"enroll-x","cookie":"sid=abc","csrf":"csrf-x","rpc_url":"wss://node/?secret=rpc"} password=pass key=private"#;
        let redacted = redact_sensitive(input);
        for secret in [
            "pp_agent_secret",
            "enroll-x",
            "sid=abc",
            "csrf-x",
            "wss://node",
            "secret=rpc",
            "=pass",
            "private",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains("password=[REDACTED]"), "{redacted}");
        assert!(redacted.contains("key=[REDACTED]"), "{redacted}");
        assert!(redacted.matches("[REDACTED]").count() >= 5);
    }

    #[test]
    fn redacts_the_token_after_an_auth_scheme() {
        let redacted = redact_sensitive(
            "authorization=Bearer abc.def Authorization: Basic dXNlcjpw basic auth",
        );
        assert!(!redacted.contains("abc.def"), "{redacted}");
        assert!(
            redacted.ends_with("basic auth"),
            "prose is untouched: {redacted}"
        );
        let prose = redact_sensitive("reason: Basic config");
        assert_eq!(prose, "reason: Basic config");
        assert!(!redacted.contains("dXNlcjpw"), "{redacted}");
    }

    #[test]
    fn redacts_camel_case_credential_keys() {
        let value = serde_json::json!({
            "accessToken": "access-secret",
            "apiKey": "api-secret",
            "rpcEndpoint": "wss://user:secret@203.0.113.7:443",
        });
        let redacted = redact_json_value(&value);
        assert_eq!(redacted["accessToken"], "[REDACTED]");
        assert_eq!(redacted["apiKey"], "[REDACTED]");
        assert_eq!(redacted["rpcEndpoint"], "[REDACTED]");
        let text = redact_sensitive("accessToken=access-secret apiKey=api-secret");
        assert!(!text.contains("access-secret"));
        assert!(!text.contains("api-secret"));
    }

    #[test]
    fn redacts_unkeyed_ipv4_and_ipv6_literals() {
        let redacted =
            redact_sensitive("peer=203.0.113.7 endpoint=127.0.0.1:8080 v6=[2001:db8::7]:443");
        assert!(!redacted.contains("203.0.113.7"));
        assert!(!redacted.contains("127.0.0.1"));
        assert!(!redacted.contains("2001:db8::7"));
        assert!(redacted.contains("[REDACTED_IP]"));
    }
    /// An IP literal can sit inside a longer run of candidate bytes (for
    /// example directly after an alphanumeric prefix), so the hex fast-skip
    /// must still mask it.
    #[test]
    fn still_masks_an_ip_inside_a_longer_candidate_run() {
        let redacted = redact_sensitive("abc203.0.113.7 fe80::1%eth0 encoded=0x1234");
        assert!(!redacted.contains("203.0.113.7"));
        assert!(!redacted.contains("fe80::1"));
        assert!(redacted.contains("[REDACTED_IP]"));
    }

    #[test]
    fn redacts_sentence_final_and_space_separated_secrets_without_overmatching_keys() {
        let redacted = redact_sensitive(
            "peer 203.0.113.7. credential abc123 password hunter2 networkKey=stable",
        );
        assert!(!redacted.contains("203.0.113.7"));
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("hunter2"));
        assert!(redacted.contains("networkKey=stable"));
    }
    #[test]
    fn redacts_json_values_without_breaking_json_shape() {
        let value = serde_json::json!({
            "rpc_url": "wss://203.0.113.7/?token=secret",
            "message": "peer 198.51.100.4 failed",
        });
        let redacted = redact_json_value(&value);
        assert!(
            !redacted["rpc_url"]
                .as_str()
                .unwrap()
                .contains("203.0.113.7")
        );
        assert!(
            !redacted["message"]
                .as_str()
                .unwrap()
                .contains("198.51.100.4")
        );
    }
    #[test]
    fn redacts_url_userinfo_and_enode_values() {
        let redacted = redact_sensitive(
            "RPC failed at wss://user:password@203.0.113.7:443 and enode://pubkey@198.51.100.4:30303",
        );
        assert!(!redacted.contains("user:password"));
        let at_in_password = redact_sensitive("wss://user:p@ss@node.example/ws");
        assert_eq!(at_in_password, "wss://[REDACTED]@node.example/ws");
        assert!(!redacted.contains("203.0.113.7"));
        assert!(!redacted.contains("198.51.100.4"));
    }

    #[test]
    fn leaves_non_sensitive_context_and_masks_raw_stack_values_when_keyed() {
        let redacted = redact_sensitive("error=invalid_report stack=panic at src/lib.rs:1");
        assert!(redacted.contains("error=invalid_report"));
        assert!(redacted.contains("stack=panic"));
    }

    /// Block hashes and other long hex runs are the bulk of stored text. They
    /// can never be IP literals, so redaction must not attempt to parse them:
    /// the old every-prefix scan cost ~55 microseconds per 66-character hash
    /// and pinned a core for the whole backup.
    #[test]
    fn hex_only_runs_do_not_attempt_ip_parsing() {
        let input = format!("0x{}", "a1b2c3d4".repeat(8));
        super::IP_PARSE_ATTEMPTS.with(|count| count.set(0));
        let redacted = redact_sensitive(&input);
        assert_eq!(redacted, input, "a hex hash is not an IP literal");
        assert_eq!(
            super::IP_PARSE_ATTEMPTS.with(std::cell::Cell::get),
            0,
            "hex-only runs must be skipped without any IpAddr parse attempt"
        );
    }

    #[test]
    fn redacts_underscored_compound_secret_keys_without_overredacting_identifiers() {
        let text = redact_sensitive(
            "bot_token=12345:secret-bot enrollment_token=pp_enroll_x recovery_token=pp_recover_y webhook_secret=whsec_123 signing_key=sk_123 server_pepper=pepper-secret-val token_id=tid-1 network_key=platon-mainnet subject_key=node-1",
        );
        for leaked in [
            "12345:secret-bot",
            "pp_enroll_x",
            "pp_recover_y",
            "whsec_123",
            "sk_123",
            "pepper-secret-val",
        ] {
            assert!(!text.contains(leaked), "leaked {leaked}: {text}");
        }
        assert!(text.contains("token_id=tid-1"), "{text}");
        assert!(text.contains("network_key=platon-mainnet"), "{text}");
        assert!(text.contains("subject_key=node-1"), "{text}");

        let json_val = serde_json::json!({
            "telegram_bot_token": "tg-secret",
            "enrollment_token": "en-secret",
            "token_id": "tid-1",
            "network_key": "platon-mainnet"
        });
        let redacted_json = redact_json_value(&json_val);
        assert_eq!(redacted_json["telegram_bot_token"], "[REDACTED]");
        assert_eq!(redacted_json["enrollment_token"], "[REDACTED]");
        assert_eq!(redacted_json["token_id"], "tid-1");
        assert_eq!(redacted_json["network_key"], "platon-mainnet");
    }

    #[test]
    fn skips_ip_parsing_for_version_strings_and_hex_peer_ids() {
        super::IP_PARSE_ATTEMPTS.with(|c| c.set(0));
        let version = "PlatON/v1.4.0/linux-amd64";
        let peer_id = "0".repeat(128);
        assert_eq!(redact_sensitive(version), version);
        assert_eq!(redact_peer_identity(&peer_id), peer_id);
        let attempts = super::IP_PARSE_ATTEMPTS.with(std::cell::Cell::get);
        assert_eq!(
            attempts, 0,
            "version strings and hex IDs must not invoke IpAddr::parse"
        );
        assert_eq!(
            redact_sensitive("peer at 203.0.113.5"),
            "peer at [REDACTED_IP]"
        );
        assert_eq!(redact_sensitive("peer at ::1"), "peer at [REDACTED_IP]");
        assert_eq!(
            redact_sensitive("Authorization: Bearer secret-tok"),
            "Authorization: [REDACTED] [REDACTED]"
        );
        assert_eq!(
            redact_sensitive("https://user:pass@example.com/path"),
            "https://[REDACTED]@example.com/path"
        );
    }

    #[test]
    fn redact_peer_identity_cow_borrows_hex_ids_without_allocation() {
        let hex_id = "abcdef0123456789".repeat(8);
        assert!(matches!(
            redact_peer_identity_cow(&hex_id),
            Cow::Borrowed(borrowed) if borrowed == hex_id
        ));
        let sensitive = "Bearer super-secret-token";
        let redacted = redact_peer_identity_cow(sensitive);
        assert!(matches!(redacted, Cow::Owned(_)));
        assert!(redacted.starts_with(REDACTED_PEER_PREFIX));
    }
}

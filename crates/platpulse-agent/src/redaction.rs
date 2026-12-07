//! Agent-side structured redaction for diagnostics.

pub fn redact_sensitive(input: &str) -> String {
    let value = redact_auth_scheme_tokens(input);
    let value = redact_key_values(&value);
    redact_url_userinfo(&value)
}

/// Mask the credential that follows an HTTP auth scheme word
/// (`Bearer <token>`, `Basic <b64>`). Keyed redaction stops at the first space,
/// so `authorization=Bearer abc` would otherwise keep `abc`.
fn redact_auth_scheme_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut search = 0;
    loop {
        let next = ["bearer ", "basic "]
            .iter()
            .filter_map(|scheme| {
                lower[search..]
                    .find(scheme)
                    .map(|at| (search + at, scheme.len()))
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
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b','
                    | b'"'
                    | b'\''
                    | b'}'
                    | b'&'
                    | b';'
                    | b']'
                    | b')'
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
            output.push_str(&input[cursor..token_start]);
            output.push_str("[REDACTED]");
            cursor = token_end;
        }
        search = token_end.max(start + scheme_len);
    }
    output.push_str(&input[cursor..]);
    output
}

/// Whether a structured log field *name* is a credential key, so the log
/// egress replaces its value whatever its type.
pub fn is_sensitive_field(name: &str) -> bool {
    let normalized = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect::<String>();
    matches!(
        normalized.as_str(),
        "cookie" | "setcookie" | "csrf" | "authorization" | "rpcurl" | "rpcendpoint" | "key"
    ) || normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("passphrase")
        || normalized.ends_with("credential")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("secretkey")
        || normalized.ends_with("signingkey")
}

/// Mask the userinfo of every URL (`wss://user:pass@host` -> `wss://[REDACTED]@host`):
/// an operator may embed RPC or proxy credentials in an endpoint.
fn redact_url_userinfo(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut search = 0;
    while let Some(relative) = input[search..].find("://") {
        let authority_start = search + relative + 3;
        let authority_end = input[authority_start..]
            .find(['/', '?', '#', ' ', '\n', '\r', '\t', '"', '\''])
            .map(|offset| authority_start + offset)
            .unwrap_or(input.len());
        if let Some(at) = input[authority_start..authority_end].rfind('@') {
            output.push_str(&input[cursor..authority_start]);
            output.push_str("[REDACTED]@");
            cursor = authority_start + at + 1;
        }
        search = authority_end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn redact_key_values(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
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
        if !is_sensitive_field(&input[start..key_end]) {
            continue;
        }

        let mut sep = key_end;
        // Support JSON double-quoted keys (`"token": ...`) and single-quoted keys (`'token': ...`).
        if start > 0
            && matches!(bytes[start - 1], b'"' | b'\'')
            && bytes.get(sep) == Some(&bytes[start - 1])
        {
            sep += 1;
        }
        while sep < bytes.len() && bytes[sep].is_ascii_whitespace() {
            sep += 1;
        }
        if sep >= bytes.len() || !matches!(bytes[sep], b'=' | b':') {
            continue;
        }

        let mut value_start = sep + 1;
        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        if value_start >= bytes.len() {
            continue;
        }

        let quote = bytes
            .get(value_start)
            .copied()
            .filter(|b| matches!(b, b'"' | b'\''));
        let value_end = if let Some(q) = quote {
            let mut end = value_start + 1;
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end = (end + 2).min(bytes.len());
                    continue;
                }
                if bytes[end] == q {
                    end += 1;
                    break;
                }
                end += 1;
            }
            end
        } else {
            let mut end = value_start;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']' | b'&' | b';' | b'"' | b'\''
                )
            {
                end += 1;
            }
            end
        };
        if value_end <= value_start {
            continue;
        }
        out.push_str(&input[cursor..value_start]);
        match quote {
            Some(b'"') => out.push_str("\"[REDACTED]\""),
            Some(b'\'') => out.push_str("'[REDACTED]'"),
            _ => out.push_str("[REDACTED]"),
        }
        cursor = value_end;
        index = value_end;
    }
    out.push_str(&input[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn masks_url_userinfo_but_keeps_the_host() {
        let result =
            super::redact_sensitive("dial wss://user:p@ss@node:8546/ws and http://plain:80");
        assert_eq!(
            result,
            "dial wss://[REDACTED]@node:8546/ws and http://plain:80"
        );
    }

    #[test]
    fn redacts_transport_credentials_and_tokens() {
        let result = super::redact_sensitive("credential=abc token=xyz rpc_url=wss://x?secret=y");
        assert!(!result.contains("abc"));
        assert!(!result.contains("xyz"));
        assert!(!result.contains("wss://x"));
    }

    #[test]
    fn redacts_json_quoted_keys_single_quoted_values_and_single_quoted_auth_headers() {
        let json = r#"{"token": "top-secret", "password": "a\"b", "ok": 1}"#;
        let redacted_json = super::redact_sensitive(json);
        assert!(!redacted_json.contains("top-secret"), "{redacted_json}");
        assert!(!redacted_json.contains(r#"a\"b"#), "{redacted_json}");
        assert!(
            redacted_json.contains(r#""token": "[REDACTED]""#),
            "{redacted_json}"
        );
        assert!(
            redacted_json.contains(r#""password": "[REDACTED]""#),
            "{redacted_json}"
        );
        assert!(redacted_json.contains(r#""ok": 1"#), "{redacted_json}");

        let single_quoted = "{'token': 'sq-secret', 'secret': 'my secret'} token='other secret'";
        let redacted_sq = super::redact_sensitive(single_quoted);
        assert!(!redacted_sq.contains("sq-secret"), "{redacted_sq}");
        assert!(!redacted_sq.contains("my secret"), "{redacted_sq}");
        assert!(!redacted_sq.contains("other secret"), "{redacted_sq}");

        let auth = "Authorization: 'Basic dXNlcjpwYXNz' 'Basic dXNlcjpwYXNz' 'Bearer tok-123' basic auth Basic config";
        let redacted_auth = super::redact_sensitive(auth);
        assert!(!redacted_auth.contains("dXNlcjpwYXNz"), "{redacted_auth}");
        assert!(!redacted_auth.contains("tok-123"), "{redacted_auth}");
        assert!(
            redacted_auth.ends_with("basic auth Basic config"),
            "{redacted_auth}"
        );

        let url_sq = "dial 'wss://user:pass@node:8546/ws'";
        let redacted_url = super::redact_sensitive(url_sq);
        assert!(!redacted_url.contains("user:pass"), "{redacted_url}");
        assert!(redacted_url.contains("node:8546/ws'"), "{redacted_url}");

        let camel = r#"accessToken="act-1" rpcEndpoint="wss://host/ws""#;
        let redacted_camel = super::redact_sensitive(camel);
        assert!(!redacted_camel.contains("act-1"), "{redacted_camel}");
        assert!(
            !redacted_camel.contains("wss://host/ws"),
            "{redacted_camel}"
        );

        let hyphenated = r#"{"api-key": "k-secret", "x-auth-token": "t-secret"}"#;
        let redacted_hyphenated = super::redact_sensitive(hyphenated);
        assert!(
            !redacted_hyphenated.contains("k-secret"),
            "{redacted_hyphenated}"
        );
        assert!(
            !redacted_hyphenated.contains("t-secret"),
            "{redacted_hyphenated}"
        );
        assert!(
            redacted_hyphenated.contains(r#""api-key": "[REDACTED]""#),
            "{redacted_hyphenated}"
        );
    }
}

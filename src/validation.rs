use std::net::IpAddr;
use zcash_address::ZcashAddress;
use zcash_protocol::PoolType;

pub struct ValidationError {
    pub field: String,
    pub message: String,
}

impl ValidationError {
    pub fn too_long(field: &str, max: usize) -> Self {
        Self {
            field: field.to_string(),
            message: format!("{} must be at most {} characters", field, max),
        }
    }

    pub fn invalid(field: &str, reason: &str) -> Self {
        Self {
            field: field.to_string(),
            message: format!("{}: {}", field, reason),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.message,
            "field": self.field,
        })
    }
}

pub fn validate_length(field: &str, value: &str, max: usize) -> Result<(), ValidationError> {
    if value.len() > max {
        return Err(ValidationError::too_long(field, max));
    }
    Ok(())
}

pub fn validate_optional_length(
    field: &str,
    value: &Option<String>,
    max: usize,
) -> Result<(), ValidationError> {
    if let Some(v) = value {
        validate_length(field, v, max)?;
    }
    Ok(())
}

pub fn validate_url_protocol(
    field: &str,
    url: &str,
    allow_http: bool,
) -> Result<(), ValidationError> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if allow_http && url.starts_with("http://") {
        return Ok(());
    }
    let msg = if allow_http {
        "must start with http:// or https://"
    } else {
        "must start with https://"
    };
    Err(ValidationError::invalid(field, msg))
}

const ALLOWED_IMAGE_POSITIONS: &[&str] = &["center top", "center center", "center bottom"];

pub fn validate_image_position(field: &str, value: &str) -> Result<(), ValidationError> {
    if ALLOWED_IMAGE_POSITIONS.contains(&value) {
        Ok(())
    } else {
        Err(ValidationError::invalid(
            field,
            "must be one of: center top, center center, center bottom",
        ))
    }
}

pub fn validate_email_format(field: &str, email: &str) -> Result<(), ValidationError> {
    validate_length(field, email, 254)?;

    let parts: Vec<&str> = email.splitn(2, '@').collect();
    if parts.len() != 2 {
        return Err(ValidationError::invalid(field, "must contain @"));
    }
    let (local, domain) = (parts[0], parts[1]);

    if local.is_empty() || local.len() > 64 {
        return Err(ValidationError::invalid(field, "invalid local part"));
    }
    if domain.is_empty() || !domain.contains('.') {
        return Err(ValidationError::invalid(field, "invalid domain"));
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return Err(ValidationError::invalid(field, "invalid domain"));
    }

    Ok(())
}

pub fn validate_webhook_url(
    field: &str,
    url_str: &str,
    is_testnet: bool,
) -> Result<(), ValidationError> {
    validate_length(field, url_str, 2000)?;

    if is_testnet {
        if !url_str.starts_with("https://") && !url_str.starts_with("http://") {
            return Err(ValidationError::invalid(
                field,
                "must start with http:// or https://",
            ));
        }
    } else if !url_str.starts_with("https://") {
        return Err(ValidationError::invalid(
            field,
            "must start with https:// in production",
        ));
    }

    let parsed =
        url::Url::parse(url_str).map_err(|_| ValidationError::invalid(field, "invalid URL"))?;

    let host = match parsed.host_str() {
        Some(h) => h.to_string(),
        None => return Err(ValidationError::invalid(field, "missing hostname")),
    };

    if parsed.username() != "" || parsed.password().is_some() {
        return Err(ValidationError::invalid(
            field,
            "URL must not contain credentials",
        ));
    }

    if is_private_host(&host) {
        return Err(ValidationError::invalid(
            field,
            "internal/private addresses are not allowed",
        ));
    }

    Ok(())
}

/// Validates that a viewing key (UFVK or UIVK) matches the server's network.
pub fn validate_viewing_key_network(
    field: &str,
    key: &str,
    is_testnet: bool,
) -> Result<(), ValidationError> {
    let is_testnet_key = key.starts_with("uviewtest") || key.starts_with("uivktest");
    let is_mainnet_key = (key.starts_with("uview") && !key.starts_with("uviewtest"))
        || (key.starts_with("uivk") && !key.starts_with("uivktest"));

    if is_testnet {
        if !is_testnet_key {
            return Err(ValidationError::invalid(
                field,
                "this server is running on testnet — please use a testnet viewing key (uviewtest... or uivktest...)",
            ));
        }
    } else {
        if is_testnet_key {
            return Err(ValidationError::invalid(
                field,
                "this server is running on mainnet — please use a mainnet viewing key (uview1... or uivk1...)",
            ));
        }
        if !is_mainnet_key {
            return Err(ValidationError::invalid(
                field,
                "must be a valid Zcash viewing key (uview... or uivk... prefix)",
            ));
        }
    }
    Ok(())
}

/// Validates an address we will be asked to send ZEC to, such as a refund address.
/// Sapling has been closed to deposits since NU8, so an address that can only receive
/// there is refused, including a unified address with no other usable receiver.
pub fn validate_zcash_address(field: &str, addr: &str) -> Result<(), ValidationError> {
    validate_length(field, addr, 500)?;

    let parsed = ZcashAddress::try_from_encoded(addr).map_err(|_| {
        ValidationError::invalid(
            field,
            "must be a valid Zcash address (failed checksum/encoding validation)",
        )
    })?;

    let open = [PoolType::TRANSPARENT, PoolType::ORCHARD, PoolType::IRONWOOD];
    if parsed.can_receive_as(PoolType::SAPLING) && !open.iter().any(|p| parsed.can_receive_as(*p)) {
        return Err(ValidationError::invalid(
            field,
            "Sapling-only addresses can no longer receive ZEC. Use a unified (u1) address \
             with an Orchard receiver, or a transparent (t1) address",
        ));
    }

    Ok(())
}

fn is_private_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }

    // url::Url keeps the brackets around an IPv6 host.
    let literal = lower.trim_start_matches('[').trim_end_matches(']');
    literal.parse::<IpAddr>().is_ok_and(|ip| is_private_ip(&ip))
}

/// True for every address that is not an ordinary public one.
pub fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (b & 0xc0) == 64) // carrier-grade NAT (100.64.0.0/10)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18) // benchmarking (198.18.0.0/15)
        }
        IpAddr::V6(v6) => {
            // Only 2000::/3 is public. That leaves out loopback, unique-local,
            // link-local, multicast, NAT64 and IPv4-mapped (::ffff:127.0.0.1).
            // 6to4 (2002::/16) and Teredo (2001::/32) carry an IPv4 address.
            let s = v6.segments();
            (s[0] & 0xe000) != 0x2000 || s[0] == 0x2002 || (s[0] == 0x2001 && s[1] == 0)
        }
    }
}

/// The only HTTP client that may call a URL a merchant chose.
///
/// The host is resolved once, every address is checked, and the client is
/// pinned to those addresses, so a second DNS answer cannot point it inside.
/// Redirects are not followed: their target would skip these checks.
/// Fails closed if DNS resolution fails.
pub async fn webhook_client(url: &str) -> Result<reqwest::Client, String> {
    let parsed = url::Url::parse(url).map_err(|_| "invalid URL".to_string())?;
    let host = parsed.host_str().ok_or("missing hostname")?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("URL must use http or https".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain credentials".to_string());
    }
    if is_private_host(host) {
        return Err("webhook URL points to a private address".to_string());
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs: Vec<_> = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host(format!("{host}:{port}")),
    )
    .await
    .map_err(|_| "DNS resolution timed out".to_string())?
    .map_err(|e| format!("DNS resolution failed: {e}"))?
    .collect();
    if addrs.is_empty() {
        return Err("DNS resolved to no addresses".to_string());
    }
    if let Some(addr) = addrs.iter().find(|a| is_private_ip(&a.ip())) {
        return Err(format!("webhook URL resolves to private IP: {}", addr.ip()));
    }

    pinned_client(host, &addrs).map_err(|e| format!("HTTP client: {e}"))
}

fn pinned_client(host: &str, addrs: &[std::net::SocketAddr]) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("CipherPay/1.0")
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, addrs)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_length() {
        assert!(validate_length("name", "hello", 100).is_ok());
        assert!(validate_length("name", &"x".repeat(101), 100).is_err());
    }

    #[test]
    fn test_validate_email() {
        assert!(validate_email_format("email", "user@example.com").is_ok());
        assert!(validate_email_format("email", "user@sub.domain.com").is_ok());
        assert!(validate_email_format("email", "noatsign").is_err());
        assert!(validate_email_format("email", "@domain.com").is_err());
        assert!(validate_email_format("email", "user@").is_err());
        assert!(validate_email_format("email", "user@domain").is_err());
        assert!(validate_email_format("email", "user@.domain.com").is_err());
    }

    #[test]
    fn test_validate_webhook_url() {
        assert!(validate_webhook_url("url", "https://example.com/hook", false).is_ok());
        assert!(validate_webhook_url("url", "http://example.com/hook", false).is_err());
        assert!(validate_webhook_url("url", "http://example.com/hook", true).is_ok());
        assert!(validate_webhook_url("url", "https://localhost/hook", false).is_err());
        assert!(validate_webhook_url("url", "https://127.0.0.1/hook", false).is_err());
        assert!(validate_webhook_url("url", "https://192.168.1.1/hook", false).is_err());
        // userinfo bypass attempt
        assert!(validate_webhook_url("url", "https://evil@localhost/hook", false).is_err());
        assert!(validate_webhook_url("url", "https://user:pass@example.com/hook", false).is_err());
    }

    #[test]
    fn test_validate_viewing_key_network() {
        // Testnet: accept testnet UFVK and UIVK
        assert!(validate_viewing_key_network("key", "uviewtest1abc", true).is_ok());
        assert!(validate_viewing_key_network("key", "uivktest1abc", true).is_ok());
        assert!(validate_viewing_key_network("key", "uview1abc", true).is_err());
        assert!(validate_viewing_key_network("key", "uivk1abc", true).is_err());

        // Mainnet: accept mainnet UFVK and UIVK
        assert!(validate_viewing_key_network("key", "uview1abc", false).is_ok());
        assert!(validate_viewing_key_network("key", "uivk1abc", false).is_ok());
        assert!(validate_viewing_key_network("key", "uviewtest1abc", false).is_err());
        assert!(validate_viewing_key_network("key", "uivktest1abc", false).is_err());

        // Invalid prefix rejected on both
        assert!(validate_viewing_key_network("key", "garbage", true).is_err());
        assert!(validate_viewing_key_network("key", "garbage", false).is_err());
    }

    #[test]
    fn test_validate_zcash_address() {
        // Valid addresses should pass, invalid ones should fail
        assert!(validate_zcash_address("addr", "invalid123").is_err());
        assert!(validate_zcash_address("addr", "bc1qxyz").is_err());
        assert!(validate_zcash_address("addr", "u1abc123").is_err()); // invalid checksum
        assert!(validate_zcash_address("addr", "").is_err());
        // A properly encoded t-address would pass; we verify the crate rejects garbage
        assert!(validate_zcash_address("addr", "t1000000000000000000000000000000000").is_err());
    }

    #[test]
    fn sapling_only_addresses_are_refused() {
        use zcash_address::unified::{Address, Encoding, Receiver, Revision, Uitem};
        use zcash_address::ToAddress;
        use zcash_protocol::consensus::NetworkType;

        const RAW: [u8; 43] = [7; 43];
        let unified = |receivers: Vec<Receiver>| {
            let items = receivers.into_iter().map(Uitem::Data).collect();
            Address::try_from_items(Revision::R0, items)
                .unwrap()
                .encode(&NetworkType::Main)
        };
        for addr in [
            ZcashAddress::from_sapling(NetworkType::Main, RAW).encode(),
            ZcashAddress::from_sapling(NetworkType::Test, RAW).encode(),
            unified(vec![Receiver::Sapling(RAW)]),
        ] {
            let error = validate_zcash_address("refund_address", &addr).err().unwrap();
            assert!(error.message.contains("can no longer receive ZEC"), "{}", error.message);
        }
        for addr in [
            "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs".to_string(),
            unified(vec![Receiver::Orchard(RAW)]),
            unified(vec![Receiver::Sapling(RAW), Receiver::Orchard(RAW)]),
            unified(vec![Receiver::P2pkh([7; 20]), Receiver::Sapling(RAW)]),
        ] {
            assert!(validate_zcash_address("refund_address", &addr).is_ok(), "{addr}");
        }
    }

    #[test]
    fn test_validate_url_protocol() {
        assert!(validate_url_protocol("url", "https://example.com", false).is_ok());
        assert!(validate_url_protocol("url", "http://example.com", false).is_err());
        assert!(validate_url_protocol("url", "http://example.com", true).is_ok());
        assert!(validate_url_protocol("url", "javascript:alert(1)", false).is_err());
        assert!(validate_url_protocol("url", "javascript:alert(1)", true).is_err());
        assert!(validate_url_protocol("url", "data:text/html,<h1>hi</h1>", false).is_err());
        assert!(validate_url_protocol("url", "ftp://example.com", true).is_err());
    }

    #[test]
    fn test_validate_image_position() {
        assert!(validate_image_position("pos", "center top").is_ok());
        assert!(validate_image_position("pos", "center center").is_ok());
        assert!(validate_image_position("pos", "center bottom").is_ok());
        assert!(validate_image_position("pos", "left top").is_err());
        assert!(validate_image_position("pos", "expression(alert(1))").is_err());
        assert!(validate_image_position("pos", "").is_err());
    }

    #[test]
    fn private_addresses_in_every_spelling_are_refused() {
        for host in [
            "127.0.0.1", "127.1", "2130706433", "0x7f000001", "0.0.0.0", "100.64.0.1",
            "[::1]", "[::]", "[::ffff:127.0.0.1]", "[::ffff:7f00:1]", "[::ffff:169.254.169.254]",
            "[::127.0.0.1]", "[64:ff9b::7f00:1]", "[2002:7f00:1::]", "[fd00::1]", "[fe80::1]",
            "localhost", "localhost.", "a.localhost",
        ] {
            let url = format!("https://{host}:2019/config/");
            assert!(validate_webhook_url("url", &url, true).is_err(), "{url}");
        }
        assert!(validate_webhook_url("url", "https://8.8.8.8/hook", true).is_ok());
        assert!(validate_webhook_url("url", "https://[2607:f8b0:4004:800::200e]/", true).is_ok());
    }

    #[tokio::test]
    async fn webhook_client_refuses_internal_targets() {
        for url in [
            "http://127.0.0.1:2019/stop",
            "http://[::ffff:7f00:1]:2019/stop",
            "http://169.254.169.254/metadata/v1.json",
            "http://localhost:3080/",
            "http://user:pass@example.com/",
            "ftp://example.com/",
        ] {
            assert!(webhook_client(url).await.is_err(), "{url}");
        }
    }

    /// A public endpoint answering with a redirect to an internal one must not reach it.
    #[tokio::test]
    async fn webhook_client_does_not_follow_redirects_and_stays_pinned() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in ["302 Found", "307 Temporary Redirect", "308 Permanent Redirect"] {
            let inside = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let outside = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = inside.local_addr().unwrap();
            let addr = outside.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = outside.accept().await.unwrap();
                let _ = socket.read(&mut [0u8; 4096]).await;
                let reply = format!(
                    "HTTP/1.1 {status}\r\nLocation: http://{target}/stop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            });
            // The name does not exist in DNS: only the pinned address can answer.
            let client = pinned_client("hook.invalid", &[addr]).unwrap();
            let url = format!("http://hook.invalid:{}/", addr.port());
            let response = client.post(url).body("{}").send().await.unwrap();
            assert!(response.status().is_redirection());
            let reached =
                tokio::time::timeout(std::time::Duration::from_millis(200), inside.accept()).await;
            assert!(reached.is_err(), "{status} reached the internal service");
        }
    }

    #[test]
    fn test_is_private_ip() {
        assert!(is_private_ip(&"127.0.0.1".parse().unwrap()));
        assert!(is_private_ip(&"10.0.0.1".parse().unwrap()));
        assert!(is_private_ip(&"192.168.1.1".parse().unwrap()));
        assert!(is_private_ip(&"172.16.0.1".parse().unwrap()));
        assert!(is_private_ip(&"169.254.1.1".parse().unwrap()));
        assert!(is_private_ip(&"::1".parse().unwrap()));
        // IPv6 unique-local and link-local
        assert!(is_private_ip(&"fd00::1".parse().unwrap()));
        assert!(is_private_ip(&"fe80::1".parse().unwrap()));
        assert!(!is_private_ip(&"8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip(&"1.1.1.1".parse().unwrap()));
        assert!(!is_private_ip(&"2607:f8b0:4004:800::200e".parse().unwrap())); // Google public IPv6
    }
}

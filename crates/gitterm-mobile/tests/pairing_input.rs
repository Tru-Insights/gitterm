use gitterm_mobile::{normalize_agent_address, pairing_url_from_app_link, parse_pairing_input};

fn parse(address: &str, code: &str) -> gitterm_mobile::PairingInput {
    parse_pairing_input(address.into(), code.into()).unwrap()
}

// Ported from the iOS PairingInputTests before replacing its Swift validator.
#[test]
fn local_smoke_origin_allows_only_loopback_http() {
    for host in ["127.0.0.1", "localhost", "[::1]"] {
        let input = parse(&format!("http://{host}:8080/pair#code"), "");
        assert_eq!(input.address, format!("http://{host}:8080"));
        assert_eq!(input.code, "code");
    }
    for host in [
        "127.0.0.1.evil.example",
        "localhost.example",
        "192.168.1.1",
        "0.0.0.0",
    ] {
        assert!(parse_pairing_input(format!("http://{host}:8080/pair#code"), "".into()).is_err());
    }
}

#[test]
fn tailscale_address_allows_http() {
    let input = parse("http://100.65.21.100:17778/pair#AB12-CD34", "");
    assert_eq!(input.address, "http://100.65.21.100:17778");
    assert_eq!(input.code, "AB12-CD34");
    for host in ["100.64.0.1", "100.127.255.255"] {
        parse(&format!("http://{host}:17778"), "code");
    }
    for host in [
        "100.63.255.255",
        "100.128.0.1",
        "10.0.0.1",
        "100.064.0.1",
        "100.65.21.100.evil.example",
        "100.65.21",
        "100.65.21.256",
        "agent.ts.net",
    ] {
        assert!(
            parse_pairing_input(format!("http://{host}:17778"), "code".into()).is_err(),
            "{host}"
        );
    }
}

#[test]
fn app_link_carries_pairing_url() {
    let value = pairing_url_from_app_link(
        "gitterm://pair?url=http%3A%2F%2F100.65.21.100%3A17778%2Fpair%23AB12-CD34".into(),
    )
    .unwrap();
    assert_eq!(value, "http://100.65.21.100:17778/pair#AB12-CD34");
    let input = parse(&value, "");
    assert_eq!(input.address, "http://100.65.21.100:17778");
    assert_eq!(input.code, "AB12-CD34");
    for other in [
        "gitterm://other?url=x",
        "https://pair?url=x",
        "gitterm://pair",
        "gitterm://pair?url=",
    ] {
        assert!(pairing_url_from_app_link(other.into()).is_none());
    }
}

#[test]
fn manual_and_pasted_url() {
    let manual = parse(" https://agent.ts.net:8443/ ", " AB12-CD34 ");
    assert_eq!(manual.address, "https://agent.ts.net:8443");
    assert_eq!(manual.code, "AB12-CD34");
    let pasted = parse(
        "https://agent.ts.net:8443/pair#Long_Case-Sensitive-Code",
        "",
    );
    assert_eq!(pasted.address, manual.address);
    assert_eq!(pasted.code, "Long_Case-Sensitive-Code");
    assert_eq!(
        parse("https://[::1]:8443#code", "").address,
        "https://[::1]:8443"
    );
}

#[test]
fn rejects_invalid_addresses_and_codes() {
    for address in [
        "",
        "agent.ts.net",
        "http://agent.ts.net",
        "https:///",
        "https://a:0",
        "https://a:65536",
        "https://a:",
        "https://a:abc",
        "https://user:password@a",
        "https://a?token=x",
        "https://a/other",
        "https://bad host",
        "https://a/%xx",
    ] {
        assert!(
            parse_pairing_input(address.into(), "123456".into()).is_err(),
            "{address}"
        );
    }
    for (address, code) in [
        ("https://a#", ""),
        ("https://a#one", "two"),
        ("https://a#bad%0Acode", ""),
    ] {
        assert!(parse_pairing_input(address.into(), code.into()).is_err());
    }
    assert_eq!(parse("https://a#same", "same").code, "same");
}

#[test]
fn app_link_round_trips_core_encoder() {
    assert_eq!(
        pairing_url_from_app_link("gitterm://%70air/path?%75rl=a+b".into()).as_deref(),
        Some("a+b")
    );
    for value in [
        "http://100.64.0.1:17778/pair#Ab-12_c",
        "https://host.ts.net/pair#x%20y",
        "https://[::1]:8443/pair#a+b%20&url=x",
    ] {
        let link = gitterm_core::remote::phone_panel::app_pairing_link(value);
        assert_eq!(pairing_url_from_app_link(link).as_deref(), Some(value));
    }
}

#[test]
fn saved_address_normalization_matches_pairing() {
    for address in [
        "https://agent.ts.net/",
        "http://[::1]:8080",
        "http://100.64.0.1:17778",
    ] {
        assert_eq!(
            normalize_agent_address(address.into()).unwrap(),
            parse(address, "code").address
        );
    }
}

#[test]
fn preserves_foundation_address_spelling_and_decoding() {
    for (input, expected) in [
        (
            "HTTPS://Agent.Example:443/pair#x",
            "HTTPS://Agent.Example:443",
        ),
        ("http://LOCALHOST:80/pair#x", "http://LOCALHOST:80"),
        ("https://a:000443/pair#x", "https://a:443"),
        ("https://a/%70air#x", "https://a"),
        ("http://%6cocalhost:80/pair#x", "http://%6cocalhost:80"),
    ] {
        assert_eq!(parse(input, "").address, expected);
    }
    assert_eq!(parse("https://a#x%2By", "").code, "x+y");
    assert_eq!(parse("https://a#x+y", "").code, "x+y");
    assert_eq!(parse("https://a#%FF", "manual").code, "manual");
    assert_eq!(parse("https://a/%FF", "manual").address, "https://a");
    assert_eq!(
        pairing_url_from_app_link("GITTERM://PAIR?url=a+b&url=second".into()).as_deref(),
        Some("a+b")
    );
    assert!(pairing_url_from_app_link("gitterm://pair?url=&url=second".into()).is_none());
}

#[test]
fn rejects_normalization_loopholes_and_controls_with_typed_errors() {
    use gitterm_mobile::PairingInputError::*;
    for address in [
        "https://a/./pair#x",
        "https://a\\evil#x",
        "https://@a#x",
        "https://a#x[y]",
        "https://a#x#y",
        "https://a#x%zz",
        "https://a\n#x",
        "https://a#é",
        "http://127.1",
        "http://2130706433",
        "http://0x7f000001",
        "http://[0:0:0:0:0:0:0:1]",
    ] {
        assert_eq!(
            parse_pairing_input(address.into(), "".into()),
            Err(InvalidAddress),
            "{address}"
        );
    }
    for c in [
        '\0',
        '\n',
        '\u{7f}',
        '\u{85}',
        '\u{ad}',
        '\u{200b}',
        '\u{200d}',
        '\u{202e}',
        '\u{feff}',
        '\u{e0001}',
        '\u{e0101}',
    ] {
        assert_eq!(
            parse_pairing_input("https://a".into(), format!("a{c}b")),
            Err(MissingCode)
        );
    }
    assert_eq!(
        parse_pairing_input("https://a#bad%0Acode".into(), "".into()),
        Err(MissingCode)
    );
    assert_eq!(
        parse_pairing_input("https://a#one".into(), "two".into()),
        Err(ConflictingCodes)
    );
    assert_eq!(
        parse("\u{200b}https://a\u{200b}", "\u{200b}code\u{200b}").code,
        "code"
    );
}

#[test]
fn transport_uses_the_same_http_policy_and_rejects_pairing_components() {
    use gitterm_mobile::Client;
    for address in [
        "http://localhost:80",
        "http://[::1]:8080",
        "http://100.64.0.1:17778",
        "https://agent.ts.net",
    ] {
        assert!(Client::new(address.into(), "fixture-token".into()).is_ok());
    }
    for address in [
        "http://agent.ts.net",
        "http://100.064.0.1",
        "https://a:0",
        "https://a:",
        "https://a:abc",
        "https://@a",
        "https://a/pair",
        "https://a#code",
        "https://a?token=x",
    ] {
        assert!(
            Client::new(address.into(), "fixture-token".into()).is_err(),
            "{address}"
        );
    }
}

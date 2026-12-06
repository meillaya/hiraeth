//! URL policy and DNS-rebinding tests. No external network is touched.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use hiraeth_fetch::policy::{PolicyError, PolicyResolver, UrlPolicy, ip_is_public};
use url::Url;

fn public_policy() -> UrlPolicy {
    UrlPolicy::new([
        "www.nyrb.com".to_string(),
        "store.deepvellum.org".to_string(),
        "rebind.example".to_string(),
    ])
}

#[test]
fn public_allowlisted_https_url_passes() {
    let policy = public_policy();
    let url = policy
        .validate("https://www.nyrb.com/collections/classics/products.json?limit=250")
        .expect("public allowlisted URL");
    assert_eq!(url.host_str(), Some("www.nyrb.com"));
    assert_eq!(url.path(), "/collections/classics/products.json");
}

#[test]
fn host_matching_is_case_insensitive_and_ignores_a_trailing_dot() {
    let policy = public_policy();
    assert!(policy.validate("https://WWW.NYRB.COM./books").is_ok());
}

#[test]
fn non_https_and_userinfo_are_rejected() {
    let policy = public_policy();
    assert_eq!(
        policy.validate("http://www.nyrb.com/books").unwrap_err(),
        PolicyError::NotHttps
    );
    assert_eq!(
        policy
            .validate("https://user:pass@www.nyrb.com/books")
            .unwrap_err(),
        PolicyError::UserInfo
    );
    assert_eq!(
        policy
            .validate("https://user@www.nyrb.com/books")
            .unwrap_err(),
        PolicyError::UserInfo
    );
}

#[test]
fn hosts_outside_the_allowlist_are_rejected() {
    let policy = public_policy();
    assert_eq!(
        policy.validate("https://evil.example/books").unwrap_err(),
        PolicyError::HostNotAllowed("evil.example".to_string())
    );
    assert_eq!(
        policy
            .validate("https://nyrb.com.evil.example/books")
            .unwrap_err(),
        PolicyError::HostNotAllowed("nyrb.com.evil.example".to_string())
    );
}

#[test]
fn loopback_private_link_local_multicast_and_ipv6_literals_fail() {
    let policy = UrlPolicy::new([
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "10.0.0.1".to_string(),
        "169.254.169.254".to_string(),
        "224.0.0.1".to_string(),
        "::1".to_string(),
        "fd00::1".to_string(),
    ]);

    for url in [
        "https://localhost/books",
        "https://127.0.0.1/books",
        "https://10.0.0.1/books",
        "https://169.254.169.254/latest/meta-data",
        "https://224.0.0.1/books",
        "https://[::1]/books",
        "https://[fd00::1]/books",
    ] {
        let error = policy.validate(url).expect_err(url);
        assert!(
            matches!(error, PolicyError::PrivateTarget(_)),
            "{url} must be blocked as private, got {error:?}"
        );
    }
}

#[test]
fn internal_host_suffixes_are_rejected_even_when_allowlisted() {
    let policy = UrlPolicy::new([
        "printer.local".to_string(),
        "metadata.google.internal".to_string(),
    ]);
    for url in [
        "https://printer.local/",
        "https://metadata.google.internal/computeMetadata/v1/",
    ] {
        assert!(
            matches!(policy.validate(url), Err(PolicyError::PrivateTarget(_))),
            "{url} must be rejected"
        );
    }
}

#[test]
fn non_https_ports_are_rejected() {
    let policy = public_policy();
    assert_eq!(
        policy
            .validate("https://www.nyrb.com:8443/books")
            .unwrap_err(),
        PolicyError::PortNotAllowed(8443)
    );
    assert!(policy.validate("https://www.nyrb.com:443/books").is_ok());
}

#[test]
fn redirect_to_a_private_host_is_rejected_when_revalidated() {
    let policy = public_policy();
    let base = Url::parse("https://www.nyrb.com/books").expect("base");
    let redirect = base.join("https://127.0.0.1/admin").expect("join");

    assert!(matches!(
        policy.validate(redirect.as_str()),
        Err(PolicyError::PrivateTarget(_))
    ));

    let relative = base.join("/collections/new").expect("join");
    assert!(policy.validate(relative.as_str()).is_ok());
}

#[test]
fn test_loopback_is_the_only_plain_http_mode() {
    let policy = UrlPolicy::new(["127.0.0.1".to_string()]).allow_loopback_for_tests();
    assert!(
        policy
            .validate("http://127.0.0.1:8080/products.json")
            .is_ok()
    );
    assert!(matches!(
        policy.validate("http://10.0.0.1:8080/products.json"),
        Err(PolicyError::NotHttps)
    ));
    assert!(matches!(
        policy.validate("https://10.0.0.1/products.json"),
        Err(PolicyError::PrivateTarget(_))
    ));
    assert!(matches!(
        policy.validate("https://127.0.0.1.evil.example/"),
        Err(PolicyError::HostNotAllowed(_))
    ));
}

#[test]
fn dns_answers_are_classified_before_connecting() {
    for address in ["10.0.0.1", "127.0.0.1", "169.254.169.254", "224.0.0.1"] {
        assert!(
            !ip_is_public(address.parse::<IpAddr>().expect("ip")),
            "{address} must not be public"
        );
    }
    assert!(ip_is_public("8.8.8.8".parse().expect("ip")));
}

#[test]
fn dns_rebinding_to_a_private_address_fails_closed() {
    let mut answers = BTreeMap::new();
    answers.insert(
        "rebind.example".to_string(),
        vec!["10.0.0.1".parse::<IpAddr>().expect("ip")],
    );
    let resolver = PolicyResolver::with_static_dns(public_policy(), answers);

    let error = resolver
        .resolve_host("rebind.example", 443)
        .expect_err("private rebinding answer");
    assert_eq!(
        error,
        PolicyError::ResolvedPrivateTarget {
            host: "rebind.example".to_string(),
            address: "10.0.0.1".parse().expect("ip"),
        }
    );
}

#[test]
fn dns_answers_mixing_public_and_private_fail_closed() {
    let mut answers = BTreeMap::new();
    answers.insert(
        "rebind.example".to_string(),
        vec![
            "8.8.8.8".parse::<IpAddr>().expect("public"),
            "127.0.0.1".parse::<IpAddr>().expect("private"),
        ],
    );
    let resolver = PolicyResolver::with_static_dns(public_policy(), answers);
    assert!(resolver.resolve_host("rebind.example", 443).is_err());
}

#[test]
fn dns_public_answers_resolve_to_socket_addresses() {
    let mut answers = BTreeMap::new();
    answers.insert(
        "rebind.example".to_string(),
        vec!["8.8.8.8".parse::<IpAddr>().expect("public")],
    );
    let resolver = PolicyResolver::with_static_dns(public_policy(), answers);
    let resolved = resolver
        .resolve_host("rebind.example", 443)
        .expect("public answer");
    assert_eq!(resolved, vec![SocketAddr::from(([8, 8, 8, 8], 443))]);
}

#[test]
fn dns_with_no_answers_is_an_error() {
    let resolver = PolicyResolver::with_static_dns(public_policy(), BTreeMap::new());
    assert_eq!(
        resolver.resolve_host("rebind.example", 443).unwrap_err(),
        PolicyError::NoAddresses("rebind.example".to_string())
    );
}

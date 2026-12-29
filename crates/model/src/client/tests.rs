use std::path::PathBuf;
use std::time::Duration;

use super::{Client, Used};
use crate::{Config, IdentityError, IdentitySource, IdentityToken, Model, Prices, ServiceTier};

struct Unused;

impl IdentitySource for Unused {
    async fn identity_token(&self) -> Result<IdentityToken, IdentityError> {
        Err(IdentityError::new("Unused"))
    }
}

pub(crate) fn config(root_certificates: PathBuf) -> Config {
    let prices = Prices {
        input: 1,
        output: 1,
        cache_read: 1,
        cache_write_5m: 1,
        cache_write_1h: 1,
    };
    Config {
        organization_id: "00000000-1111-2222-3333-444444444444".into(),
        federation_rule_id: "fdrl_01".into(),
        service_account_id: "svac_01".into(),
        workspace_id: "wrkspc_01".into(),
        sts_region: "eu-west-1".into(),
        root_certificates,
        request_timeout: Duration::from_secs(1),
        max_retries: 0,
        max_output_tokens: 1,
        largest_output_tokens: 1,
        max_request_bytes: 1,
        max_reply_bytes: 1,
        models: vec![Model {
            id: "claude-haiku-5-5".into(),
            prices,
            long_prompt: None,
        }],
        fallbacks: true,
        ceiling_price: 1,
        fast_mode_factor: 2,
        inference_geo: "global".into(),
        service_tier: ServiceTier::StandardOnly,
    }
}

#[test]
fn the_production_host_is_pinned_to_the_letter() {
    assert_eq!(super::ORIGIN, "https://api.anthropic.com");
}

#[test]
fn the_shipped_client_calls_the_api_and_nothing_else() {
    let certificate = rcgen::generate_simple_self_signed(vec!["a.test".to_owned()]).unwrap();
    let name = format!("geekofio-model-origin-{}.pem", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, certificate.cert.pem()).unwrap();
    let client = Client::new(config(path.clone()), Unused).unwrap();
    assert_eq!(client.inner.api.base_url(), "https://api.anthropic.com");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn the_last_64_identity_tokens_are_remembered() {
    let used = Used::default();
    for n in 0..64 {
        assert!(used.first_time(&n.to_string()));
    }
    assert!(!used.first_time("0"));
    assert!(used.first_time("64"));
    assert!(used.first_time("0"));
    assert!(!used.first_time("2"));
}

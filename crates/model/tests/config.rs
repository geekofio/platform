mod common;

use std::process::Command;

use common::*;
use geekofio_model::{Client, ConfigError, LongPrompt, ServiceTier};

fn refused(change: impl Fn(&mut geekofio_model::Config)) -> ConfigError {
    let mut config = config();
    change(&mut config);
    Client::new(config, Tokens::default())
        .err()
        .expect("refused")
}

#[tokio::test]
async fn a_good_configuration_is_taken() {
    assert!(Client::new(config(), Tokens::default()).is_ok());
    for region in ["us-east-1", "us-gov-west-1", "ap-southeast-4"] {
        let mut config = config();
        config.sts_region = region.into();
        config.max_retries = 0;
        assert!(Client::new(config, Tokens::default()).is_ok(), "{region}");
    }
}

#[test]
fn a_new_configuration_has_fallbacks_on() {
    let made = geekofio_model::Config::new("o", "f", "s", "w", "r", "/b.pem", table(), 7);
    assert!(made.fallbacks);
    assert_eq!(made.ceiling_price, 7);
    assert_eq!(made.fast_mode_factor, 2);
    assert_eq!(made.inference_geo, "global");
    assert_eq!(made.service_tier, ServiceTier::StandardOnly);
    assert_eq!(
        [
            &made.organization_id,
            &made.federation_rule_id,
            &made.service_account_id
        ],
        ["o", "f", "s"]
    );
    assert_eq!([&made.workspace_id, &made.sts_region], ["w", "r"]);
    assert_eq!(made.root_certificates, std::path::Path::new("/b.pem"));
    assert_eq!(made.request_timeout, std::time::Duration::from_secs(600));
    assert_eq!(made.max_retries, 2);
    assert_eq!(made.max_output_tokens, 16_000);
    assert_eq!(made.largest_output_tokens, 128_000);
    assert_eq!(made.max_request_bytes, 4_194_304);
    assert_eq!(made.max_reply_bytes, 33_554_432);
    assert_eq!(made.models.len(), 3);
}

#[tokio::test]
async fn the_ceiling_covers_every_price_in_the_table() {
    // The dearest price in the table is the ceiling `config` sets, so equal is enough.
    assert!(Client::new(config(), Tokens::default()).is_ok());
    let below = refused(|c| c.ceiling_price = 19_999_999);
    assert!(matches!(below, ConfigError::Ceiling), "{below}");
    let long = refused(|c| {
        let mut prices = c.models[0].prices;
        prices.cache_write_1h = 20_000_001;
        c.models[0].long_prompt = Some(LongPrompt {
            above_tokens: 1,
            prices,
        });
    });
    assert!(matches!(long, ConfigError::Ceiling), "{long}");
    // Equal to the most that may be asked for is enough.
    let mut equal = config();
    equal.largest_output_tokens = equal.max_output_tokens;
    assert!(Client::new(equal, Tokens::default()).is_ok());
    let small = refused(|c| c.largest_output_tokens = c.max_output_tokens - 1);
    assert!(matches!(small, ConfigError::LargestOutput), "{small}");
    for factor in [0, 1] {
        let slow = refused(|c| c.fast_mode_factor = factor);
        assert!(matches!(slow, ConfigError::FastMode), "{slow}");
    }
    let geo = refused(|c| c.inference_geo.clear());
    assert!(matches!(geo, ConfigError::Shape("inference_geo")), "{geo}");
}

#[tokio::test]
async fn ids_of_the_wrong_shape_are_refused() {
    type Set = fn(&mut geekofio_model::Config, String);
    let cases: [(&str, Set, &[&str]); 5] = [
        (
            "organization_id",
            |c, v| c.organization_id = v,
            &[
                "",
                "00000000111122223333444444444444",
                "00000000-1111-2222-3333-44444444444",
                "00000000-1111-2222-3333-44444444444g",
                "00000000-1111-2222-3333-444444444444-5",
            ],
        ),
        (
            "federation_rule_id",
            |c, v| c.federation_rule_id = v,
            &["", "fdrl_", "svac_01", "fdrl_01 ", "fdrl_a/b"],
        ),
        (
            "service_account_id",
            |c, v| c.service_account_id = v,
            &["", "svac_", "fdrl_01"],
        ),
        (
            "workspace_id",
            |c, v| c.workspace_id = v,
            &["", "wrkspc_", "default"],
        ),
        (
            "sts_region",
            |c, v| c.sts_region = v,
            &[
                "",
                "global",
                "aws-global",
                "us-east",
                "eu-1",
                "eu-west-",
                "eu-west-x",
                "eu--1",
                "EU-west-1",
                "evil.test/eu-west-1",
                "eu-west-1.evil.test",
            ],
        ),
    ];
    for (name, set, bad) in cases {
        for value in bad {
            let error = refused(|c| set(c, (*value).to_owned()));
            assert!(
                matches!(error, ConfigError::Shape(n) if n == name),
                "{value}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn a_call_that_could_outlast_the_bound_is_refused() {
    use std::time::Duration;

    let secs = Duration::from_secs;
    // 5 spans of 720 seconds are the hour exactly, as is one attempt of 3600.
    for (timeout, retries) in [(secs(720), 2), (secs(3600), 0)] {
        let mut config = config();
        config.request_timeout = timeout;
        config.max_retries = retries;
        assert!(Client::new(config, Tokens::default()).is_ok(), "{retries}");
    }
    for (timeout, retries, worst) in [
        (secs(721), 2, secs(3605)),
        (secs(3601), 0, secs(3601)),
        (secs(600), 3, secs(4200)),
        (secs(1), u32::MAX, secs(u64::from(u32::MAX))),
        (Duration::MAX, 1, Duration::MAX),
    ] {
        let error = refused(|c| {
            c.request_timeout = timeout;
            c.max_retries = retries;
        });
        assert!(
            matches!(error, ConfigError::CallTooLong { worst: w, bound }
                if w == worst && bound == secs(3600)),
            "{error}"
        );
    }
    let error = refused(|c| {
        c.request_timeout = secs(600);
        c.max_retries = 18;
    });
    assert_eq!(
        error.to_string(),
        "a call could take 22200s with this `request_timeout` and `max_retries`, above the \
         3600s allowed"
    );
}

#[tokio::test]
async fn limits_and_the_model_table_are_checked() {
    let zero = |error: ConfigError, name| {
        assert!(
            matches!(error, ConfigError::Zero(n) if n == name),
            "{error}"
        );
    };
    zero(
        refused(|c| c.request_timeout = std::time::Duration::ZERO),
        "request_timeout",
    );
    zero(refused(|c| c.max_output_tokens = 0), "max_output_tokens");
    zero(refused(|c| c.max_request_bytes = 0), "max_request_bytes");
    zero(refused(|c| c.max_reply_bytes = 0), "max_reply_bytes");
    assert!(matches!(
        refused(|c| c.models.clear()),
        ConfigError::NoModels
    ));
    let twice = refused(|c| c.models.push(c.models[0].clone()));
    assert!(matches!(twice, ConfigError::DuplicateModel));
    let blank = refused(|c| c.models[1].id.clear());
    assert!(matches!(blank, ConfigError::Shape("models.id")));
    for field in 0..5 {
        let free = |p: &mut geekofio_model::Prices| {
            *[
                &mut p.input,
                &mut p.output,
                &mut p.cache_read,
                &mut p.cache_write_5m,
                &mut p.cache_write_1h,
            ][field] = 0;
        };
        let error = refused(|c| free(&mut c.models[2].prices));
        assert!(matches!(error, ConfigError::ZeroPrice), "{field}");
        let error = refused(|c| {
            let mut prices = c.models[0].prices;
            free(&mut prices);
            c.models[0].long_prompt = Some(LongPrompt {
                above_tokens: 1,
                prices,
            });
        });
        assert!(matches!(error, ConfigError::ZeroPrice), "{field}");
    }
    let roots = refused(|c| c.root_certificates = "/no/such/bundle.pem".into());
    assert!(matches!(roots, ConfigError::Roots(_)), "{roots}");
}

#[tokio::test]
async fn the_test_server_has_to_be_on_this_machine() {
    let at = |url: &str| Client::with_insecure_test_server(config(), Tokens::default(), url);
    for url in [
        "http://127.0.0.1:1",
        "https://localhost:1",
        "http://[::1]:1",
    ] {
        assert!(at(url).is_ok(), "{url}");
    }
    for url in [
        "https://api.anthropic.com",
        "http://api.anthropic.com",
        "http://10.0.0.1",
        "http://localhost.evil.test",
        "http://localhost@evil.test",
        "http://evil.test@localhost",
        "ftp://127.0.0.1",
        "http://127.0.0.1/path",
        "127.0.0.1",
        "",
    ] {
        assert!(matches!(at(url), Err(ConfigError::NotLoopback)), "{url}");
    }
}

const INNER: &str = "GEEKOFIO_MODEL_AMBIENT_TEST";

// The variables are set on a child process, so that no other test sees them.
#[test]
fn nothing_ambient_changes_a_call() {
    if std::env::var_os(INNER).is_some() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let server = Server::start().await;
            client(&server)
                .ask(request("claude-haiku-5-5"))
                .await
                .unwrap();
            assert_eq!(server.requests(), 2);
            let sent = &server.messages()[0].headers;
            assert_eq!(sent["authorization"], format!("Bearer {ACCESS_TOKEN}"));
            assert!(!sent.contains_key("x-api-key"));
            assert!(!sent.contains_key("x-planted"));
        });
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "nothing_ambient_changes_a_call", "--nocapture"])
        .env(INNER, "1")
        .env("ANTHROPIC_API_KEY", "sk-ant-api-planted")
        .env("ANTHROPIC_AUTH_TOKEN", "planted")
        .env("ANTHROPIC_PROFILE", "planted")
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
        .env("ANTHROPIC_CUSTOM_HEADERS", "x-planted: 1")
        .env("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_planted")
        .env("ANTHROPIC_ORGANIZATION_ID", "planted")
        .env("ANTHROPIC_IDENTITY_TOKEN", "planted")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("SSL_CERT_FILE", "/no/such/file");
    let output = child.output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
}

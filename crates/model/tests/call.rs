mod common;

use common::*;
use geekofio_model::anthropic::types::beta::messages::BetaContentBlock;
use geekofio_model::{
    Config, Effort, EstimateReason, Message, ModelError, Refused, ReportedOutput, ServiceTier,
    StopReason, Tool, Usage, UserBlock,
};
use serde_json::{Value, json};

#[tokio::test]
async fn the_request_carries_what_was_asked_and_nothing_else() {
    let server = Server::start().await;
    let mut asked = request("claude-haiku-5-5");
    asked.effort = Effort::XHigh;
    asked.tools = vec![Tool {
        name: "look".into(),
        description: "Looks".into(),
        input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
    }];
    let reply = client(&server).ask(asked).await.unwrap();
    assert_eq!(reply.stop_reason, StopReason::EndTurn);
    assert_eq!(reply.content().len(), 1);
    assert_eq!(reply.model, "claude-haiku-5-5");

    let sent = &server.messages()[0];
    let keys: Vec<&str> = sent
        .body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut keys = keys;
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "fallbacks",
            "inference_geo",
            "max_tokens",
            "messages",
            "model",
            "output_config",
            "service_tier",
            "system",
            "tools",
        ]
    );
    assert_eq!(sent.body["model"], "claude-haiku-5-5");
    assert_eq!(sent.body["output_config"], json!({"effort": "xhigh"}));
    assert_eq!(sent.body["max_tokens"], 1_000);
    assert_eq!(sent.body["fallbacks"], "default");
    assert_eq!(sent.body["inference_geo"], "global");
    assert_eq!(sent.body["service_tier"], "standard_only");
    assert_eq!(sent.body["tools"][0]["name"], "look");
    assert_eq!(sent.body["tools"][0]["input_schema"]["type"], "object");
    let betas = sent.headers["anthropic-beta"].to_str().unwrap();
    assert!(betas.contains("server-side-fallback-2026-07-01"), "{betas}");
    assert!(betas.contains("oauth-2025-04-20"), "{betas}");
    assert_eq!(
        sent.headers["authorization"],
        format!("Bearer {ACCESS_TOKEN}")
    );
    assert!(!sent.headers.contains_key("x-api-key"));
}

#[tokio::test]
async fn the_configured_geography_and_tier_are_sent() {
    let server = Server::start().await;
    let mut config = config();
    config.inference_geo = "us".into();
    config.service_tier = ServiceTier::Auto;
    with(&server, config, Tokens::default())
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    let sent = &server.messages()[0].body;
    assert_eq!(sent["inference_geo"], "us");
    assert_eq!(sent["service_tier"], "auto");
}

#[tokio::test]
async fn a_fast_reply_is_priced_by_the_configured_factor() {
    let server = Server::start().await;
    let mut used = usage(100_000, 0);
    used["speed"] = json!("fast");
    server.answer(Answer::ok(&reply("claude-haiku-5-5", used)));
    let mut config = config();
    config.fast_mode_factor = 3;
    let client = with(&server, config, Tokens::default());
    let asked = request("claude-haiku-5-5");
    // Well below the figure, so that the floor cannot stand in for the factor.
    assert!(client.cost_bound(&asked).unwrap() < 1_000_000);
    let reply = client.ask(asked).await.unwrap();
    // 100,000 tokens at the ceiling of 20 millionths, three times over.
    assert_eq!(reply.cost.micro_usd, 6_000_000);
    assert_eq!(reply.cost.upper_estimate, [EstimateReason::Surcharge]);
}

#[tokio::test]
async fn an_unknown_answering_model_is_priced_at_the_ceiling() {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply("claude-unlisted", usage(10, 2))));
    let mut config = config();
    config.ceiling_price = 30_000_000;
    let reply = with(&server, config, Tokens::default())
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    assert_eq!(reply.cost.micro_usd, 12 * 30);
    assert_eq!(reply.cost.upper_estimate, [EstimateReason::UnknownModel]);
}

#[tokio::test]
async fn the_bound_on_a_call_counts_each_attempt_and_any_surcharge() {
    let server = Server::start().await;
    // The dearest table price is 20 millionths a token, which is also the ceiling.
    for (fallbacks, geo, tier, per_token) in [
        (true, "global", ServiceTier::StandardOnly, 20),
        (false, "global", ServiceTier::StandardOnly, 20),
        (false, "us", ServiceTier::StandardOnly, 22),
        (false, "global", ServiceTier::Auto, 22),
    ] {
        let mut config = config();
        config.fallbacks = fallbacks;
        config.inference_geo = geo.into();
        config.service_tier = tier;
        let client = with(&server, config, Tokens::default());
        let asked = request("claude-haiku-5-5");
        let bound = client.cost_bound(&asked).unwrap();
        client.ask(asked).await.unwrap();
        let sent = server.messages().last().unwrap().body.clone();
        let bytes = serde_json::to_vec(&sent).unwrap().len() as u64;
        // 1,000 hidden prompt tokens and a `max_tokens` of 1,000. A second attempt reads the
        // request again and what the first one wrote.
        let tokens = if fallbacks {
            2 * (bytes + 1_000) + 1_000 + 2 * 1_000
        } else {
            bytes + 1_000 + 1_000
        };
        assert_eq!(bound, tokens * per_token, "{fallbacks} {geo} {tier:?}");
    }
    let refused = client(&server).cost_bound(&request("claude-unlisted"));
    assert_eq!(refused, Err(Refused::UnknownModel));
}

#[tokio::test]
async fn a_conversation_that_does_not_end_with_the_user_is_refused() {
    let server = Server::start().await;
    let client = client(&server);
    let said: BetaContentBlock =
        serde_json::from_value(json!({"type": "text", "text": "Sure, "})).unwrap();
    let mut asked = request("claude-haiku-5-5");
    asked.messages.push(common::said(vec![said]));
    for messages in [asked.messages.clone(), Vec::new()] {
        asked.messages = messages;
        let error = client.ask(asked.clone()).await.unwrap_err();
        assert_eq!(error, Refused::LastMessage.into());
    }
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn an_earlier_reply_may_not_carry_what_the_api_would_expand() {
    let server = Server::start().await;
    let client = client(&server);
    for block in [
        json!({"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}),
        json!({"type": "container_upload", "file_id": "file_1"}),
    ] {
        let mut asked = request("claude-haiku-5-5");
        let last = asked.messages[0].clone();
        let block: BetaContentBlock = serde_json::from_value(block).unwrap();
        asked.messages.push(said(vec![block]));
        asked.messages.push(last);
        let error = client.ask(asked).await.unwrap_err();
        assert_eq!(error, Refused::Content.into());
    }
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn the_bound_allows_for_the_thinking_of_each_reply_sent_back() {
    let server = Server::start().await;
    let mut config = config();
    config.fallbacks = false;
    let client = with(&server, config, Tokens::default());
    let block = |json: Value| serde_json::from_value::<BetaContentBlock>(json).unwrap();
    let thought = block(json!({"type": "thinking", "thinking": "", "signature": "s"}));
    let hidden = block(json!({"type": "redacted_thinking", "data": "d"}));
    let text = block(json!({"type": "text", "text": "said"}));
    let again = request("claude-haiku-5-5").messages[0].clone();
    let mut asked = request("claude-haiku-5-5");
    for reply in [
        // Two blocks of one reply are allowed for once.
        vec![thought, hidden.clone(), text.clone()],
        vec![hidden],
        vec![text],
    ] {
        asked.messages.push(said(reply));
        asked.messages.push(again.clone());
    }
    let bound = client.cost_bound(&asked).unwrap();
    client.ask(asked).await.unwrap();
    let bytes = serde_json::to_vec(&server.messages()[0].body)
        .unwrap()
        .len() as u64;
    let tokens = bytes + 1_000 + 2 * 128_000 + 1_000;
    assert_eq!(bound, tokens * 20);
}

#[tokio::test]
async fn the_bound_allows_each_thinking_reply_what_it_reported_writing() {
    let server = Server::start().await;
    let mut config = config();
    config.fallbacks = false;
    let client = with(&server, config, Tokens::default());
    let block = |json: Value| serde_json::from_value::<BetaContentBlock>(json).unwrap();
    let thought = block(json!({"type": "thinking", "thinking": "", "signature": "s"}));
    let text = block(json!({"type": "text", "text": "said"}));
    let again = request("claude-haiku-5-5").messages[0].clone();
    let mut asked = request("claude-haiku-5-5");
    for (content, output_tokens) in [
        (vec![thought.clone()], Some(700)),
        (vec![thought.clone()], None),
        (vec![thought.clone()], Some(500_000)),
        (vec![thought], Some(0)),
        // No thinking, so its bytes cover it.
        (vec![text], Some(9)),
    ] {
        asked.messages.push(Message::Assistant {
            content,
            output_tokens: output_tokens.map(ReportedOutput::from_own_record),
        });
        asked.messages.push(again.clone());
    }
    let bound = client.cost_bound(&asked).unwrap();
    client.ask(asked).await.unwrap();
    let bytes = serde_json::to_vec(&server.messages()[0].body)
        .unwrap()
        .len() as u64;
    let replayed = 700 + 128_000 + 128_000 + 128_000;
    assert_eq!(bound, (bytes + 1_000 + replayed + 1_000) * 20);
}

/// The count that a reply to a request under `config` is sent back with.
async fn carried(config: Config, used: Value) -> Option<u64> {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply("claude-haiku-5-5", used)));
    let client = with(&server, config, Tokens::default());
    let reply = client.ask(request("claude-haiku-5-5")).await.unwrap();
    let kept = reply.reported_output();
    let Message::Assistant {
        content,
        output_tokens,
    } = Message::from(reply)
    else {
        panic!("not an assistant message");
    };
    assert_eq!((content.len(), output_tokens), (1, kept));
    output_tokens.map(ReportedOutput::tokens)
}

fn attempt(kind: &str, input: i64, output: i64) -> Value {
    json!({"type": kind, "model": "claude-haiku-5-5", "input_tokens": input,
        "output_tokens": output, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0})
}

#[tokio::test]
async fn a_reply_whose_price_alone_is_an_estimate_keeps_its_output_count() {
    let mut fast = usage(10, 700);
    fast["speed"] = json!("fast");
    assert_eq!(carried(config(), usage(10, 700)).await, Some(700));
    assert_eq!(carried(config(), fast).await, Some(700));
    let mut abroad = config();
    abroad.inference_geo = "us".into();
    assert_eq!(carried(abroad, usage(10, 700)).await, Some(700));
}

#[tokio::test]
async fn a_reply_whose_counts_are_unknown_carries_none() {
    assert_eq!(carried(config(), usage(-1, 700)).await, None);
    let mut compacted = usage(10, 700);
    compacted["iterations"] = json!([attempt("compaction", 1, 1)]);
    assert_eq!(carried(config(), compacted).await, None);
}

#[tokio::test]
async fn the_larger_output_of_the_two_accounts_is_carried() {
    // The list has the larger output and the top level the larger total.
    let mut listed = usage(1_000, 10);
    listed["iterations"] = json!([attempt("message", 10, 700)]);
    assert_eq!(carried(config(), listed).await, Some(700));
    let mut topped = usage(10, 700);
    topped["iterations"] = json!([attempt("message", 1_000, 10)]);
    assert_eq!(carried(config(), topped).await, Some(700));
}

#[tokio::test]
async fn every_effort_is_sent_by_name() {
    let server = Server::start().await;
    let client = client(&server);
    let efforts = [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
        (Effort::Max, "max"),
    ];
    for (index, (effort, name)) in efforts.into_iter().enumerate() {
        let mut asked = request("claude-haiku-5-5");
        asked.effort = effort;
        client.ask(asked).await.unwrap();
        assert_eq!(
            server.messages()[index].body["output_config"]["effort"],
            name
        );
    }
}

#[tokio::test]
async fn without_fallbacks_neither_the_field_nor_the_beta_is_sent() {
    let server = Server::start().await;
    let mut config = config();
    config.fallbacks = false;
    with(&server, config, Tokens::default())
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    let sent = &server.messages()[0];
    assert!(sent.body.get("fallbacks").is_none());
    let betas = sent.headers["anthropic-beta"].to_str().unwrap();
    assert!(!betas.contains("fallback"), "{betas}");
}

#[tokio::test]
async fn the_exchange_sends_the_configured_ids_and_the_token() {
    let server = Server::start().await;
    client(&server)
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    let exchange = &server.exchanges()[0];
    assert_eq!(
        exchange.body,
        json!({
            "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
            "assertion": format!("{JWT}.0"),
            "federation_rule_id": "fdrl_01example",
            "organization_id": "00000000-1111-2222-3333-444444444444",
            "service_account_id": "svac_01example",
            "workspace_id": "wrkspc_01example",
        })
    );
    assert!(!exchange.headers.contains_key("authorization"));
}

#[tokio::test]
async fn refusals_before_sending_reach_no_server() {
    let server = Server::start().await;
    let client = client(&server);
    let unknown = client.ask(request("claude-haiku-4-5")).await;
    assert_eq!(unknown.unwrap_err(), Refused::UnknownModel.into());

    let mut asked = request("claude-haiku-5-5");
    for max_tokens in [0, 64_001] {
        asked.max_tokens = max_tokens;
        let error = client.ask(asked.clone()).await.unwrap_err();
        assert_eq!(error, Refused::MaxTokens.into());
    }

    asked.max_tokens = 10;
    asked.messages = vec![Message::User(vec![UserBlock::Text("x".repeat(100_000))])];
    let error = client.ask(asked.clone()).await.unwrap_err();
    assert_eq!(error, Refused::TooLarge.into());

    let mut deep = json!({});
    for _ in 0..40 {
        deep = json!({"a": deep});
    }
    deep["type"] = json!("object");
    for schema in [deep, json!("object"), json!({"type": "string"}), json!({})] {
        let mut asked = request("claude-haiku-5-5");
        asked.tools = vec![Tool {
            name: "t".into(),
            description: String::new(),
            input_schema: schema,
        }];
        let error = client.ask(asked).await.unwrap_err();
        assert_eq!(error, Refused::ToolSchema.into());
    }
    assert_eq!(server.requests(), 0);

    // The same requests within the limits go through.
    let mut asked = request("claude-haiku-5-5");
    asked.max_tokens = 64_000;
    let streamed = client.ask(asked).await;
    assert!(
        streamed.is_err(),
        "the stand-in answered a stream with JSON"
    );
    assert_eq!(server.messages().len(), 1);
    assert!(client.ask(request("claude-haiku-5-5")).await.is_ok());
}

#[tokio::test]
async fn a_schema_at_the_depth_limit_is_taken() {
    let server = Server::start().await;
    // The object itself is at depth 0, so this innermost value is at depth 32.
    let mut deep = json!("leaf");
    for _ in 0..31 {
        deep = json!([deep]);
    }
    let mut asked = request("claude-haiku-5-5");
    asked.tools = vec![Tool {
        name: "t".into(),
        description: String::new(),
        input_schema: json!({"type": "object", "x": deep}),
    }];
    client(&server).ask(asked.clone()).await.unwrap();
    asked.tools[0].input_schema["x"] = json!([asked.tools[0].input_schema["x"].clone()]);
    let error = client(&server).ask(asked).await.unwrap_err();
    assert_eq!(error, Refused::ToolSchema.into());
}

#[tokio::test]
async fn a_request_of_exactly_the_limit_is_sent() {
    let server = Server::start().await;
    let client1 = client(&server);
    client1.ask(request("claude-haiku-5-5")).await.unwrap();
    let size = serde_json::to_vec(&server.messages()[0].body)
        .unwrap()
        .len();
    for (limit, sent) in [(size, true), (size - 1, false)] {
        let mut config = config();
        config.max_request_bytes = limit;
        let result = with(&server, config, Tokens::default())
            .ask(request("claude-haiku-5-5"))
            .await;
        assert_eq!(result.is_ok(), sent, "{limit}");
    }
}

#[tokio::test]
async fn a_tool_loop_sends_back_what_the_model_said() {
    let server = Server::start().await;
    let mut said = reply("claude-haiku-5-5", usage(1, 1));
    said["content"] = json!([
        {"type": "thinking", "thinking": "", "signature": "sig"},
        {"type": "tool_use", "id": "toolu_1", "name": "look", "input": {"q": "x"}},
    ]);
    said["stop_reason"] = json!("tool_use");
    server.answer(Answer::ok(&said));
    let client = client(&server);
    let mut asked = request("claude-haiku-5-5");
    let reply = client.ask(asked.clone()).await.unwrap();
    assert_eq!(reply.stop_reason, StopReason::ToolUse);
    assert!(!format!("{reply:?}").contains("toolu_1"));
    asked.messages.push(reply.into());
    asked
        .messages
        .push(Message::User(vec![UserBlock::ToolResult {
            tool_use_id: "toolu_1".into(),
            content: "found".into(),
            is_error: true,
        }]));
    client.ask(asked).await.unwrap();
    let sent = &server.messages()[1].body["messages"];
    assert_eq!(sent[1]["role"], "assistant");
    assert_eq!(sent[1]["content"], said["content"]);
    assert_eq!(
        sent[2]["content"][0],
        json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": "found", "is_error": true})
    );
}

#[tokio::test]
async fn a_refusal_is_a_reply_with_no_content() {
    let server = Server::start().await;
    let mut said = reply("claude-haiku-5-5", usage(10, 2));
    said["stop_reason"] = json!("refusal");
    said["stop_details"] = json!({"type": "refusal", "category": "cyber", "explanation": "no"});
    server.answer(Answer::ok(&said).header("request-id", "req_9"));
    let reply = client(&server)
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    let shown = format!("{reply:?}");
    assert!(
        shown.contains("req_9") && shown.contains("Refusal"),
        "{shown}"
    );
    assert_eq!(reply.stop_reason, StopReason::Refusal);
    assert!(reply.content().is_empty());
    assert_eq!(reply.cost.micro_usd, 2);
    assert_eq!(reply.request_id.as_deref(), Some("req_9"));
}

#[tokio::test]
async fn each_stop_reason_is_told_apart() {
    let server = Server::start().await;
    let client = client(&server);
    let reasons = [
        ("max_tokens", StopReason::MaxTokens),
        ("stop_sequence", StopReason::StopSequence),
        ("pause_turn", StopReason::PauseTurn),
        (
            "model_context_window_exceeded",
            StopReason::ModelContextWindowExceeded,
        ),
        (
            "schema_enforcement_failed",
            StopReason::Other("schema_enforcement_failed".into()),
        ),
        ("something_new", StopReason::Other("something_new".into())),
    ];
    for (wire, expected) in reasons {
        let mut said = reply("claude-haiku-5-5", usage(1, 1));
        said["stop_reason"] = json!(wire);
        server.answer(Answer::ok(&said));
        let reply = client.ask(request("claude-haiku-5-5")).await.unwrap();
        assert_eq!(reply.stop_reason, expected);
        assert_eq!(reply.content().len(), 1);
    }
}

#[tokio::test]
async fn a_reply_without_a_stop_reason_is_unusable_and_priced() {
    let server = Server::start().await;
    let mut said = reply("claude-haiku-5-5", usage(10, 2));
    said["stop_reason"] = Value::Null;
    server.answer(Answer::ok(&said));
    let error = client(&server)
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap_err();
    assert!(error.may_have_been_billed());
    let ModelError::Unusable { cost, usage, .. } = error else {
        panic!("{error:?}");
    };
    assert_eq!(cost.micro_usd, 2);
    assert_eq!(
        usage,
        Usage {
            input: 10,
            output: 2,
            ..Usage::default()
        }
    );
}

#[tokio::test]
async fn a_fallback_is_priced_attempt_by_attempt_and_its_cut_off_calls_are_dropped() {
    let server = Server::start().await;
    let attempt = |kind: &str, model: &str, input: i64, output: i64| {
        json!({"type": kind, "model": model, "input_tokens": input, "output_tokens": output,
               "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0})
    };
    let mut usage = usage(400, 200);
    usage["iterations"] = json!([
        attempt("message", "claude-opus-5-6", 500, 100),
        attempt("fallback_message", "claude-sonnet-5-6", 400, 200),
    ]);
    // The message still names the model asked for, as a stream that fell back does.
    let mut said = reply("claude-opus-5-6", usage);
    let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "look", "input": {}});
    said["content"] = json!([
        {"type": "thinking", "thinking": "", "signature": "a"},
        {"type": "redacted_thinking", "data": "b"},
        call("toolu_cut"),
        {"type": "text", "text": "before"},
        {"type": "fallback", "from": {"model": "claude-opus-5-6"},
         "to": {"model": "claude-sonnet-5-6"}, "trigger": {"type": "refusal", "category": "cyber"}},
        call("toolu_kept"),
    ]);
    server.answer(Answer::ok(&said));
    let reply = client(&server)
        .ask(request("claude-opus-5-6"))
        .await
        .unwrap();
    assert_eq!(reply.model, "claude-sonnet-5-6");
    // 500*4 + 100*20 for the model that declined, 400*2 + 200*10 for the one that answered.
    assert_eq!(reply.cost.micro_usd, 4_000 + 2_800);
    assert!(!reply.cost.is_upper_estimate());
    assert_eq!(reply.usage.input, 900);
    assert_eq!(reply.usage.output, 300);
    let kinds: Vec<&str> = reply.content().iter().map(|block| block.kind()).collect();
    assert_eq!(kinds, ["fallback", "tool_use"]);
}

#[tokio::test]
async fn a_fallback_is_reported_whether_or_not_the_content_shows_it() {
    let server = Server::start().await;
    let client = client(&server);
    let marker = json!({"type": "fallback", "from": {"model": "claude-opus-5-6"},
        "to": {"model": "claude-sonnet-5-6"}, "trigger": {"type": "refusal", "category": null}});
    let attempt = |kind: &str| {
        json!([{"type": kind, "model": "claude-sonnet-5-6", "input_tokens": 1, "output_tokens": 1,
                "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}])
    };
    for (content, iterations, stop, answered) in [
        // The marker alone.
        (json!([marker]), Value::Null, "end_turn", true),
        // Sent straight to the other model: no marker, only the list.
        (json!([]), attempt("fallback_message"), "end_turn", true),
        // A refusal keeps no marker.
        (json!([marker]), Value::Null, "refusal", true),
        (json!([]), attempt("fallback_message"), "refusal", true),
        (json!([]), attempt("message"), "end_turn", false),
        (json!([]), Value::Null, "end_turn", false),
    ] {
        let mut used = usage(1, 1);
        used["iterations"] = iterations;
        let mut said = reply("claude-sonnet-5-6", used);
        said["content"] = content;
        said["stop_reason"] = json!(stop);
        server.answer(Answer::ok(&said));
        let reply = client.ask(request("claude-opus-5-6")).await.unwrap();
        assert_eq!(reply.fallback_answered, answered, "{said}");
    }
}

#[tokio::test]
async fn a_tool_call_with_a_reserved_key_is_not_handed_out() {
    let server = Server::start().await;
    let client = client(&server);
    let raw = "$serde_json::private::RawValue";
    let number = "$serde_json::private::Number";
    for input in [
        json!({raw: "{\"q\":1}"}),
        json!({number: "1"}),
        json!({"a": [{"b": {raw: "1"}}]}),
        json!({"a": [0, {raw: "1"}]}),
        json!({"a": {number: "x", "also": 1}}),
    ] {
        let mut said = reply("claude-haiku-5-5", usage(10, 2));
        said["content"] =
            json!([{"type": "tool_use", "id": "toolu_1", "name": "look", "input": input}]);
        said["stop_reason"] = json!("tool_use");
        server.answer(Answer::ok(&said));
        let error = client.ask(request("claude-haiku-5-5")).await.unwrap_err();
        assert!(error.may_have_been_billed());
        let ModelError::UnsafeToolInput { cost, .. } = error else {
            panic!("{input}: {error:?}");
        };
        assert_eq!(cost.micro_usd, 2);

        // Nor is such a call sent back.
        let call: BetaContentBlock = serde_json::from_value(said["content"][0].clone()).unwrap();
        let mut asked = request("claude-haiku-5-5");
        let last = asked.messages[0].clone();
        asked.messages.push(common::said(vec![call]));
        asked.messages.push(last);
        let refused = client.ask(asked).await.unwrap_err();
        assert_eq!(refused, Refused::Content.into(), "{input}");
    }
}

// The SDK turns a lone number key into a number as it decodes, so what a check reads and what an
// execution reads are the same number.
#[tokio::test]
async fn a_lone_number_key_reaches_the_caller_only_as_a_number() {
    let server = Server::start().await;
    let mut said = reply("claude-haiku-5-5", usage(10, 2));
    said["content"] = json!([{"type": "tool_use", "id": "toolu_1", "name": "look",
        "input": {"a": [0, {"$serde_json::private::Number": "1"}]}}]);
    said["stop_reason"] = json!("tool_use");
    server.answer(Answer::ok(&said));
    let reply = client(&server)
        .ask(request("claude-haiku-5-5"))
        .await
        .unwrap();
    let BetaContentBlock::ToolUse(call) = &reply.content()[0] else {
        panic!("{reply:?}");
    };
    assert_eq!(call.input, json!({"a": [0, 1]}));
    let round_tripped: Value =
        serde_json::from_str(&serde_json::to_string(&call.input).unwrap()).unwrap();
    assert_eq!(round_tripped, call.input);
}

#[tokio::test]
async fn a_streamed_tool_call_with_a_reserved_key_is_not_handed_out() {
    let server = Server::start().await;
    let mut start = reply("claude-haiku-5-5", usage(10, 1));
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    server.answer(Answer::sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": start}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block":
                   {"type": "tool_use", "id": "toolu_1", "name": "look", "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"\\u0024serde_json::private::RawValue\": \"1\"}"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                   "usage": {"output_tokens": 2}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]));
    let mut asked = request("claude-haiku-5-5");
    asked.max_tokens = 30_000;
    let error = client(&server).ask(asked).await.unwrap_err();
    assert!(
        matches!(error, ModelError::UnsafeToolInput { .. }),
        "{error:?}"
    );
}

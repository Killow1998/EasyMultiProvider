use emp_codex::merged_catalog::build_catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[test]
fn external_catalog_uses_service_names_without_changing_routes() {
    let mut config = json!({
        "catalog_show_context":false,
        "providers":[
            {"id":"service-1234abcd","name":"示例服务","protocol":"chat_completions"},
            {"id":"service-other","name":"Other service","protocol":"responses"}
        ],
        "models":[
            {"id":"service-1234abcd/deepseek","provider":"service-1234abcd","upstream_id":"deepseek"},
            {"id":"service-other/deepseek","provider":"service-other","upstream_id":"deepseek"}
        ]
    });
    let native = json!({"models":[]});
    let build = |config: &Value| build_catalog(config, &native, &BTreeMap::new(), &BTreeMap::new());
    let catalog = build(&config);
    let entries = catalog["models"].as_array().unwrap();
    let first = entries
        .iter()
        .find(|entry| entry["slug"] == "service-1234abcd/deepseek")
        .unwrap();
    let second = entries
        .iter()
        .find(|entry| entry["slug"] == "service-other/deepseek")
        .unwrap();
    assert_eq!(first["display_name"], "示例服务 · deepseek");
    assert_eq!(second["display_name"], "Other service · deepseek");

    config["providers"][0]["name"] = json!("新名称");
    let renamed = build(&config);
    let first = renamed["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "service-1234abcd/deepseek")
        .unwrap();
    assert_eq!(first["display_name"], "新名称 · deepseek");

    config["catalog_presentations"] =
        json!({"service-1234abcd/deepseek":{"catalog_alias":"My alias"}});
    let aliased = build(&config);
    let first = aliased["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "service-1234abcd/deepseek")
        .unwrap();
    assert_eq!(first["display_name"], "My alias");
}

#[test]
fn aggregate_default_name_matches_the_selected_external_model_family() {
    let config = json!({
        "catalog_show_context":false,
        "providers":[{"id":"service-first","name":"示例服务"},{"id":"service-second","name":"Other"}],
        "models":[
            {"id":"service-first/deepseek","provider":"service-first","upstream_id":"deepseek"},
            {"id":"service-second/deepseek","provider":"service-second","upstream_id":"deepseek"}
        ],
        "model_groups":[{"id":"auto/fixture","name_prefix":"auto",
            "sources":["service-first/deepseek","service-second/deepseek"]}]
    });
    let native = json!({"models":[]});
    let views = emp_codex::management_views::model_views(
        &config,
        &native,
        &BTreeMap::new(),
        &BTreeMap::new(),
        false,
        emp_state::official_registry::bundled_snapshot,
        None,
    );
    let family = views["catalog_families"]
        .as_array()
        .unwrap()
        .iter()
        .find(|family| family["id"] == "deepseek")
        .unwrap();
    assert_eq!(family["display_name"], "deepseek");
    let catalog = build_catalog(&config, &native, &BTreeMap::new(), &BTreeMap::new());
    let aggregate = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "auto/fixture")
        .unwrap();
    assert_eq!(aggregate["display_name"], "auto · deepseek");
}

#[test]
fn aggregate_picker_entries_follow_their_sources_and_keep_stable_routes() {
    let native = json!({"models":[
        {"slug":"gpt-6-astra","display_name":"Astra","visibility":"list","supported_in_api":true,"context_window":128000},
        {"slug":"gpt-6.1-terra","display_name":"Terra","visibility":"list","supported_in_api":true,"context_window":128000}
    ]});
    let mut config = json!({
        "catalog_show_context":false,
        "accounts":[{"id":"zhou","prefix":"zhou","name":"zhou","auth_file":"fixture"}],
        "catalog_family_presentations":{"gpt-6-astra":{"catalog_alias":"⭐"}},
        "model_groups":[
            {"id":"auto/first","name_prefix":"auto222","sources":["gpt-6-astra","zhou/gpt-6-astra"]},
            {"id":"auto/second","name_prefix":"auto333","sources":["gpt-6-astra","zhou/gpt-6-astra"]},
            {"id":"auto/legacy","name":"旧路由","sources":["gpt-6-astra","zhou/gpt-6-astra"]}
        ]
    });
    let build = |config: &Value| build_catalog(config, &native, &BTreeMap::new(), &BTreeMap::new());
    let catalog = build(&config);
    let models = catalog["models"].as_array().unwrap();
    let start = models
        .iter()
        .position(|model| model["slug"] == "gpt-6-astra")
        .unwrap();
    let sequence: Vec<_> = models[start..start + 5]
        .iter()
        .map(|model| {
            (
                model["slug"].as_str().unwrap(),
                model["display_name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sequence,
        [
            ("gpt-6-astra", "⭐"),
            ("zhou/gpt-6-astra", "zhou · ⭐"),
            ("auto/first", "auto222 · ⭐"),
            ("auto/second", "auto333 · ⭐"),
            ("auto/legacy", "旧路由")
        ]
    );
    config["catalog_family_presentations"]["gpt-6-astra"]["catalog_alias"] = json!("☀");
    config["model_groups"][1]["name_prefix"] = json!("");
    let renamed = build(&config);
    let models = renamed["models"].as_array().unwrap();
    assert_eq!(
        models
            .iter()
            .find(|model| model["slug"] == "auto/first")
            .unwrap()["display_name"],
        "auto222 · ☀"
    );
    assert_eq!(
        models
            .iter()
            .find(|model| model["slug"] == "auto/second")
            .unwrap()["display_name"],
        "☀"
    );
}

#[test]
fn ultra_override_preserves_the_harness_and_tracks_supported_subscription_efforts() {
    let model = json!({"slug":"gpt-ultra","display_name":"Ultra fixture","visibility":"list",
        "default_reasoning_level":"high","multi_agent_reasoning_effort":"xhigh","multi_agent_version":"v2",
        "model_messages":{"multi_agent":{"mode":"official"}},
        "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"},{"effort":"xhigh"},{"effort":"ultra"}]});
    let native = json!({"models":[model]});
    let accounts = BTreeMap::from([("sub".into(), native.clone())]);
    let mut config = json!({"accounts":[{"id":"sub","prefix":"sub","auth_file":"fixture"}],
        "providers":[{"id":"external","protocol":"responses"}],
        "models":[{"id":"external/gpt-ultra","provider":"external","upstream_id":"gpt-ultra","reasoning_levels":["low","high","ultra"]}],
        "catalog_presentations":{"gpt-ultra":{"catalog_alias":"Native alias"},"sub/gpt-ultra":{"catalog_alias":"Imported alias"}},
        "ultra_reasoning_efforts":{"gpt-ultra":"low"}});
    let build =
        |config: &Value, native: &Value| build_catalog(config, native, &accounts, &BTreeMap::new());
    let mut baseline_config = config.clone();
    baseline_config["ultra_reasoning_efforts"] = json!({});
    let baseline = build(&baseline_config, &native);
    let overridden = build(&config, &native);
    let mut expected = baseline.clone();
    for entry in expected["models"].as_array_mut().unwrap() {
        if entry["slug"] != "external/gpt-ultra" {
            entry["multi_agent_reasoning_effort"] = json!("low");
        }
    }
    assert_eq!(
        overridden, expected,
        "Only the subscription Ultra mapping changes"
    );
    assert_ne!(
        emp_state::catalog_etag(&overridden),
        emp_state::catalog_etag(&baseline)
    );
    let views = emp_codex::management_views::model_views(
        &config,
        &native,
        &accounts,
        &BTreeMap::new(),
        false,
        emp_state::official_registry::bundled_snapshot,
        None,
    );
    for entry in views["catalog_models"].as_array().unwrap() {
        assert_eq!(
            entry["ultra_default_effort"],
            if entry["source_type"] == "provider" {
                Value::Null
            } else {
                json!("xhigh")
            }
        );
        assert_eq!(
            entry["ultra_reasoning_levels"],
            if entry["source_type"] == "provider" {
                json!([])
            } else {
                json!(["low", "high", "xhigh"])
            }
        );
    }
    for value in ["max", "ultra", "unknown"] {
        config["ultra_reasoning_efforts"]["gpt-ultra"] = json!(value);
        assert_eq!(
            build(&config, &native),
            baseline,
            "Unsupported override {value} uses official metadata"
        );
    }
    config["ultra_reasoning_efforts"] = json!({});
    assert_eq!(build(&config, &native), baseline);
    config["ultra_reasoning_efforts"]["gpt-ultra"] = json!("low");
    let mut refreshed = native.clone();
    refreshed["models"][0]["supported_reasoning_levels"] =
        json!([{"effort":"high"},{"effort":"ultra"}]);
    refreshed["models"][0]["multi_agent_reasoning_effort"] = json!("high");
    let catalog = build(&config, &refreshed);
    assert_eq!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == "gpt-ultra")
            .unwrap()["multi_agent_reasoning_effort"],
        "high"
    );
    refreshed["models"][0]["supported_reasoning_levels"] =
        json!([{"effort":"low"},{"effort":"high"}]);
    let catalog = build(&config, &refreshed);
    assert_eq!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == "gpt-ultra")
            .unwrap()["multi_agent_reasoning_effort"],
        "high"
    );
}

#[test]
fn claude_model_picker_uses_cli_defaults_with_model_specific_effort_levels() {
    for (id, default, count) in [
        ("claude-haiku-5-5", "medium", 5),
        ("claude-sonnet-5-5", "medium", 5),
        ("claude-opus-5-5", "medium", 5),
        ("claude-fable-5-1", "high", 5),
        ("claude-opus-5", "high", 5),
        ("claude-sonnet-5", "high", 5),
        ("claude-fable-5", "high", 5),
        ("claude-opus-4-8", "high", 5),
        ("claude-opus-4-7", "xhigh", 5),
        ("claude-opus-4-6", "high", 4),
        ("claude-sonnet-4-6", "high", 4),
    ] {
        let raw = json!({"providers":[{"id":"claude","protocol":"anthropic_messages",
            "execution_backend":"claude_cli","auth_mode":"api_key","base_url":"https://example.invalid"}],
            "models":[{"id":format!("claude/{id}"),"provider":"claude","upstream_id":id}]});
        let config = emp_state::normalize_configuration(Some(&raw)).unwrap();
        let catalog = build_catalog(
            &config,
            &json!({"models":[]}),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let model = &catalog["models"][0];
        assert_eq!(model["default_reasoning_level"], default, "{id}");
        assert_eq!(
            model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            count,
            "{id}"
        );
    }
}

#[test]
fn claude_default_stays_within_restricted_efforts_and_does_not_change_http_models() {
    let mut raw = json!({"providers":[{"id":"claude","execution_backend":"claude_cli"}],
        "models":[{"id":"claude/model","provider":"claude","upstream_id":"claude-haiku-5-5",
            "reasoning_levels":["low","high"]}]});
    let catalog = build_catalog(
        &raw,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "low");
    raw["providers"][0]["execution_backend"] = json!("http");
    raw["models"][0]["reasoning_levels"] = json!(["low", "medium", "high", "xhigh", "max"]);
    let catalog = build_catalog(
        &raw,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
}

#[test]
fn external_catalog_keeps_coding_template_without_native_entitlements() {
    let config = json!({
        "accounts":[{"id":"other","prefix":"other","auth_file":"fixture"}],
        "providers":[{"id":"demo","protocol":"chat_completions"}],
        "models":[{"id":"demo/model","provider":"demo","upstream_id":"model","context_window":256000,"reasoning_levels":[]}]
    });
    let native = json!({"models":[{
        "slug":"native", "base_instructions":"coding", "model_messages":{"tools":{
            "history":{"read_item":{"description":"catalog history","parameters":"{}"}},
            "notes":{"read_file":{"description":"","parameters":"{}"}},
            "context_management":{"new_context":{"description":"catalog context"}}
        },"unknown_future":"private","async_compaction":{"before_suffix":"start","after_suffix":"end"}},
        "defer_skill_tools":true,"short_skill_tool_descriptions":false,"defer_environment_context":true,
        "available_access_programs":["native entitlement"],"supports_reasoning_summary_parameter":true,
        "multi_agent_version":"orchestrator", "truncation_policy":{"mode":"tokens","limit":12000}
    }]});
    let accounts = BTreeMap::from([("other".into(), native.clone())]);
    let catalog = build_catalog(&config, &native, &accounts, &BTreeMap::new());
    for id in ["native", "other/native"] {
        let entry = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == id)
            .unwrap();
        for key in [
            "model_messages",
            "defer_skill_tools",
            "short_skill_tool_descriptions",
            "defer_environment_context",
        ] {
            assert_eq!(entry[key], native["models"][0][key], "{id}: {key}");
        }
    }
    let external = catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["slug"] == "demo/model")
        .expect("external");
    assert_eq!(external["base_instructions"], "coding");
    // Codex keeps 95% of the window for input, so 256000 shows as 243K.
    assert_eq!(external["display_name"], "[ 243K]  demo/model");
    assert!(external.get("available_access_programs").is_none());
    assert_eq!(external["multi_agent_version"], Value::Null);
    assert_eq!(
        external["model_messages"],
        json!({"tools":native["models"][0]["model_messages"]["tools"]})
    );
    assert_eq!(external["supported_reasoning_levels"], json!([]));
    assert_eq!(
        external["truncation_policy"],
        native["models"][0]["truncation_policy"]
    );
}

#[test]
fn external_catalog_without_a_native_template_has_codex_required_truncation_policy() {
    let config = json!({
        "providers":[{"id":"demo","execution_backend":"claude_cli"}],
        "models":[{"id":"demo/sonnet","provider":"demo"}]
    });
    for native in [json!({"models":[]}), json!({"models":[{"slug":"native"}]})] {
        let catalog = build_catalog(&config, &native, &BTreeMap::new(), &BTreeMap::new());
        let model = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "demo/sonnet")
            .unwrap();
        // Codex model_info_from_slug uses 10,000 bytes for unknown models.
        assert_eq!(
            model["truncation_policy"],
            json!({"mode":"bytes","limit":10000})
        );
    }
}

#[test]
fn claude_cli_catalog_keeps_known_images_but_not_unproven_image_detail_or_other_modalities() {
    let config = json!({
        "providers":[{"id":"demo","protocol":"anthropic_messages","execution_backend":"claude_cli"}],
        "models":[{
            "id":"demo/model",
            "provider":"demo",
            "input_modalities":["text","image","audio","video"],
            "supports_image_detail_original":true
        }]
    });
    let native = json!({"models":[]});

    let claude_catalog = build_catalog(&config, &native, &BTreeMap::new(), &BTreeMap::new());
    let claude_model = claude_catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["slug"] == "demo/model")
        .expect("Claude CLI model");
    assert_eq!(claude_model["input_modalities"], json!(["text", "image"]));
    assert_eq!(claude_model["supports_image_detail_original"], false);

    let mut http_config = config.clone();
    http_config["providers"][0]["execution_backend"] = json!("http");
    let http_catalog = build_catalog(&http_config, &native, &BTreeMap::new(), &BTreeMap::new());
    let http_model = http_catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["slug"] == "demo/model")
        .expect("HTTP model");
    assert_eq!(http_model["input_modalities"], json!(["text", "image"]));
    assert_eq!(http_model["supports_image_detail_original"], true);
    assert_eq!(
        config["models"][0]["input_modalities"],
        json!(["text", "image", "audio", "video"])
    );
    assert_eq!(config["models"][0]["supports_image_detail_original"], true);
}

#[test]
fn claude_cli_catalog_does_not_invent_image_support_when_not_advertised() {
    let config = json!({
        "providers":[{"id":"demo","protocol":"anthropic_messages","execution_backend":"claude_cli"}],
        "models":[{"id":"demo/text-only","provider":"demo","input_modalities":["text","audio","video"]}]
    });
    let catalog = build_catalog(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let model = catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["slug"] == "demo/text-only")
        .expect("text-only model");

    assert_eq!(model["input_modalities"], json!(["text"]));
    assert_eq!(
        config["models"][0]["input_modalities"],
        json!(["text", "audio", "video"])
    );
}

#[test]
fn claude_login_configuration_generates_a_credential_free_codex_route() {
    let config = emp_state::normalize_configuration(Some(&json!({
        "providers":[{
            "id":"claude-local",
            "protocol":"anthropic_messages",
            "execution_backend":"claude_cli",
            "auth_mode":"claude_login"
        }],
        "models":[{
            "id":"claude-local/sonnet",
            "provider":"claude-local",
            "upstream_id":"sonnet",
            "input_modalities":["text"]
        }]
    })))
    .expect("local login configuration");
    let catalog = build_catalog(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let model = catalog["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["slug"] == "claude-local/sonnet")
        .expect("Codex picker route");

    assert_eq!(model["input_modalities"], json!(["text"]));
    assert!(model.get("api_key").is_none());
    assert!(model.get("api_key_file").is_none());
}

#[test]
fn global_context_preference_changes_only_labels_for_every_catalog_source() {
    let config = json!({
        "accounts":[{"id":"subscription","name":"Account","prefix":"sub","auth_file":"credentials"}],
        "providers":[{"id":"demo","protocol":"chat_completions"}],
        "models":[{"id":"demo/model","provider":"demo","upstream_id":"model","context_window":6400,"display_name":"Provider model","description":"Provider description"}],
        "catalog_presentations":{
            "native-model":{"catalog_alias":"Native alias","show_context":true},
            "sub/chat":{"catalog_alias":"Account alias","show_context":false},
            "demo/model":{"catalog_alias":"Provider alias","show_context":false,"reasoning_summary":"show"}
        }
    });
    let native = json!({"models":[{
        "slug":"native-model","display_name":"Native model","description":"Native description",
        "context_window":1600,"visibility":"list","supported_in_api":true
    }]});
    let account_catalogs = BTreeMap::from([(
        "subscription".to_owned(),
        json!({"models":[{
            "slug":"chat","display_name":"Chat model","description":"Account model",
            "context_window":3200,"visibility":"list","supported_in_api":true
        }]}),
    )]);

    let mut hidden_config = config.clone();
    hidden_config["catalog_show_context"] = json!(false);
    let hidden = build_catalog(&hidden_config, &native, &account_catalogs, &BTreeMap::new());
    let default_visible = build_catalog(&config, &native, &account_catalogs, &BTreeMap::new());

    for route in ["native-model", "sub/chat", "demo/model"] {
        let hidden_model = hidden["models"]
            .as_array()
            .expect("models")
            .iter()
            .find(|model| model["slug"] == route)
            .unwrap_or_else(|| panic!("hidden model {route}"));
        let visible_model = default_visible["models"]
            .as_array()
            .expect("models")
            .iter()
            .find(|model| model["slug"] == route)
            .unwrap_or_else(|| panic!("visible model {route}"));
        assert!(
            !hidden_model["display_name"]
                .as_str()
                .unwrap()
                .starts_with('[')
        );
        assert!(
            !hidden_model["description"]
                .as_str()
                .unwrap()
                .contains("Context ")
        );
        assert!(
            visible_model["display_name"]
                .as_str()
                .unwrap()
                .starts_with('[')
        );
        assert!(
            visible_model["description"]
                .as_str()
                .unwrap()
                .contains("Context ")
        );
        assert!(
            hidden_model["context_window"]
                .as_u64()
                .is_some_and(|value| value > 0)
        );
        assert_eq!(
            hidden_model["default_reasoning_summary"],
            visible_model["default_reasoning_summary"]
        );
        for field in ["context_window", "max_context_window"] {
            assert_eq!(hidden_model[field], visible_model[field], "{route} {field}");
        }
    }

    for (route, alias) in [
        ("native-model", "Native alias"),
        ("sub/chat", "Account · Account alias"),
        ("demo/model", "Provider alias"),
    ] {
        assert!(
            hidden["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["slug"] == route)
                .unwrap()["display_name"]
                .as_str()
                .unwrap()
                .contains(alias)
        );
        assert!(
            default_visible["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["slug"] == route)
                .unwrap()["display_name"]
                .as_str()
                .unwrap()
                .contains(alias)
        );
    }
}

#[test]
fn claude_picker_receives_all_efforts_and_images_after_loading_sparse_saved_models() {
    let config = emp_state::normalize_configuration(Some(&json!({
        "providers":[{"id":"cpa","base_url":"https://cpa.example.invalid/v1",
            "execution_backend":"claude_cli","protocol":"anthropic_messages"}],
        "models":[{"id":"cpa/claude-sonnet-5-5","provider":"cpa","upstream_id":"claude-sonnet-5-5"}]
    })))
    .unwrap();
    let catalog = build_catalog(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let model = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "cpa/claude-sonnet-5-5")
        .unwrap();
    assert_eq!(model["input_modalities"], json!(["text", "image"]));
    let efforts: Vec<_> = model["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max"]);
}

#[test]
fn claude_46_picker_recovers_legal_efforts_and_default_from_unknown_saved_capabilities() {
    let config = emp_state::normalize_configuration(Some(&json!({
        "providers":[{"id":"cpa","base_url":"https://cpa.example.invalid/v1",
            "execution_backend":"claude_cli","protocol":"anthropic_messages"}],
        "models":(["claude-opus-4-6", "claude-sonnet-4-6"].map(|id| json!({
            "id":format!("cpa/{id}"), "provider":"cpa", "upstream_id":id,
            "supports_reasoning":null, "reasoning_levels":[], "reasoning_control":"",
            "capability_sources":{"reasoning_levels":{"source":"unknown"}}
        })))
    })))
    .unwrap();
    let catalog = build_catalog(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    for model in catalog["models"].as_array().unwrap() {
        let levels: Vec<_> = model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect();
        assert_eq!(levels, ["low", "medium", "high", "max"]);
        assert_eq!(model["default_reasoning_level"], "high");
        assert!(levels.contains(&model["default_reasoning_level"].as_str().unwrap()));
    }
    assert_eq!(catalog["models"].as_array().unwrap().len(), 2);
}

#[test]
fn retained_and_reference_models_keep_history_metadata_without_picker_recommendations() {
    let config = json!({"accounts":[
        {"id":"free","name":"Free","prefix":"free","auth_file":"fixture.json","quota":{"plan_type":"free"}},
        {"id":"reference","name":"Reference","prefix":"reference","auth_file":"reference.json"}
    ]});
    let native =
        json!({"models":[{"slug":"gpt-6.2-sol","visibility":"list","supported_in_api":true}]});
    let account = json!({"models":[
        {"slug":"gpt-6.1-sol","visibility":"list","supported_in_api":true},
        {"slug":"gpt-6-astra","visibility":"list","supported_in_api":true,"_emp_catalog_retained":true}
    ]});
    let mut reference = native.clone();
    reference["_emp_catalog_origin"] = json!("reference");
    let catalog = build_catalog(
        &config,
        &native,
        &BTreeMap::from([("free".into(), account), ("reference".into(), reference)]),
        &BTreeMap::new(),
    );
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(
        models
            .iter()
            .find(|model| model["slug"] == "free/gpt-6.1-sol")
            .unwrap()["visibility"],
        "list",
        "the actual account catalog wins over assumptions about the Free plan"
    );
    for route in ["free/gpt-6-astra", "reference/gpt-6.2-sol"] {
        let retained = models
            .iter()
            .find(|model| model["slug"] == route)
            .expect("existing sessions retain model metadata");
        assert_eq!(retained["visibility"], "hide");
        assert_eq!(retained["supported_in_api"], true);
    }
}

#[test]
fn codex_pool_uses_the_exact_picker_profile_without_adding_subscription_routes() {
    let reference = json!({"slug":"test-pool", "visibility":"list", "context_window":272000,
        "defer_skill_tools":true,"short_skill_tool_descriptions":false,"defer_environment_context":true,
        "model_messages":{"async_compaction":{"before_suffix":"before","after_suffix":"after"}},
        "max_context_window":872000,"effective_context_window_percent":95,
        "supported_reasoning_levels":[{"effort":"high"},{"effort":"max"},{"effort":"ultra"}],
        "default_reasoning_level":"high","multi_agent_reasoning_effort":"max","multi_agent_version":"v2",
        "additional_speed_tiers":["fast"], "service_tiers":[{"id":"priority","name":"Fast"}]});
    let native = json!({"models":[reference]});
    let mut config = json!({
        "native_hidden_models":["test-pool"],
        "providers":[{"id":"pool","protocol":"responses","cpa":"codex"}],
        "models":[{"id":"pool/test-pool","provider":"pool","upstream_id":"test-pool",
          "context_window":1050000,"reasoning_levels":["low"],
          "capability_sources":{"context_window":{"source":"manual"},"reasoning_levels":{"source":"manual"}}},
          {"id":"pool/alias","provider":"pool","upstream_id":"alias","family_id":"test-pool"}],
        "ultra_reasoning_efforts":{"test-pool":"high"}});
    let build = |config: &Value| build_catalog(config, &native, &BTreeMap::new(), &BTreeMap::new());
    let catalog = build(&config);
    let entries = catalog["models"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let pool = entries
        .iter()
        .find(|entry| entry["slug"] == "pool/test-pool")
        .unwrap();
    for key in [
        "context_window",
        "max_context_window",
        "effective_context_window_percent",
        "supported_reasoning_levels",
        "default_reasoning_level",
        "multi_agent_version",
        "service_tiers",
        "additional_speed_tiers",
    ] {
        assert_eq!(pool[key], reference[key], "{key}");
    }
    assert_eq!(pool["multi_agent_reasoning_effort"], "high");
    let alias = entries
        .iter()
        .find(|entry| entry["slug"] == "pool/alias")
        .unwrap();
    for key in [
        "defer_skill_tools",
        "short_skill_tool_descriptions",
        "defer_environment_context",
    ] {
        assert_eq!(pool[key], reference[key]);
        assert!(alias.get(key).is_none());
    }
    assert_eq!(
        pool["model_messages"]["async_compaction"],
        reference["model_messages"]["async_compaction"]
    );
    assert!(alias["model_messages"]["async_compaction"].is_null());
    assert_eq!(alias["service_tiers"], json!([]));
    assert!(alias.get("context_window").is_none());

    let model = &mut config["models"][0];
    model["codex_context_window"] = json!(500000);
    model["codex_max_context_window"] = json!(451000);
    model["reasoning_levels"] = json!(["high"]);
    model["capability_sources"]["reasoning_levels"]["source"] = json!("advertised");
    let catalog = build(&config);
    let pool = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "pool/test-pool")
        .unwrap();
    assert_eq!(pool["context_window"], 451000);
    assert_eq!(pool["max_context_window"], 451000);
    assert_eq!(
        pool["supported_reasoning_levels"].as_array().unwrap().len(),
        1
    );
    assert!(pool["multi_agent_reasoning_effort"].is_null());
}

#[test]
fn bundled_codex_capabilities_only_apply_to_cpa_and_display_matches_request_tier() {
    let bundled = json!({"models":[
        {"slug":"exact","context_window":272000,"max_context_window":872000,
            "service_tiers":[{"id":"priority","name":"Fast","description":"Faster"}]},
        {"slug":"display-only","additional_speed_tiers":["fast"],"service_tiers":[]},
    ]});
    let config = json!({
        "providers":[{"id":"pool","cpa":"codex"},{"id":"external"}],
        "models":[
            {"id":"pool/exact","provider":"pool","upstream_id":"exact"},
            {"id":"pool/denied","provider":"pool","upstream_id":"exact","codex_priority":false},
            {"id":"pool/display","provider":"pool","upstream_id":"display-only"},
            {"id":"pool/unmatched","provider":"pool","upstream_id":"unmatched",
                "context_window":300000,"codex_max_context_window":169900},
            {"id":"external/exact","provider":"external","upstream_id":"exact"},
        ]
    });
    let result = emp_codex::merged_catalog::build_catalog_with_origins(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
        emp_state::official_registry::bundled_snapshot,
        Some(&bundled),
        None,
    );
    let rows = result["models"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    let entry = |slug: &str| rows.iter().find(|entry| entry["slug"] == slug).unwrap();
    assert_eq!(entry("pool/exact")["context_window"], 272000);
    assert_eq!(entry("pool/exact")["max_context_window"], 872000);
    assert_eq!(entry("pool/unmatched")["context_window"], 169900);
    assert_eq!(entry("pool/unmatched")["max_context_window"], 169900);
    assert_eq!(entry("pool/exact")["service_tiers"][0]["id"], "priority");
    assert_eq!(
        entry("pool/exact")["additional_speed_tiers"],
        json!(["fast"])
    );
    for route in ["pool/denied", "pool/display", "external/exact"] {
        assert_eq!(entry(route)["service_tiers"], json!([]));
        assert_eq!(entry(route)["additional_speed_tiers"], json!([]));
    }
    assert!(entry("external/exact").get("context_window").is_none());
}

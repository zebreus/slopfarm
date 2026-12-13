//! Images, audio and files go only to models that take them, as the providers' model
//! lists and the configuration say, whichever way a consumer names the model; and the
//! model list names the input that each model takes. Against a mock OpenRouter and a
//! mock provider of the plain dialect.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use common::{Setup, age_model_lists, completion, json, serve, temp_dir};

/// The `<provider>/<model>` of each request that a provider answered.
type Seen = Arc<Mutex<Vec<String>>>;

/// OpenRouter with a model that takes text only, one that takes images, and one that its
/// list says takes images but whose endpoints turn them away. It answers for its list
/// once; later requests for it stall. `lists` counts them all.
fn openrouter(seen: Seen, lists: Arc<AtomicUsize>) -> Router {
    let model = |id: &str, input: Value| {
        json!({"id": id, "context_length": 100_000,
            "architecture": {"input_modalities": input, "output_modalities": ["text"], "tokenizer": "Other"}})
    };
    let list = json!({"data": [
        model("lab/text", json!(["text"])),
        model("lab/vision", json!(["text", "image"])),
        model("lab/stale", json!(["text", "image"])),
    ]});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let model = body["model"].as_str().unwrap().to_owned();
        if model == "lab/stale" && body["messages"].to_string().contains("image_url") {
            // As OpenRouter answers, seen live on 2026-12-09.
            let error = json!({"error": {"message": "No endpoints found that support image input", "code": 404}});
            return (StatusCode::NOT_FOUND, axum::Json(error)).into_response();
        }
        seen.lock().unwrap().push(format!("router/{model}"));
        completion(&model, "ok", Value::Null)
    };
    let list = move || async move {
        if lists.fetch_add(1, Ordering::Relaxed) > 0 {
            std::future::pending::<()>().await;
        }
        axum::Json(list)
    };
    Router::new()
        .route("/v1/models", get(list))
        .route("/v1/chat/completions", post(chat))
}

/// A provider of the plain dialect whose list names only its models. Its `poor` turns
/// audio away as OpenRouter does for a key with too little left of its limit.
fn plain(seen: Seen) -> Router {
    let list = json!({"object": "list", "data": [{"id": "pro", "object": "model"}, {"id": "core", "object": "model"},
        {"id": "poor", "object": "model"}]});
    let chat = move |axum::Json(body): axum::Json<Value>| async move {
        let model = body["model"].as_str().unwrap().to_owned();
        if model == "poor" && body["messages"].to_string().contains("input_audio") {
            let error = json!({"error": {"message": "This request requires at least $0.50 in balance for audio.", "code": 402}});
            return (StatusCode::PAYMENT_REQUIRED, axum::Json(error)).into_response();
        }
        seen.lock().unwrap().push(format!("plain/{model}"));
        completion(&model, "ok", Value::Null)
    };
    Router::new()
        .route("/v1/models", get(move || async move { axum::Json(list) }))
        .route("/v1/chat/completions", post(chat))
}

/// A gateway in front of both, where the configuration says that the plain provider's
/// `pro` takes no images.
async fn setup() -> Setup<Seen> {
    let seen = Seen::default();
    let router = serve(openrouter(seen.clone(), Arc::default())).await;
    let plain = serve(plain(seen.clone())).await;
    let config = format!(
        r#"
        [providers.router]
        base_url = "{router}"
        dialect = "openrouter"
        [providers.plain]
        base_url = "{plain}"
        [providers.plain.models.pro]
        lacks = ["images"]
        [aliases]
        look = ["router/lab/text", "router/lab/vision"]
        blind = ["router/lab/text", "plain/pro"]
        stale = ["router/lab/stale", "router/lab/vision"]
        hear = ["plain/poor", "plain/core"]
        "r/*" = "router/*"
        "#
    );
    Setup::new(seen, temp_dir(), &config).await
}

/// A message with an image.
fn image() -> Value {
    json!([{"type": "text", "text": "What is this?"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}])
}

/// A message with a recording.
fn audio() -> Value {
    json!([{"type": "text", "text": "What is said?"},
        {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}])
}

async fn ask(setup: &Setup<Seen>, model: &str, content: Value) -> Response {
    let body = json!({"model": model, "messages": [{"role": "user", "content": content}]});
    setup.post(None, &body).await
}

fn answered(setup: &Setup<Seen>) -> Vec<String> {
    setup.mock.lock().unwrap().clone()
}

/// The status and the attempts of each request, oldest first.
async fn journaled(setup: Setup<Seen>) -> Vec<(u16, u32)> {
    (setup.records().await.iter()).map(|r| (r.status, r.attempts)).collect()
}

#[tokio::test]
async fn images_go_only_to_models_that_take_them() {
    let setup = setup().await;
    // An alias skips a target whose model takes no images.
    assert_eq!(ask(&setup, "look", image()).await.status(), StatusCode::OK);
    assert_eq!(ask(&setup, "look", "hi".into()).await.status(), StatusCode::OK);
    assert_eq!(
        ask(&setup, "internal/plain/core", image()).await.status(),
        StatusCode::OK
    );
    assert_eq!(answered(&setup), ["router/lab/vision", "router/lab/text", "plain/core"]);

    // A model that takes none, as its list or the configuration says, gets none.
    for (model, last) in [
        ("internal/router/lab/text", "router/lab/text"),
        ("internal/plain/pro", "plain/pro"),
        ("blind", "plain/pro"),
    ] {
        let response = ask(&setup, model, image()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{model}");
        let error = json(response).await["error"].clone();
        assert_eq!(
            (error["code"].as_str(), error["param"].as_str()),
            (Some("unsupported_feature"), Some("images"))
        );
        assert!(error["message"].as_str().unwrap().contains(last), "{error}");
    }
    assert_eq!(answered(&setup).len(), 3, "nothing more reached a provider");
    // Without an attempt at a model that takes none.
    let journaled = journaled(setup).await;
    assert_eq!(journaled, [(200, 1), (200, 1), (200, 1), (400, 0), (400, 0), (400, 0)]);
}

/// Requests never wait for a model list: after a restart, they go by the list that the
/// database kept, while that list, due again, is fetched in the background.
#[tokio::test]
async fn requests_go_by_the_kept_list_while_it_is_fetched_again() {
    let (seen, lists) = (Seen::default(), Arc::new(AtomicUsize::new(0)));
    let router = serve(openrouter(seen.clone(), lists.clone())).await;
    let config = format!("[providers.router]\nbase_url = \"{router}\"\ndialect = \"openrouter\"");
    let dir = temp_dir();
    Setup::new(seen.clone(), dir.clone(), &config).await.records().await;
    age_model_lists(&dir).await;

    let started = Instant::now();
    let setup = Setup::new(seen, dir, &config).await;
    let response = ask(&setup, "internal/router/lab/text", image()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "it takes no images");
    assert_eq!(
        ask(&setup, "internal/router/lab/vision", image()).await.status(),
        StatusCode::OK
    );
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(lists.load(Ordering::Relaxed), 2, "the list is fetched again and stalls");
}

#[tokio::test]
async fn a_model_that_turns_images_away_is_skipped_without_a_cooldown() {
    let setup = setup().await;
    // The list says the model takes images; its endpoints turn them away.
    assert_eq!(ask(&setup, "stale", image()).await.status(), StatusCode::OK);
    // It answers text at once: it does not cool down for every chat.
    assert_eq!(ask(&setup, "stale", "hi".into()).await.status(), StatusCode::OK);
    assert_eq!(answered(&setup), ["router/lab/vision", "router/lab/stale"]);
    // Named directly, it gets slopfarm's error.
    let response = ask(&setup, "internal/router/lab/stale", image()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json(response).await["error"].clone();
    assert_eq!(
        (error["code"].as_str(), error["param"].as_str()),
        (Some("unsupported_feature"), Some("images"))
    );
    assert_eq!(journaled(setup).await, [(200, 2), (200, 1), (400, 1)]);
}

#[tokio::test]
async fn any_provider_that_turns_audio_away_is_skipped_without_a_cooldown() {
    let setup = setup().await;
    assert_eq!(ask(&setup, "hear", audio()).await.status(), StatusCode::OK);
    // It answers text at once: it does not cool down for every chat.
    assert_eq!(ask(&setup, "hear", "hi".into()).await.status(), StatusCode::OK);
    assert_eq!(answered(&setup), ["plain/core", "plain/poor"]);
    let error = json(ask(&setup, "internal/plain/poor", audio()).await).await["error"].clone();
    assert_eq!(
        (error["code"].as_str(), error["param"].as_str()),
        (Some("unsupported_feature"), Some("audio_input"))
    );
    assert_eq!(journaled(setup).await, [(200, 2), (200, 1), (400, 1)]);
}

#[tokio::test]
async fn the_model_list_names_the_input_each_model_takes() {
    let setup = setup().await;
    let list = setup.models(None).await;
    let listed = |id: &str| {
        list.iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
    };
    let input = |id: &str| listed(id)["architecture"]["input_modalities"].clone();
    assert_eq!(input("internal/router/lab/text"), json!(["text"]));
    assert_eq!(input("internal/router/lab/vision"), json!(["text", "image"]));
    assert_eq!(input("internal/plain/pro"), json!(["text", "audio", "file"]));
    assert_eq!(input("internal/plain/core"), json!(["text", "image", "audio", "file"]));
    // An alias takes what some of its targets take.
    assert_eq!(input("look"), json!(["text", "image"]));
    assert_eq!(input("blind"), json!(["text", "audio", "file"]));
    assert_eq!(input("r/lab/vision"), json!(["text", "image"]));
    // The rest of what the provider lists stays.
    let text = listed("internal/router/lab/text");
    assert_eq!(
        (&text["architecture"]["tokenizer"], &text["context_length"]),
        (&json!("Other"), &json!(100_000))
    );

    // One by one, the same.
    for id in ["look", "internal/router/lab/text", "r/lab/vision", "internal/plain/pro"] {
        let path = format!("/v1/models/{id}");
        let model = json(setup.call(Method::GET, &path, None, Body::empty()).await).await;
        assert_eq!(model["architecture"]["input_modalities"], input(id), "{id}");
    }
}

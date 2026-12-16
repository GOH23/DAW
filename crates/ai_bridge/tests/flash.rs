use ai_bridge::flash::{Flash, Request};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

fn options() -> Request {
    serde_json::from_value(json!({"caption":"Jazz trio","duration":10,"seed":7,"bpm":96})).unwrap()
}

fn routes() -> Router {
    Router::new()
        .route(
            "/api/identity",
            get(async || Json(json!({"service":"acemusic","version":"0.3.0"}))),
        )
        .route(
            "/api/info",
            get(async || Json(json!({"readiness":"ready","model":"flash"}))),
        )
        .route(
            "/api/sessions",
            post(async |Json(body): Json<Value>| {
                assert_eq!(
                    body,
                    json!({"caption":"Jazz trio","lyrics":"","duration":10,"seed":7,"bpm":96})
                );
                Json(json!({"id":"abc123","options":{"seed":7}}))
            }),
        )
}

async fn start(router: Router) -> Flash {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Flash::new(listener.local_addr().unwrap().port()).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    client
}

#[test]
fn rejects_bad_inputs_and_unsupported_fields() {
    let mut r = options();
    for duration in [0, 601] {
        r.duration = duration;
        assert!(r.validate().is_err());
    }
    r.duration = 600;
    assert!(r.validate().is_ok());
    r.bpm = Some(301);
    assert!(r.validate().is_err());
    r.bpm = None;
    r.lyrics = "я".repeat(4096);
    assert!(r.validate().is_err());
    assert!(
        serde_json::from_value::<Request>(json!({"caption":"hi","url":"https://example.com"}))
            .is_err()
    );
}

#[tokio::test]
async fn advances_cursor_and_publishes_wav_after_completion() {
    let wav = include_bytes!("../../ui/assets/Orbit.wav");
    let router = routes()
        .route("/api/sessions/abc123/events",get(async |uri: axum::http::Uri| {
            match uri.query().unwrap() {
                "since=0&progress=1" => Json(json!({"status":"running","events":[{"seq":5}],"progress":{"stage":"dit","current":2,"total":4}})),
                "since=5&progress=1" => Json(json!({"status":"complete","events":[]})),
                _ => panic!("unexpected query"),
            }
        }))
        .route("/api/sessions/abc123/wav",get(async move || &wav[..]));
    let dir = tempfile::tempdir().unwrap();
    let (_cancel, rx) = oneshot::channel();
    let mut observed = vec![];
    let result = start(router)
        .await
        .generate(&options(), dir.path(), rx, |p| observed.push(p))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, dir.path().join("ACE-abc123.wav"));
    assert_eq!(std::fs::read(result).unwrap(), wav.as_slice());
    assert_eq!(observed[1].fraction, Some(0.5));
    assert_eq!(observed[1].seed, Some(7));
}

#[tokio::test]
async fn cancelling_stops_only_our_session() {
    let (stopped, mut ack) = tokio::sync::mpsc::channel(1);
    let router = routes().route(
        "/api/sessions/abc123/stop",
        post(move || {
            let tx = stopped.clone();
            async move {
                tx.send(()).await.unwrap();
                Json(json!({"status":"stopped"}))
            }
        }),
    );
    let dir = tempfile::tempdir().unwrap();
    let (cancel, rx) = oneshot::channel();
    let mut signal = Some(cancel);
    let result = start(router)
        .await
        .generate(&options(), dir.path(), rx, |_| {
            signal.take().unwrap().send(()).unwrap();
        })
        .await
        .unwrap();
    assert!(result.is_none());
    assert!(ack.try_recv().is_ok());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn wrong_model_does_not_receive_a_request() {
    let router = Router::new()
        .route(
            "/api/identity",
            get(async || Json(json!({"service":"acemusic"}))),
        )
        .route(
            "/api/info",
            get(async || Json(json!({"readiness":"ready","model":"yue2"}))),
        );
    assert!(
        start(router)
            .await
            .check()
            .await
            .unwrap_err()
            .to_string()
            .contains("yue2")
    );
}

#[tokio::test]
async fn invalid_wav_is_not_added_to_the_library() {
    let router = routes()
        .route(
            "/api/sessions/abc123/events",
            get(async || Json(json!({"status":"complete"}))),
        )
        .route("/api/sessions/abc123/wav", get(async || "not audio"));
    let dir = tempfile::tempdir().unwrap();
    let (_cancel, rx) = oneshot::channel();
    assert!(
        start(router)
            .await
            .generate(&options(), dir.path(), rx, |_| {})
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

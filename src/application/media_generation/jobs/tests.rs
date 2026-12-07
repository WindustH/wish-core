use super::*;
use crate::{
  application::{config::Config, session::CreateSession},
  executor::tool::ToolExecutor,
  session::{SessionConfig, ToolCall, ToolOutcome},
};
use axum::{
  Json, Router,
  routing::{get, post},
};
use std::{
  path::PathBuf,
  sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{sync::Notify, task::JoinHandle, time::timeout};

struct Mock {
  posts: AtomicUsize,
  received: Notify,
  reply: Notify,
}
struct Fixture {
  root: PathBuf,
  app: Arc<App>,
  session: String,
  mock: Arc<Mock>,
  server: JoinHandle<()>,
}
impl Fixture {
  async fn new() -> Self {
    let root = std::env::temp_dir().join(format!("wish-media-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let mock =
      Arc::new(Mock { posts: AtomicUsize::new(0), received: Notify::new(), reply: Notify::new() });
    let post_mock = mock.clone();
    let speech_mock = mock.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
      let router = Router::new()
        .route(
          "/v1/videos/generations",
          post(move |Json(_): Json<Value>| async move {
            post_mock.posts.fetch_add(1, Ordering::SeqCst);
            let reply = post_mock.reply.notified();
            tokio::pin!(reply);
            reply.as_mut().enable();
            post_mock.received.notify_one();
            reply.await;
            Json(json!({"request_id":"receipt-1"}))
          }),
        )
        .route("/v1/videos/receipt-1", get(|| async { Json(json!({"status":"running"})) }))
        .route(
          "/v1/tts",
          post(move |Json(_): Json<Value>| async move {
            speech_mock.posts.fetch_add(1, Ordering::SeqCst);
            let chunks = futures_util::stream::once(async move {
              let reply = speech_mock.reply.notified();
              tokio::pin!(reply);
              reply.as_mut().enable();
              speech_mock.received.notify_one();
              reply.await;
              Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"ID3 mock audio"))
            });
            axum::body::Body::from_stream(chunks)
          }),
        );
      axum::serve(listener, router).await.unwrap();
    });
    let config: Config = serde_json::from_value(json!({
      "data_dir": root.join("data"), "proxy": {"mode":"direct"},
      "accounts":{"mock":{"api_key":"fixture-only"}},
      "providers":{"mock":{"protocol":"openai_chat","base_url":base,"path":"/unused","auth":"none"}},
      "audio_generation": {"order":["mock"], "providers":{"mock":{
        "preset":"xai_speech", "model":"tts", "credential_id":"mock", "base_url":base
      }}},
      "video_generation": {"order":["mock"], "providers":{"mock":{
        "preset":"xai_video", "model":"grok-imagine-video-1.5", "credential_id":"mock", "base_url":base
      }}}
    })).unwrap();
    let path = root.join("config.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let app = App::open(&config, path).await.unwrap();
    let slot = app
      .create_session(
        serde_json::from_value::<CreateSession>(json!({
          "provider":"mock", "config":SessionConfig::new("unused"), "cwd":root,
          "tools":{"video_generate":true,"audio_generate":true}
        }))
        .unwrap(),
      )
      .await
      .unwrap();
    Self { root, app, session: slot.get_descriptor().id, mock, server }
  }
  async fn run(&self, call: ToolCall, control: ExecutionControl) -> JoinHandle<ToolOutcome> {
    let slot = self.slot().await;
    tokio::spawn(async move { slot.tools.execute(&call, &control).await })
  }
  async fn received(&self) {
    timeout(Duration::from_secs(10), self.mock.received.notified())
      .await
      .expect("mock received POST");
  }
  async fn slot(&self) -> Arc<SessionSlot> {
    self.app.get_session(&self.session).await.unwrap()
  }
  fn path(&self, call: &ToolCall) -> PathBuf {
    let video = call.name == "xai_video";
    let id = blobs::blob_id(format!("{video}:{}", call.call_id).as_bytes());
    self.app.data_dir.blobs(&self.session).join(".media-jobs").join(format!("{id}.json"))
  }
}
impl Drop for Fixture {
  fn drop(&mut self) {
    self.app.lifecycle.stop.cancel();
    self.server.abort();
    let _ = std::fs::remove_dir_all(&self.root);
  }
}
fn generate(id: &str) -> ToolCall {
  ToolCall {
    call_id: id.into(),
    name: "xai_video".into(),
    arguments: json!({
      "action":"generate", "prompt":"mock video", "service":"mock"
    }),
  }
}
fn output(outcome: ToolOutcome) -> Value {
  match outcome {
    ToolOutcome::Report { output, failed: false, .. } => output,
    other => panic!("expected media report: {}", other.encode_content()),
  }
}

#[tokio::test]
async fn cancelled_foreground_keeps_receipt_and_blocks_status_and_duplicate() {
  let f = Fixture::new().await;
  let call = generate("cancel-after-submit");
  let control = ExecutionControl::new();
  let run = f.run(call.clone(), control.clone()).await;
  f.received().await;
  let path = f.path(&call);
  let pending = read_job::<Job>(&path).await.unwrap();
  assert!(pending.phase == Phase::Submitting && pending.task_id.is_none());
  control.cancel();
  assert!(matches!(run.await.unwrap(), ToolOutcome::Unknown(_)));
  // Only the session cache and the receipt worker can own the slot at this point.
  f.app.reap_sessions(u64::MAX).await;
  assert!(f.app.sessions.lock().await.contains_key(&f.session));
  let slot = f.slot().await;
  assert!(slot.admission.try_write().is_err());
  assert!(slot.blob_publication.try_write().is_err());
  assert_eq!(f.app.videos.permits.available_permits(), 1);
  let accounts = f.app.get_service_accounts();
  let status = f.app.videos.recover(pending.id, &slot.blob_dir, &accounts, true);
  let control = ExecutionControl::new();
  let duplicate = slot.tools.execute(&call, &control);
  tokio::pin!(status, duplicate);
  assert!(futures_util::poll!(&mut status).is_pending());
  assert!(futures_util::poll!(&mut duplicate).is_pending());
  assert!(read_job::<Job>(&path).await.unwrap().phase == Phase::Submitting);
  f.mock.reply.notify_one();
  let (status, duplicate) =
    timeout(Duration::from_secs(10), async { tokio::join!(status, duplicate) }).await.unwrap();
  assert_eq!(status.unwrap()["status"], "running");
  assert_eq!(output(duplicate)["status"], "running");
  let receipt = read_job::<Job>(&path).await.unwrap();
  assert_eq!(receipt.task_id.as_deref(), Some("receipt-1"));
  assert_eq!(f.mock.posts.load(Ordering::SeqCst), 1);
  assert!(slot.admission.try_write().is_ok());
  assert!(slot.blob_publication.try_write().is_ok());
  assert_eq!(f.app.videos.permits.available_permits(), 2);
  f.app.begin_shutdown().await;
  f.app.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn dropping_before_the_send_claim_never_submits() {
  let f = Fixture::new().await;
  let call = generate("cancel-before-submit");
  let path = f.path(&call);
  let reservation = f.app.videos.locks.lock(path.parent().unwrap()).await;
  let control = ExecutionControl::new();
  let run = f.run(call.clone(), control.clone()).await;
  timeout(Duration::from_secs(10), async {
    while f.app.videos.permits.available_permits() != 1 {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  control.cancel();
  assert!(matches!(run.await.unwrap(), ToolOutcome::Cancelled));
  drop(reservation);
  assert!(!f.path(&call).exists());
  assert_eq!(f.mock.posts.load(Ordering::SeqCst), 0);
  f.app.begin_shutdown().await;
  f.app.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_settles_unanswered_send_as_unknown() {
  let f = Fixture::new().await;
  let call = generate("shutdown-unanswered");
  let run = f.run(call.clone(), ExecutionControl::new()).await;
  f.received().await;
  // Model execution itself can disappear, not merely signal cooperative cancellation.
  run.abort();
  assert!(run.await.unwrap_err().is_cancelled());
  f.app.begin_shutdown().await;
  timeout(Duration::from_secs(12), f.app.finish_shutdown())
    .await
    .expect("bounded shutdown")
    .unwrap();
  let receipt = read_job::<Job>(&f.path(&call)).await.unwrap();
  assert!(receipt.phase == Phase::OutcomeUnknown);
  assert!(receipt.task_id.is_none());
  assert_eq!(f.mock.posts.load(Ordering::SeqCst), 1);
  assert!(f.app.sessions.lock().await[&f.session].admission.try_write().is_ok());
  assert_eq!(f.app.videos.permits.available_permits(), 2);
}

#[tokio::test]
async fn shutdown_keeps_a_ready_video_receipt_and_drains_streaming_audio() {
  let f = Fixture::new().await;
  let video = generate("shutdown-video");
  let video_run = f.run(video.clone(), ExecutionControl::new()).await;
  f.received().await;
  let speech = ToolCall {
    call_id: "shutdown-audio".into(),
    name: "xai_speech".into(),
    arguments: json!({"action":"run","text":"fixture","service":"mock"}),
  };
  let audio_run = f.run(speech.clone(), ExecutionControl::new()).await;
  f.received().await;
  video_run.abort();
  audio_run.abort();
  assert!(video_run.await.unwrap_err().is_cancelled());
  assert!(audio_run.await.unwrap_err().is_cancelled());
  f.app.begin_shutdown().await;
  f.mock.reply.notify_waiters();
  timeout(Duration::from_secs(12), f.app.finish_shutdown()).await.unwrap().unwrap();
  let video = read_job::<Job>(&f.path(&video)).await.unwrap();
  assert!(video.phase == Phase::Running && video.task_id.as_deref() == Some("receipt-1"));
  let speech = read_job::<Job>(&f.path(&speech)).await.unwrap();
  assert!(speech.phase == Phase::Succeeded && speech.artifacts.len() == 1);
  assert_eq!(speech.artifacts[0].mime_type, "audio/mpeg");
  assert_eq!(f.mock.posts.load(Ordering::SeqCst), 2);
}

#[test]
fn cancellation_and_send_claim_have_one_winner() {
  let control = ExecutionControl::new();
  let submission = Submission::default();
  let start = submission.0.clone();
  drop(submission);
  assert!(!start.lock().unwrap().claim(&control));
  let submission = Submission::default();
  assert!(submission.0.lock().unwrap().claim(&control));
  assert!(submission.cancel());
  assert!(!submission.0.lock().unwrap().claim(&control));
  let submission = Submission::default();
  control.cancel();
  assert!(!submission.0.lock().unwrap().claim(&control));
}

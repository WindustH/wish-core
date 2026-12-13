use serde_json::json;
use wish_core::{
  protocol::{ContentBlock, Message},
  session::{CommitMode, EntryOrigin, Session, SessionConfig, SessionError, TokenEstimator},
  storage::{Storage, StorageOptions},
};
fn text(value: &str) -> Message {
  Message::User { metadata: json!(null), content: vec![ContentBlock::Text { text: value.into() }] }
}
fn append(s: &mut Session, value: &str) {
  s.import_history(vec![(text(value), EntryOrigin::Imported)]).unwrap()
}
fn new() -> Session {
  let mut session = Session::new(SessionConfig::new("offline")).unwrap();
  append(&mut session, "first");
  append(&mut session, "second");
  session
}
#[test]
fn share_compose_measure_and_reopen() {
  let store = Storage::open_in_memory(StorageOptions::default()).unwrap();
  let mut s = Session::create(store.clone(), "a", SessionConfig::new("offline")).unwrap();
  append(&mut s, "first");
  append(&mut s, "second");
  let snapshot = s.snapshot().unwrap();
  let mut view = snapshot.slice(0..0).unwrap();
  view.push(text("insert")).extend(1..2).unwrap();
  let clone = view.clone();
  assert!(std::ptr::eq(view.messages().next().unwrap(), clone.messages().next().unwrap()));
  assert!(std::ptr::eq(view.messages().nth(1).unwrap(), &snapshot.messages()[1]));
  assert_eq!(
    view.estimate(TokenEstimator::default()),
    TokenEstimator::default().estimate_request(&view.request())
  );
  let expected = serde_json::to_value(view.request()).unwrap();
  let old = snapshot.context();
  assert_eq!(old.replay_boundaries().unwrap(), [0, 1, 2]);
  s.commit_context(view, CommitMode::Exact).unwrap();
  assert!(matches!(
    s.commit_context(old, CommitMode::AppendOnly),
    Err(SessionError::StaleGeneration)
  ));
  drop(s);
  let mut s = Session::load(store, "a").unwrap();
  assert_eq!(expected, serde_json::to_value(s.build_request().unwrap()).unwrap());
  assert!(matches!(s.commit_context(clone, CommitMode::Exact), Err(SessionError::StaleGeneration)));
  assert_eq!(snapshot.entries().len(), 2);
}
#[test]
fn exact_rejects_growth_append_only_preserves_tail_and_queue() {
  let mut s = new();
  let snap = s.snapshot().unwrap();
  let view = snap.slice(1..2).unwrap();
  append(&mut s, "tail");
  let sender = s.create_sender();
  sender.enqueue_message(text("queued")).unwrap();
  assert!(matches!(
    s.commit_context(view.clone(), CommitMode::Exact),
    Err(SessionError::StaleGeneration)
  ));
  s.commit_context(view, CommitMode::AppendOnly).unwrap();
  let messages = s.build_request().unwrap().conversation;
  assert_eq!(serde_json::to_value(messages).unwrap(), json!([text("second"), text("tail")]));
  assert_eq!(sender.queued_total(), 1);
  assert_eq!(snap.entries().len(), 2);
}
#[test]
fn reject_wrong_session_settings_incomplete_tools_and_lost_prefix() {
  let mut s = new();
  let mut other = new();
  let snapshot = s.snapshot().unwrap();
  assert!(matches!(
    other.commit_context(snapshot.context(), CommitMode::Exact),
    Err(SessionError::StaleGeneration)
  ));
  s.set_config(SessionConfig::new("different")).unwrap();
  assert!(matches!(
    s.commit_context(snapshot.context(), CommitMode::AppendOnly),
    Err(SessionError::StaleGeneration)
  ));
  let mut s = Session::new(SessionConfig::new("offline")).unwrap();
  s.import_history(vec![
    (Message::System { metadata: json!(null), content: vec![] }, EntryOrigin::Imported),
    (text("question"), EntryOrigin::Imported),
    (
      Message::ToolUse {
        metadata: json!(null),
        name: "test".into(),
        call_id: "1".into(),
        arguments: json!({}),
      },
      EntryOrigin::Imported,
    ),
    (
      Message::ToolResult {
        metadata: json!(null),
        name: "test".into(),
        call_id: "1".into(),
        content: json!(null),
      },
      EntryOrigin::Imported,
    ),
  ])
  .unwrap();
  let snap = s.snapshot().unwrap();
  let before = s.reader().get_entries().len().unwrap();
  assert_eq!(snap.context().replay_boundaries().unwrap(), [0, 1, 4]);
  assert!(snap.slice(1..5).is_err());
  assert!(s.commit_context(snap.slice(1..4).unwrap(), CommitMode::Exact).is_err());
  let mut bad = snap.slice(0..3).unwrap();
  bad.push(text("orphan"));
  assert!(matches!(s.commit_context(bad, CommitMode::Exact), Err(SessionError::UnpairedTools)));
  assert_eq!(s.reader().get_entries().len().unwrap(), before);
  assert_eq!(s.snapshot().unwrap().generation(), snap.generation());
}

#[test]
fn rollback_even_after_new_entries_and_generation_were_written() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("context.sqlite");
  let storage = Storage::open(&path, StorageOptions::default()).unwrap();
  let mut s = Session::create(storage.clone(), "test", SessionConfig::new("offline")).unwrap();
  append(&mut s, "original");
  let snapshot = s.snapshot().unwrap();
  let history = s.reader().get_history().len().unwrap();
  let mut view = snapshot.slice(0..0).unwrap();
  view.push(text("replacement"));
  let sql = rusqlite::Connection::open(path).unwrap();
  sql.execute_batch("CREATE TRIGGER reject_update BEFORE UPDATE ON wish_objects BEGIN SELECT RAISE(ABORT, 'publication fault'); END;").unwrap();
  let error = s.commit_context(view.clone(), CommitMode::Exact).unwrap_err();
  assert!(error.to_string().contains("publication fault"), "{error}");
  assert_eq!(s.snapshot().unwrap().generation(), snapshot.generation());
  assert_eq!(s.reader().get_history().len().unwrap(), history);
  assert_eq!(s.reader().get_entries().len().unwrap(), 1);
  sql.execute_batch("DROP TRIGGER reject_update;").unwrap();
  s.commit_context(view, CommitMode::Exact).unwrap();
  drop(s);
  let restored = Session::load(storage, "test").unwrap();
  assert_eq!(restored.reader().get_entries().len().unwrap(), 2);
  assert_eq!(json!(restored.snapshot().unwrap().messages()), json!([text("replacement")]));
}

#[test]
fn preserve_source_turns_and_do_not_publish_detached_projections() {
  let mut s = new();
  s.import_history(vec![(
    Message::Assistant { phase: None, metadata: json!(null), content: vec![] },
    EntryOrigin::Imported,
  )])
  .unwrap();
  let snap = s.snapshot().unwrap();
  assert_eq!(snap.context().replay_boundaries().unwrap(), [0, 1, 3]);
  assert!(snap.slice(0..2).unwrap().validate().is_err());
  let projected = s.project(snap.entries()[1..].to_vec()).unwrap();
  assert!(matches!(
    s.commit_context(projected.context(), CommitMode::Exact),
    Err(SessionError::StaleGeneration)
  ));
  let pending = s.create_sender().enqueue_message(text("queued")).unwrap();
  assert!(s.project(vec![pending]).is_err());
  assert_eq!(s.snapshot().unwrap().entries(), snap.entries());
}

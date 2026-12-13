//! The embedding application, not the runtime, owns the projection's shape and lifecycle.
use serde::{Deserialize, Serialize};
use wish_core::{
  session::{ChatRunOutcome, LastRun, Session, SessionConfig},
  storage::{RunProjection, Storage, StorageOptions},
};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Delivery {
  sequence: u64,
  pending: bool,
}
impl RunProjection for Delivery {
  fn revision(&self) -> (u64, Option<String>) {
    (self.sequence, self.pending.then(|| "pending".to_owned()))
  }
}

#[test]
fn projection_rolls_back_with_run_and_survives_restart() -> Result<(), Box<dyn std::error::Error>> {
  let dir = tempfile::tempdir()?;
  let db = || Storage::open(dir.path().join("agent.sqlite"), StorageOptions::default());
  let storage = db()?;
  let key = Session::build_key("a");
  let mut session = Session::create(storage.clone(), "a", SessionConfig::new("dummy"))?;
  let events = session.reader().get_events().len()?;
  let invalid = session.settle_chat_run(ChatRunOutcome::Failed, |run| Delivery {
    sequence: run.sequence + 1,
    pending: true,
  });
  assert!(invalid.is_err());
  assert_eq!(session.last_run(), None);
  assert_eq!(session.reader().get_events().len()?, events);
  let old = session.settle_chat_run(ChatRunOutcome::Failed, |run| Delivery {
    sequence: run.sequence,
    pending: true,
  })?;
  drop(session);
  storage.shutdown()?;
  let storage = db()?;
  let session = Session::load(storage.clone(), "a")?;
  assert_eq!(
    session.last_run(),
    Some(LastRun { sequence: old.sequence, outcome: ChatRunOutcome::Failed })
  );
  assert_eq!(storage.chat_run_projection::<Delivery>(key.clone(), true)?.as_ref(), Some(&old));
  let new = storage
    .update_run_projection(key.clone(), |d: &mut Delivery| {
      d.pending = false;
      true
    })?
    .unwrap();
  storage.ack_chat_run(key.clone(), &old)?;
  assert_eq!(storage.chat_run_projection::<Delivery>(key.clone(), true)?.as_ref(), Some(&new));
  storage.ack_chat_run(key, &new)?;
  assert!(storage.chat_run_dirty_page(String::new())?.is_empty());
  Ok(())
}

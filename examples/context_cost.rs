//! Offline baseline: `cargo run --release --example context_cost -- 1000 10000 100000`.
use std::{hint::black_box, time::Instant};
use wish_core::{
  protocol::{ContentBlock, Message},
  session::{CommitMode, EntryOrigin, Session, SessionConfig},
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
  for n in std::env::args().skip(1) {
    let n: usize = n.parse()?;
    assert!(n >= 4, "use at least four entries");
    let mut session = Session::new(SessionConfig::new("offline"))?;
    for batch in (0..n).step_by(1000) {
      session.import_history(
        (batch..(batch + 1000).min(n))
          .map(|_| {
            (
              Message::User {
                metadata: Default::default(),
                content: vec![ContentBlock::Text { text: "a".repeat(1024) }],
              },
              EntryOrigin::Context,
            )
          })
          .collect(),
      )?;
    }
    let start = Instant::now();
    let request = session.build_request()?;
    assert_eq!(request.conversation.len(), n);
    let full = start.elapsed();
    let start = Instant::now();
    for _ in 0..5 {
      black_box(request.clone());
    }
    let copies = start.elapsed() / 5;
    drop(request);
    let start = Instant::now();
    let snapshot = session.snapshot()?;
    let capture = start.elapsed();
    let start = Instant::now();
    let candidates: Vec<_> = (0..100)
      .map(|i| {
        let mut view = snapshot.slice(0..n / 4).unwrap();
        view.extend((n / 4 + i).min(n)..n).unwrap();
        black_box(view)
      })
      .collect();
    let views = start.elapsed();
    assert!(std::ptr::eq(
      candidates[0].messages().next().unwrap(),
      candidates[1].messages().next().unwrap()
    ));
    let candidate = snapshot.slice(n / 2..n)?;
    let start = Instant::now();
    session.commit_context(candidate, CommitMode::Exact)?;
    let publish = start.elapsed();
    println!(
      "{n}: full request {full:?}, clone {copies:?}, capture {capture:?}, 100 views {views:?}, publish half {publish:?}"
    );
  }
  Ok(())
}

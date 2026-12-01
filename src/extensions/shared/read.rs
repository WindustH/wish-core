//! Per-attempt deadlines and retry policy shared by auxiliary read operations.
use crate::protocol::retry::{RetryObserver, RetryOperation, classify_read_retry, retry_upstream};
use crate::{
  protocol::error::{Error, TransportFailure},
  utils::retry::RetryPolicy,
};
pub(super) async fn read<T, F, Fut>(
  policy: &RetryPolicy,
  operation: RetryOperation,
  observer: Option<RetryObserver>,
  pooled: bool,
  mut attempt: F,
) -> Result<T, Error>
where
  F: FnMut() -> Fut,
  Fut: Future<Output = Result<T, Error>>,
{
  retry_upstream(
    policy,
    operation,
    observer,
    |_| {
      let future = attempt();
      async move {
        tokio::time::timeout(std::time::Duration::from_secs(60), future).await.unwrap_or_else(
          |_| {
            Err(Error::Transport(TransportFailure {
              retryable: false,
              message: "web request: no answer within 60 seconds".into(),
            }))
          },
        )
      }
    },
    |e| {
      if pooled && (e.account_failure().is_some() || matches!(e, Error::Transport(_))) {
        crate::utils::retry::RetryDecision::Stop
      } else {
        classify_read_retry(e)
      }
    },
  )
  .await
}

/// Read-only extension calls share retry mechanics, not a feature-specific request type.
pub struct ReadClient<T> {
  pooled: bool,
  transport: T,
  credentials: crate::protocol::endpoint::Credentials,
  policy: RetryPolicy,
  observer: Option<RetryObserver>,
}
impl<T: crate::protocol::attempt::Transport> ReadClient<T> {
  pub fn new(
    transport: T,
    credentials: crate::protocol::endpoint::Credentials,
    policy: RetryPolicy,
    observer: Option<RetryObserver>,
  ) -> Self {
    Self { pooled: false, transport, credentials, policy, observer }
  }
  pub(crate) fn pooled(mut self, pooled: bool) -> Self {
    self.pooled = pooled;
    self
  }
  pub(crate) async fn execute<'a, R, F, Fut>(
    &'a self,
    operation: RetryOperation,
    mut attempt: F,
  ) -> Result<R, Error>
  where
    F: FnMut(&'a T, &'a crate::protocol::endpoint::Credentials) -> Fut,
    Fut: Future<Output = Result<R, Error>>,
  {
    read(&self.policy, operation, self.observer.clone(), self.pooled, || {
      attempt(&self.transport, &self.credentials)
    })
    .await
  }
}

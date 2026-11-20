use serde::{Deserialize, Deserializer, Serialize};

use crate::{Errno, SysError};

/// Recovery work remaining after a transaction attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RecoveryAction {
  ReopenStore,
  SyncGeneration,
  AdoptMount {
    path: String,
  },
  CheckoutMount {
    path: String,
  },
  ProtectBase,
  Checkout,
  Flush,
  MarkChildOutbox {
    context: String,
    generation: u64,
    sequence: u64,
  },
}

/// One recovery failure, preserving its original error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryIssue {
  pub action: RecoveryAction,
  pub error: SysError,
}

/// Transaction state requiring recovery before retrying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum TransactionOutcome {
  /// Publication must be resolved by reopening the store.
  Uncertain {
    context: String,
    generation: u64,
    #[serde(deserialize_with = "nonempty")]
    recovery: Vec<RecoveryIssue>,
  },
  /// Visible, but durability has not been confirmed.
  Linked {
    context: String,
    generation: u64,
    #[serde(deserialize_with = "nonempty")]
    recovery: Vec<RecoveryIssue>,
  },
  /// Committed according to the log's durability contract; recovery remains.
  Committed {
    context: String,
    generation: u64,
    #[serde(deserialize_with = "nonempty")]
    recovery: Vec<RecoveryIssue>,
  },
}

fn nonempty<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Vec<RecoveryIssue>, D::Error> {
  let issues = Vec::deserialize(deserializer)?;
  if issues.is_empty() {
    return Err(serde::de::Error::custom(
      "a transaction outcome needs recovery issues",
    ));
  }
  Ok(issues)
}

impl TransactionOutcome {
  /// Whether the generation is known to be visible.
  pub fn is_visible(&self) -> bool {
    !matches!(self, Self::Uncertain { .. })
  }

  pub fn context(&self) -> &str {
    match self {
      Self::Uncertain { context, .. }
      | Self::Linked { context, .. }
      | Self::Committed { context, .. } => context,
    }
  }

  pub fn generation(&self) -> u64 {
    match self {
      Self::Uncertain { generation, .. }
      | Self::Linked { generation, .. }
      | Self::Committed { generation, .. } => *generation,
    }
  }

  pub fn recovery(&self) -> &[RecoveryIssue] {
    match self {
      Self::Uncertain { recovery, .. }
      | Self::Linked { recovery, .. }
      | Self::Committed { recovery, .. } => recovery,
    }
  }

  pub fn extend(&mut self, issues: impl IntoIterator<Item = RecoveryIssue>) {
    match self {
      Self::Uncertain { recovery, .. }
      | Self::Linked { recovery, .. }
      | Self::Committed { recovery, .. } => {
        recovery.extend(issues);
      }
    }
  }

  /// Builds an error without discarding transaction state or recovery failures.
  pub fn into_error(self, errno: Errno) -> SysError {
    let status = match self {
      Self::Uncertain { .. } => "uncertain",
      Self::Linked { .. } => "linked but may not survive a crash",
      Self::Committed { .. } => "committed",
    };
    let failures = self
      .recovery()
      .iter()
      .map(|issue| issue.error.message.as_str())
      .collect::<Vec<_>>()
      .join("; ");
    let mut error = SysError::new(
      errno,
      format!(
        "generation {} is {status}, but recovery is needed: {failures}",
        self.generation()
      ),
    );
    error.transaction = Some(Box::new(self));
    error
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Completion, Error, ErrorKind, GuestStatus};
  use serde_json::json;

  fn committed() -> SysError {
    TransactionOutcome::Committed {
      context: "context".into(),
      generation: 7,
      recovery: vec![
        RecoveryIssue {
          action: RecoveryAction::AdoptMount {
            path: "/work".into(),
          },
          error: SysError::io("adopt failed"),
        },
        RecoveryIssue {
          action: RecoveryAction::ProtectBase,
          error: SysError::new(Errno::Estale, "lease failed"),
        },
      ],
    }
    .into_error(Errno::Eio)
  }

  #[test]
  fn transaction_outcomes_survive_abi_and_engine_conversion() {
    let system = committed();
    let completion = Completion::err(3, system.clone());
    let encoded = serde_json::to_string(&completion).unwrap();
    assert_eq!(
      serde_json::from_str::<Completion>(&encoded).unwrap(),
      completion
    );
    let error = Error::from(system.clone()).context("checkpoint");
    assert_eq!(error.transaction, system.transaction);
    assert_eq!(error.errno(), Some(Errno::Eio));
    let encoded = serde_json::to_string(&error).unwrap();
    assert_eq!(serde_json::from_str::<Error>(&encoded).unwrap(), error);
    assert_eq!(system.transaction.unwrap().recovery().len(), 2);
    assert!(SysError::io("pre-link failure").transaction.is_none());
  }

  #[test]
  fn uncertain_outcomes_preserve_identity_without_claiming_visibility() {
    let outcome = TransactionOutcome::Uncertain {
      context: "context".into(),
      generation: 8,
      recovery: vec![RecoveryIssue {
        action: RecoveryAction::ReopenStore,
        error: SysError::io("rollback was not confirmed"),
      }],
    };
    assert!(!outcome.is_visible());
    let system = outcome.into_error(Errno::Eio);
    let encoded = serde_json::to_value(&system).unwrap();
    assert_eq!(encoded["transaction"]["status"], "uncertain");
    assert_eq!(
      encoded["transaction"]["recovery"][0]["action"]["kind"],
      "reopenStore"
    );
    assert_eq!(serde_json::from_value::<SysError>(encoded).unwrap(), system);
    let converted = Error::from(system.clone());
    assert_eq!(converted.transaction, system.transaction);
    assert!(committed().transaction.unwrap().is_visible());
  }

  #[test]
  fn malformed_transaction_outcomes_are_rejected() {
    for metadata in [
      json!({}),
      json!({"status":"unknown"}),
      json!({"status":"uncertain","context":"context","generation":7,"recovery":[]}),
      json!({"status":"committed","context":"context","generation":7,"recovery":[]}),
    ] {
      let error = json!({"errno":"EIO","message":"failed","transaction": metadata});
      assert!(serde_json::from_value::<SysError>(error).is_err());
    }
    let status = GuestStatus::TransactionFailed {
      error: SysError::io("missing outcome"),
    };
    assert_eq!(
      status.transition(1024).unwrap_err().kind,
      ErrorKind::Payload
    );
  }
}

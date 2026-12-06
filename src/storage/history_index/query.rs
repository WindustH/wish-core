use crate::storage::{ListId, StorageError, Transaction};
use rusqlite::{params_from_iter, types::Value};

#[derive(Default)]
pub(crate) struct IndexFilter {
  pub item_kind: Option<String>,
  pub message_types: Vec<String>,
  pub event_types: Vec<String>,
  pub origins: Vec<String>,
  pub since: Option<u64>,
  pub until: Option<u64>,
  pub generation: Option<u64>,
  pub model_call: Option<u64>,
  pub tool_name: Option<String>,
  pub metadata: Vec<MetadataCondition>,
}
pub(crate) enum MetadataCondition {
  Equals { path: String, value: String },
  Exists { path: String },
}
pub(crate) struct IndexPage {
  pub end: u64,
  pub after: Option<u64>,
  pub newest_first: bool,
  pub limit: usize,
}
pub(crate) struct IndexHit {
  pub sequence: u64,
  pub message_type: Option<String>,
  pub event_type: Option<String>,
  pub tool_name: Option<String>,
}
fn integer(value: u64) -> Result<Value, StorageError> {
  Ok(Value::Integer(super::to_integer(value)?))
}
impl Transaction<'_> {
  pub(crate) fn query_history_index(
    &self,
    list: &ListId,
    filter: IndexFilter,
    page: IndexPage,
  ) -> Result<Vec<IndexHit>, StorageError> {
    let mut predicates = vec![
      "h.list=(SELECT id FROM wish_list_keys WHERE name=?)".to_string(),
      "h.sequence<?".to_string(),
    ];
    let mut values = vec![Value::Text(list.0.clone()), integer(page.end)?];
    push_filters(filter, &mut predicates, &mut values)?;
    if let Some(after) = page.after {
      predicates.push(format!("h.sequence{}?", if page.newest_first { "<" } else { ">" }));
      values.push(integer(after)?);
    }
    let order = if page.newest_first { "h.sequence DESC" } else { "h.sequence ASC" };
    let parameters = values
      .into_iter()
      .chain([Value::Integer(page.limit.try_into().map_err(|_| StorageError::InvalidRange)?)]);
    let sql = format!(
      "SELECT h.sequence,h.message_type,h.event_type,h.tool_name FROM wish_history_index h WHERE {} ORDER BY {order} LIMIT ?",
      predicates.join(" AND ")
    );
    Ok(
      self
        .sql
        .prepare(&sql)?
        .query_map(params_from_iter(parameters), |row| {
          Ok(IndexHit {
            sequence: row.get::<_, i64>(0)? as u64,
            message_type: row.get(1)?,
            event_type: row.get(2)?,
            tool_name: row.get(3)?,
          })
        })?
        .collect::<Result<_, _>>()?,
    )
  }
}

/// Adds the conditions `filter` sets, and the values they bind.
fn push_filters(
  filter: IndexFilter,
  predicates: &mut Vec<String>,
  values: &mut Vec<Value>,
) -> Result<(), StorageError> {
  for (column, value) in [("item_kind", filter.item_kind), ("tool_name", filter.tool_name)] {
    if let Some(value) = value {
      predicates.push(format!("h.{column}=?"));
      values.push(Value::Text(value));
    }
  }
  for (column, choices) in [
    ("message_type", filter.message_types),
    ("event_type", filter.event_types),
    ("origin", filter.origins),
  ] {
    if !choices.is_empty() {
      predicates.push(format!("h.{column} IN ({})", vec!["?"; choices.len()].join(",")));
      values.extend(choices.into_iter().map(Value::Text));
    }
  }
  for (column, op, value) in [
    ("recorded_at", ">=", filter.since),
    ("recorded_at", "<", filter.until),
    ("generation", "=", filter.generation),
    ("model_call", "=", filter.model_call),
  ] {
    if let Some(value) = value {
      predicates.push(format!("h.{column}{op}?"));
      values.push(integer(value)?);
    }
  }
  if !filter.metadata.is_empty() {
    predicates.push("h.item_kind='message'".into());
  }
  for condition in filter.metadata {
    match condition {
      MetadataCondition::Exists { path } => {
        predicates.push("json_type(h.metadata,?) IS NOT NULL".into());
        values.push(Value::Text(path));
      }
      MetadataCondition::Equals { path, value } => {
        // Reuse numbered bindings to compare both the value and its JSON type. The
        // path is data too; only placeholder numbers are interpolated into SQL.
        let path_param = values.len() + 1;
        let value_param = path_param + 1;
        predicates.push(format!("json_extract(h.metadata,?{path_param}) IS json_extract(?{value_param},'$') AND json_type(h.metadata,?{path_param})=json_type(?{value_param},'$')"));
        values.extend([Value::Text(path), Value::Text(value)]);
      }
    }
  }
  Ok(())
}

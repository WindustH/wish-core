//! Read-only session views, context inspection and paged history lists.
use crate::application::app::App;
use crate::application::error::{ApplicationError, blocking};
use crate::protocol::{
  ContentBlock, Message,
  model_use::tool::{tool_result_is_error, tool_result_text},
};
use crate::storage::management::{
  ConversationEntry, ConversationRow, RecordPage, SessionFilter, SessionScope,
};
use crate::{
  session::{Entry, EntryId, Generation, GenerationStatus, SessionConfig, SessionReader},
  storage::{ReadList, StoredValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionQuery {
  pub start: usize,
  pub limit: usize,
  pub query: String,
  pub phase: String,
  pub tag: String,
  pub order: String,
  /// The folder whose listing `conversations` gives; none for the root.
  pub folder: Option<String>,
  /// Every session, wherever it is, instead of a folder's listing.
  pub flat: bool,
  pub scope: SessionScope,
  pub parent: Option<String>,
}
impl Default for SessionQuery {
  fn default() -> Self {
    Self {
      start: 0,
      limit: 50,
      query: String::new(),
      phase: String::new(),
      tag: String::new(),
      order: "desc".into(),
      folder: None,
      flat: false,
      scope: SessionScope::Root,
      parent: None,
    }
  }
}
impl SessionQuery {
  fn into_filter(self) -> Result<SessionFilter, ApplicationError> {
    super::pagination::validate_limit(self.limit, 1000)?;
    if self.start > i64::MAX as usize {
      return Err(ApplicationError::invalid("start is too large"));
    }
    if !matches!(self.order.as_str(), "asc" | "desc") {
      return Err(ApplicationError::invalid("order must be asc or desc"));
    }
    Ok(SessionFilter {
      start: self.start,
      limit: self.limit,
      query: self.query,
      phase: self.phase,
      tag: self.tag,
      order: self.order,
      folder: self.folder,
      flat: self.flat,
      scope: self.scope,
      parent: self.parent,
    })
  }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Page {
  pub start: u64,
  pub limit: usize,
}
impl Default for Page {
  fn default() -> Self {
    Self { start: 0, limit: 50 }
  }
}
async fn read_page<T: StoredValue + Serialize>(
  list: ReadList<T>,
  page: Page,
) -> Result<Value, ApplicationError> {
  super::pagination::validate_limit(page.limit, 1000)?;
  blocking(move || {
    let page = list.read_page(page.start, page.limit)?;
    Ok(json!({"start":page.start,"items":page.items,"next":page.next}))
  })
  .await
}
pub async fn list(app: Arc<App>, query: SessionQuery) -> Result<Value, ApplicationError> {
  let management = app.management.clone();
  let query = query.into_filter()?;
  blocking(move || Ok(project_list(management.list(query)?))).await
}
pub async fn conversations(app: Arc<App>, query: SessionQuery) -> Result<Value, ApplicationError> {
  let management = app.management.clone();
  let query = query.into_filter()?;
  blocking(move || {
    let page = management.conversations(query)?;
    Ok(project_list(RecordPage {
      items: page.items.into_iter().map(project_conversation).collect(),
      next: page.next,
      total: page.total,
    }))
  })
  .await
}

pub async fn get(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  let slot = app.get_session(&id).await?;
  blocking(move || slot.describe_relationships()).await
}
pub async fn environment(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  Ok(json!(app.get_session(&id).await?.aliases.snapshot()))
}

pub async fn entries(app: Arc<App>, id: String, page: Page) -> Result<Value, ApplicationError> {
  read_page(app.get_session(&id).await?.reader.get_entries(), page).await
}
pub async fn queue(app: Arc<App>, id: String, page: Page) -> Result<Value, ApplicationError> {
  read_page(app.get_session(&id).await?.reader.get_message_queue(), page).await
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerationView {
  #[default]
  Full,
  Summary,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GenerationsPage {
  pub start: u64,
  pub limit: usize,
  pub view: GenerationView,
}
impl Default for GenerationsPage {
  fn default() -> Self {
    Self { start: 0, limit: 50, view: GenerationView::Full }
  }
}

pub async fn generations(
  app: Arc<App>,
  id: String,
  page: GenerationsPage,
) -> Result<Value, ApplicationError> {
  let list = app.get_session(&id).await?.reader.get_generations();
  match page.view {
    GenerationView::Full => read_page(list, Page { start: page.start, limit: page.limit }).await,
    GenerationView::Summary => {
      super::pagination::validate_limit(page.limit, 1000)?;
      blocking(move || {
        let page = list.read_page(page.start, page.limit)?;
        let items: Vec<Value> = page.items.iter().map(|item| generation_summary(item)).collect();
        Ok(json!({"start": page.start, "items": items, "next": page.next}))
      })
      .await
    }
  }
}

pub async fn generation_detail(
  app: Arc<App>,
  (id, generation): (String, String),
) -> Result<Value, ApplicationError> {
  let reader = app.get_session(&id).await?.reader.clone();
  blocking(move || {
    let generation = resolve_generation(&reader, &generation)?;
    Ok(json!(generation))
  })
  .await
}

pub async fn entry_detail(
  app: Arc<App>,
  (id, entry_id): (String, usize),
) -> Result<Value, ApplicationError> {
  let reader = app.get_session(&id).await?.reader.clone();
  blocking(move || {
    let entry = reader.get_entry(EntryId(entry_id))?.ok_or_else(ApplicationError::not_found)?;
    Ok(project_entry(&entry))
  })
  .await
}
pub async fn generation_entries(
  app: Arc<App>,
  (id, generation): (String, u64),
  page: Page,
) -> Result<Value, ApplicationError> {
  let reader = app.get_session(&id).await?.reader.clone();
  let list = blocking(move || {
    let generation =
      reader.get_generations().get(generation)?.ok_or_else(ApplicationError::not_found)?;
    Ok(reader.get_generation_entry_ids(generation.id)?)
  })
  .await?;
  read_page(list, page).await
}
pub async fn calls(app: Arc<App>, id: String, page: Page) -> Result<Value, ApplicationError> {
  read_page(app.get_session(&id).await?.reader.get_model_calls(), page).await
}

pub async fn inspect_context(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  let slot = app.get_session(&id).await?;
  let owner = slot.clone();
  let request = blocking(move || {
    let mut request = owner.sender.build_context_snapshot()?;
    request.tools = owner.configure_tools(SessionConfig::new(&request.model))?.tools;
    Ok(request)
  })
  .await?;
  let descriptor = slot.get_descriptor();
  let model = slot.make_model(app.get_provider(&descriptor.provider)?);
  let projected = model.inspect(&request).await.map_err(ApplicationError::internal)?;
  Ok(
    json!({"provider":descriptor.provider,"request":projected,"captured_at":crate::utils::time::Timestamp::now().0}),
  )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StructureOrder {
  #[default]
  Asc,
  Desc,
}

const VALID_MESSAGE_KINDS: &[&str] = &[
  "System",
  "Developer",
  "User",
  "Assistant",
  "Reasoning",
  "ToolUse",
  "ToolResult",
  "UpstreamCompaction",
];
const VALID_ORIGINS: &[&str] =
  &["Imported", "Input", "Model", "Tool", "Interrupted", "Context", "Summary"];

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StructurePage {
  start: u64,
  limit: usize,
  kind: Option<String>,
  kinds: Option<String>,
  origin: Option<String>,
  order: StructureOrder,
  view: GenerationView,
}
impl Default for StructurePage {
  fn default() -> Self {
    Self {
      start: 0,
      limit: 20,
      kind: None,
      kinds: None,
      origin: None,
      order: StructureOrder::Asc,
      view: GenerationView::Full,
    }
  }
}

pub async fn generation_structure(
  app: Arc<App>,
  (id, generation_ref): (String, String),
  page: StructurePage,
) -> Result<Value, ApplicationError> {
  if page.limit == 0 || page.limit > 100 {
    return Err(ApplicationError::invalid("limit must be between 1 and 100"));
  }
  let kinds = parse_kinds(page.kind.as_deref(), page.kinds.as_deref())?;
  if page.origin.as_deref().is_some_and(|value| !VALID_ORIGINS.contains(&value)) {
    return Err(ApplicationError::invalid("unknown message type or origin"));
  }
  let view = page.view;
  let reader = app.get_session(&id).await?.reader.clone();
  blocking(move || {
    let resolved = resolve_generation(&reader, &generation_ref)?;
    let crate::session::GenerationStructure { generation, count, positions, entries } = reader
      .generation_structure(
        resolved.id,
        page.start,
        page.limit,
        kinds,
        page.origin,
        matches!(page.order, StructureOrder::Desc),
      )?;
    match view {
      GenerationView::Full => {
        let items: Vec<Value> = entries.items.iter().map(|entry| project_entry(entry)).collect();
        Ok(json!({
          "generation": generation,
          "count": count,
          "positions": positions,
          "start": entries.start,
          "next": entries.next,
          "items": items
        }))
      }
      GenerationView::Summary => {
        let items: Vec<Value> = entries.items.iter().map(|entry| summarize_entry(entry)).collect();
        Ok(json!({
          "generation": generation_summary(&generation),
          "count": count,
          "positions": positions,
          "start": entries.start,
          "next": entries.next,
          "items": items
        }))
      }
    }
  })
  .await
}

fn parse_kinds(
  kind: Option<&str>,
  kinds: Option<&str>,
) -> Result<Option<Vec<String>>, ApplicationError> {
  if let Some(value) = kind
    && !VALID_MESSAGE_KINDS.contains(&value)
  {
    return Err(ApplicationError::invalid("unknown message type or origin"));
  }
  let mut parsed = match kinds {
    Some(raw) => {
      let mut list = Vec::new();
      for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() || !VALID_MESSAGE_KINDS.contains(&trimmed) {
          return Err(ApplicationError::invalid("unknown message type or origin"));
        }
        if !list.iter().any(|existing| existing == trimmed) {
          list.push(trimmed.to_string());
        }
      }
      if list.is_empty() {
        return Err(ApplicationError::invalid("unknown message type or origin"));
      }
      Some(list)
    }
    None => None,
  };
  if let Some(single) = kind {
    parsed = Some(match parsed {
      Some(list) => list.into_iter().filter(|item| item == single).collect(),
      None => vec![single.to_string()],
    });
  }
  Ok(parsed)
}

fn resolve_generation(
  reader: &SessionReader,
  raw: &str,
) -> Result<Arc<Generation>, ApplicationError> {
  let list = reader.get_generations();
  if raw == "active" {
    let total = list.len()?;
    if total == 0 {
      return Err(ApplicationError::not_found());
    }
    let mut latest = None;
    for index in (0..total).rev() {
      if let Some(generation) = list.get(index)? {
        if generation.status == GenerationStatus::Active {
          return Ok(generation);
        }
        if latest.is_none() {
          latest = Some(generation);
        }
      }
    }
    return latest.ok_or_else(ApplicationError::not_found);
  }
  let index = raw.parse::<u64>().map_err(|_| {
    ApplicationError::invalid("generation must be a non-negative integer or 'active'")
  })?;
  list.get(index)?.ok_or_else(ApplicationError::not_found)
}

fn generation_summary(generation: &Generation) -> Value {
  json!({
    "id": generation.id,
    "status": generation.status,
    "entries": generation.entries,
    "compaction_cursor": generation.compaction_cursor,
    "source": generation.source,
    "tool_count": generation.config.tools.len(),
  })
}

fn project_entry(entry: &Entry) -> Value {
  let mut value = json!(entry);
  super::model_images::project_message_image_references(&mut value["message"]);
  value
}

fn summarize_entry(entry: &Entry) -> Value {
  let role = message_role(&entry.message);
  let fixed = matches!(entry.message, Message::Developer { fixed: Some(true), .. });
  let bytes = message_visible_bytes(&entry.message);
  let preview = message_preview(&entry.message);
  let mut item = json!({
    "id": entry.id,
    "origin": entry.origin,
    "recorded_at": entry.recorded_at,
    "model_call_id": entry.model_call_id,
    "role": role,
    "fixed": fixed,
    "bytes": bytes,
    "preview": preview,
  });
  if let Some(tool) = tool_summary(&entry.message) {
    item["tool"] = tool;
  }
  item
}

fn blocks_text_bytes(blocks: &[ContentBlock]) -> usize {
  blocks
    .iter()
    .map(|block| match block {
      ContentBlock::Text { text } => text.len(),
      ContentBlock::ImageRef { .. } | ContentBlock::Image { .. } => 0,
    })
    .sum()
}

fn blocks_preview(blocks: &[ContentBlock]) -> String {
  let mut parts = Vec::new();
  let mut images = 0usize;
  for block in blocks {
    match block {
      ContentBlock::Text { text } => {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
          parts.push(trimmed);
        }
      }
      ContentBlock::ImageRef { .. } | ContentBlock::Image { .. } => images += 1,
    }
  }
  let mut joined = parts.join(" ");
  if images > 0 {
    if !joined.is_empty() {
      joined.push(' ');
    }
    if images == 1 {
      joined.push_str("[image]");
    } else {
      joined.push_str(&format!("[{images} images]"));
    }
  }
  clip_preview(&joined, 360)
}

fn message_visible_bytes(message: &Message) -> usize {
  match message {
    Message::System { content, .. }
    | Message::Developer { content, .. }
    | Message::User { content, .. }
    | Message::Assistant { content, .. } => blocks_text_bytes(content),
    Message::Reasoning { plaintext, display, ciphertext, .. } => {
      if !plaintext.is_empty() {
        plaintext.len()
      } else if !display.is_empty() {
        display.len()
      } else {
        ciphertext.len()
      }
    }
    Message::ToolUse { name, arguments, .. } => {
      name.len() + serde_json::to_string(arguments).map_or(0, |text| text.len())
    }
    Message::ToolResult { content, .. } => tool_result_text(content).len(),
    Message::UpstreamCompaction { encrypted_content, .. } => encrypted_content.len(),
  }
}

fn message_preview(message: &Message) -> String {
  match message {
    Message::System { content, .. }
    | Message::Developer { content, .. }
    | Message::User { content, .. }
    | Message::Assistant { content, .. } => blocks_preview(content),
    Message::Reasoning { display, plaintext, ciphertext, .. } => {
      let source = if !display.trim().is_empty() {
        display.as_str()
      } else if !plaintext.trim().is_empty() {
        plaintext.as_str()
      } else if !ciphertext.is_empty() {
        "[opaque reasoning]"
      } else {
        ""
      };
      clip_preview(source, 360)
    }
    Message::ToolUse { arguments, .. } => tool_use_preview(arguments),
    Message::ToolResult { name, content, .. } => tool_result_preview(name, content),
    Message::UpstreamCompaction { metadata, .. } => {
      if let Some(handoff) = metadata.get("handoff").and_then(Value::as_str)
        && !handoff.trim().is_empty()
      {
        clip_preview(handoff, 360)
      } else {
        "[upstream compaction]".to_string()
      }
    }
  }
}

fn tool_use_preview(arguments: &Value) -> String {
  if let Some(object) = arguments.as_object() {
    for key in ["command", "query", "path", "url"] {
      if let Some(value) = object.get(key).and_then(Value::as_str)
        && !value.trim().is_empty()
      {
        return clip_preview(value, 360);
      }
    }
    let mut scalars = Vec::new();
    for (key, value) in object {
      if scalars.len() >= 3 {
        break;
      }
      let rendered = match value {
        Value::String(s) if !s.trim().is_empty() => clip_preview(s, 120),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => continue,
      };
      scalars.push(format!("{key}={rendered}"));
    }
    if !scalars.is_empty() {
      return clip_preview(&scalars.join(" "), 360);
    }
  }
  clip_preview(&arguments.to_string(), 360)
}

fn tool_result_preview(name: &str, content: &Value) -> String {
  let output = content.get("output");
  if name == "shell_edit"
    && let Some(edits) = output.and_then(|o| o.get("edits")).and_then(Value::as_array)
    && !edits.is_empty()
  {
    let mut parts = Vec::new();
    for edit in edits.iter().take(3) {
      let path = edit.get("path").and_then(Value::as_str).unwrap_or("");
      let added = edit.get("added").and_then(Value::as_u64);
      let removed = edit.get("removed").and_then(Value::as_u64);
      let status = edit.get("status").and_then(Value::as_str).unwrap_or("");
      if let (Some(a), Some(r)) = (added, removed) {
        parts.push(format!("{path} (+{a}/-{r})"));
      } else if !status.is_empty() {
        parts.push(format!("{path} ({status})"));
      } else if !path.is_empty() {
        parts.push(path.to_string());
      }
    }
    if !parts.is_empty() {
      return clip_preview(&parts.join(", "), 360);
    }
  }
  if let Some(count) = result_count(content) {
    if let Some(first) =
      content.get("model_text").and_then(Value::as_str).and_then(first_non_empty_line)
    {
      return clip_preview(first, 360);
    }
    return format!("{count} results");
  }
  for candidate in [
    output.and_then(|o| o.get("error")).and_then(Value::as_str),
    content.get("error").and_then(Value::as_str),
    output.and_then(|o| o.get("message")).and_then(Value::as_str),
    output.and_then(|o| o.get("output")).and_then(Value::as_str),
    output.and_then(|o| o.get("stdout")).and_then(Value::as_str),
    output.and_then(|o| o.get("text")).and_then(Value::as_str),
    content.get("model_text").and_then(Value::as_str),
  ] {
    if let Some(line) = candidate.and_then(first_non_empty_line) {
      return clip_preview(line, 360);
    }
  }
  let text = tool_result_text(content);
  let line = first_non_empty_line(&text).unwrap_or(&text);
  clip_preview(line, 360)
}

fn result_count(content: &Value) -> Option<usize> {
  let output = content.get("output")?;
  for key in ["results", "items", "matches", "entries"] {
    if let Some(array) = output.get(key).and_then(Value::as_array) {
      return Some(array.len());
    }
  }
  None
}

fn tool_summary(message: &Message) -> Option<Value> {
  match message {
    Message::ToolUse { call_id, name, .. } => Some(json!({
      "name": name,
      "call_id": call_id,
      "exit_code": Value::Null,
      "state": Value::Null,
      "failed": false,
      "result_count": Value::Null,
    })),
    Message::ToolResult { call_id, name, content, .. } => {
      let exit_code = content
        .pointer("/output/process/exit_code")
        .or_else(|| content.pointer("/output/exit_code"))
        .and_then(Value::as_i64);
      let state = content
        .pointer("/output/process/status")
        .or_else(|| content.get("status"))
        .and_then(Value::as_str);
      let failed = tool_result_is_error(content);
      let count = result_count(content);
      Some(json!({
        "name": name,
        "call_id": call_id,
        "exit_code": exit_code,
        "state": state,
        "failed": failed,
        "result_count": count,
      }))
    }
    _ => None,
  }
}

fn first_non_empty_line(text: &str) -> Option<&str> {
  text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn clip_preview(text: &str, max_chars: usize) -> String {
  let mut out = String::new();
  let mut count = 0usize;
  let mut in_space = false;
  for ch in text.trim().chars() {
    if ch.is_whitespace() {
      if !in_space && !out.is_empty() {
        if count >= max_chars {
          out.push('…');
          return out;
        }
        out.push(' ');
        count += 1;
        in_space = true;
      }
    } else {
      if count >= max_chars {
        out.push('…');
        return out;
      }
      out.push(ch);
      count += 1;
      in_space = false;
    }
  }
  out
}

fn project_list(mut page: RecordPage<Value>) -> Value {
  for record in &mut page.items {
    crate::application::session::project_record(record);
  }
  json!({"items":page.items,"next":page.next,"total":page.total})
}
fn project_conversation(row: ConversationRow) -> Value {
  let mut value = match row.entry {
    ConversationEntry::Session(mut record) => {
      record["kind"] = "session".into();
      record
    }
    ConversationEntry::Folder { record, size } => {
      let mut folder = json!(record);
      folder["items"] = json!(size);
      json!({"kind":"folder","folder":folder})
    }
  };
  value["parent"] = json!(row.parent);
  value["pinned"] = json!(row.pinned);
  value
}

fn message_role(message: &Message) -> &'static str {
  match message {
    Message::System { .. } => "System",
    Message::Developer { .. } => "Developer",
    Message::User { .. } => "User",
    Message::Assistant { .. } => "Assistant",
    Message::Reasoning { .. } => "Reasoning",
    Message::ToolUse { .. } => "ToolUse",
    Message::ToolResult { .. } => "ToolResult",
    Message::UpstreamCompaction { .. } => "UpstreamCompaction",
  }
}

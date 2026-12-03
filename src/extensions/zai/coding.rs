//! The two Coding Plan products share an MCP wire, not credentials or destinations.
use crate::{
  extensions::shared::web_search::{SearchQuery, SearchResult},
  mcp::read::{Client, MAX_WIRE, Tool, refused},
  protocol::error::{
    Error,
    mcp_read::{Diagnostic, Reason, Stage},
  },
};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(crate) enum Region {
  China,
  Global,
}

impl Region {
  pub(crate) fn for_search(preset: &str) -> Option<Self> {
    match preset {
      "zhipu_coding_search" => Some(Self::China),
      "zai_coding_search" => Some(Self::Global),
      _ => None,
    }
  }
  pub(crate) fn for_fetch(preset: &str) -> Option<Self> {
    match preset {
      "zhipu_coding_fetch" => Some(Self::China),
      "zai_coding_fetch" => Some(Self::Global),
      _ => None,
    }
  }
  pub(crate) fn account(self) -> &'static str {
    match self {
      Self::China => "zhipu_coding_cn",
      Self::Global => "zai_coding_global",
    }
  }
  pub(crate) fn search_endpoint(self) -> &'static str {
    match self {
      Self::China => "https://open.bigmodel.cn/api/mcp/web_search_prime/mcp",
      Self::Global => "https://api.z.ai/api/mcp/web_search_prime/mcp",
    }
  }
  fn fetch_endpoint(self) -> &'static str {
    match self {
      Self::China => "https://open.bigmodel.cn/api/mcp/web_reader/mcp",
      Self::Global => "https://api.z.ai/api/mcp/web_reader/mcp",
    }
  }
  pub(crate) async fn search(
    self,
    client: &Client,
    key: &str,
    query: &SearchQuery,
  ) -> Result<Vec<SearchResult>, Error> {
    if !(1..=400).contains(&query.query.chars().count()) || query.query.trim().is_empty() {
      return Err(Error::Build("search query must contain 1–400 characters".into()));
    }
    let tool = match self {
      // Verified on the fixed CN Streamable HTTP endpoint, not the legacy GET/SSE transport.
      Self::China => {
        Tool { names: &["webSearchPrime", "web_search_prime"], allow_2024_11_05: true }
      }
      Self::Global => Tool { names: &["webSearchPrime"], allow_2024_11_05: false },
    };
    let reply = client
      .call(self.search_endpoint(), key, tool, |schema| {
        arguments(schema, &["query", "search_query"], &query.query, false)
      })
      .await?;
    search_results(payload(reply, key)?)
  }
  pub(crate) async fn fetch(
    self,
    client: &Client,
    key: &str,
    url: &str,
    refresh: bool,
  ) -> Result<(String, String), Error> {
    let tool = Tool { names: &["webReader"], allow_2024_11_05: matches!(self, Self::China) };
    let reply = client
      .call(self.fetch_endpoint(), key, tool, |schema| arguments(schema, &["url"], url, refresh))
      .await?;
    let page = payload(reply, key)?;
    let page = page.get("reader_result").unwrap_or(&page);
    if !page.is_object() {
      return Err(invalid_result(Reason::ReaderShape));
    }
    let body = field(page, &["content", "markdown"], Reason::ReaderBody)?
      .filter(|s| !s.trim().is_empty())
      .ok_or_else(|| invalid_result(Reason::ReaderBody))?;
    Ok((field(page, &["title"], Reason::ReaderShape)?.unwrap_or_default(), body))
  }
}

fn schema_error(reason: Reason) -> Error {
  Error::McpRead(Diagnostic::new(Stage::ToolsList, reason))
}
fn decode_error(reason: Reason) -> Error {
  Error::McpRead(Diagnostic::new(Stage::ResultDecode, reason))
}
fn invalid_result(reason: Reason) -> Error {
  Error::McpRead(Diagnostic::new(Stage::ResultValidate, reason))
}
/// Build only an unambiguous request supported by the advertised input schema. Metadata is
/// ignored; object constraints we cannot interpret, alternate required fields, and property
/// assertions we cannot check fail closed. No 'try both spellings' requests.
fn arguments(
  schema: &Value,
  target_names: &[&str],
  value: &str,
  refresh: bool,
) -> Result<Value, Error> {
  const OBJECT_FIELDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "$schema",
    "title",
    "description",
    "examples",
    "default",
  ];
  if schema["type"] != "object" || !keys_allowed(schema, OBJECT_FIELDS) {
    return Err(schema_error(Reason::InputSchema));
  }
  let properties =
    schema["properties"].as_object().ok_or_else(|| schema_error(Reason::InputSchema))?;
  let required = match schema.get("required") {
    None => &[][..],
    Some(list) => {
      list.as_array().ok_or_else(|| schema_error(Reason::RequiredArguments))?.as_slice()
    }
  };
  let mut known = target_names.iter().copied().filter(|name| properties.contains_key(*name));
  let target = match required {
    [required] => required
      .as_str()
      .filter(|name| target_names.contains(name))
      .ok_or_else(|| schema_error(Reason::RequiredArguments))?,
    [] => {
      let target = known.next().ok_or_else(|| schema_error(Reason::RequiredArguments))?;
      if known.next().is_some() {
        return Err(schema_error(Reason::RequiredArguments));
      }
      target
    }
    _ => return Err(schema_error(Reason::RequiredArguments)),
  };
  let string = properties.get(target).ok_or_else(|| schema_error(Reason::ArgumentSchema))?;
  if !keys_allowed(
    string,
    &["type", "description", "title", "examples", "default", "minLength", "maxLength", "format"],
  ) || string["type"] != "string"
    || string.get("format").is_some_and(|f| target != "url" || f != "uri")
  {
    return Err(schema_error(Reason::ArgumentSchema));
  }
  for (field, min) in [("minLength", true), ("maxLength", false)] {
    if let Some(bound) = string.get(field) {
      let bound = bound.as_u64().ok_or_else(|| schema_error(Reason::ArgumentSchema))?;
      let len = value.chars().count() as u64;
      if (min && len < bound) || (!min && len > bound) {
        return Err(schema_error(Reason::ArgumentSchema));
      }
    }
  }
  let mut args = json!({ (target): value });
  if refresh {
    // These optional boolean names express an upstream cache bypass; no generic flag is sent.
    let options = ["no_cache", "refresh"]
      .into_iter()
      .filter(|name| properties.contains_key(*name))
      .collect::<Vec<_>>();
    let [name] = options.as_slice() else {
      return Err(schema_error(Reason::RefreshUnsupported));
    };
    let prop = &properties[*name];
    if prop["type"] != "boolean"
      || !keys_allowed(prop, &["type", "title", "description", "default", "examples"])
    {
      return Err(schema_error(Reason::RefreshUnsupported));
    }
    args[*name] = Value::Bool(true);
  }
  Ok(args)
}
fn keys_allowed(obj: &Value, keys: &[&str]) -> bool {
  obj.as_object().is_some_and(|fields| fields.keys().all(|field| keys.contains(&field.as_str())))
}

/// Decode only structuredContent or a single JSON text block, optionally wrapped once in a
/// JSON string. Never join text blocks, guess at prose, or recurse through string wrappers.
fn payload(mut reply: Value, key: &str) -> Result<Value, Error> {
  if !reply.is_object() {
    return Err(decode_error(Reason::ToolResult));
  }
  match reply.get("isError") {
    Some(Value::Bool(true)) => return Err(refused(&reply["structuredContent"], false)),
    None | Some(Value::Bool(false)) => (),
    _ => return Err(decode_error(Reason::ToolResult)),
  }
  let value = if reply.get("structuredContent").is_some() {
    if !reply["structuredContent"].is_object() {
      return Err(decode_error(Reason::StructuredContent));
    }
    reply["structuredContent"].take()
  } else {
    let bad_block = || decode_error(Reason::TextBlock);
    let content = reply["content"].as_array().ok_or_else(bad_block)?;
    let [block] = content.as_slice() else { return Err(bad_block()) };
    if block["type"] != "text" {
      return Err(bad_block());
    }
    let raw = block["text"].as_str().ok_or_else(bad_block)?;
    check_text(raw, key)?;
    let first: Value = serde_json::from_str(raw).map_err(|_| decode_error(Reason::TextNotJson))?;
    let value = if let Value::String(inner) = first {
      check_text(&inner, key)?;
      let value: Value =
        serde_json::from_str(&inner).map_err(|_| decode_error(Reason::NestedTextNotJson))?;
      if value.is_string() {
        return Err(decode_error(Reason::TextNestingLimit));
      }
      value
    } else {
      first
    };
    if !value.is_object() && !value.is_array() {
      return Err(decode_error(Reason::TextValueType));
    }
    value
  };
  // Detect echoes in decoded strings, including JSON-escaped values and member names.
  fn reflects(v: &Value, key: &str) -> bool {
    match v {
      Value::String(s) => s.contains(key),
      Value::Array(a) => a.iter().any(|v| reflects(v, key)),
      Value::Object(o) => o.iter().any(|(n, v)| n.contains(key) || reflects(v, key)),
      _ => false,
    }
  }
  if reflects(&value, key) {
    return Err(decode_error(Reason::CredentialReflection));
  }
  Ok(value)
}
fn check_text(text: &str, key: &str) -> Result<(), Error> {
  if text.len() > MAX_WIRE {
    return Err(decode_error(Reason::BodyTooLarge));
  }
  if text.contains(key) {
    return Err(decode_error(Reason::CredentialReflection));
  }
  Ok(())
}
fn field(item: &Value, keys: &[&str], reason: Reason) -> Result<Option<String>, Error> {
  for name in keys {
    match item.get(*name) {
      Some(Value::String(s)) => return Ok(Some(s.clone())),
      None | Some(Value::Null) => continue,
      _ => return Err(invalid_result(reason)),
    }
  }
  Ok(None)
}
fn search_results(value: Value) -> Result<Vec<SearchResult>, Error> {
  let hits = value
    .as_array()
    .or_else(|| {
      value.get("results").or_else(|| value.get("search_result")).and_then(Value::as_array)
    })
    .ok_or_else(|| invalid_result(Reason::SearchResultList))?;
  hits
    .iter()
    .map(|item| {
      if !item.is_object() {
        return Err(invalid_result(Reason::SearchEntry));
      }
      let bad_url = || invalid_result(Reason::SearchEntryUrl);
      let url = field(item, &["url", "link"], Reason::SearchEntryUrl)?.ok_or_else(bad_url)?;
      let parsed = reqwest::Url::parse(&url).map_err(|_| bad_url())?;
      if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
      {
        return Err(bad_url());
      }
      Ok(SearchResult {
        url,
        title: field(item, &["title"], Reason::SearchEntry)?.unwrap_or_default(),
        snippet: field(item, &["snippet", "summary", "content"], Reason::SearchEntry)?,
        site: field(item, &["site", "site_name", "media"], Reason::SearchEntry)?,
        published: field(item, &["published", "publish_date"], Reason::SearchEntry)?,
      })
    })
    .collect()
}

//! The two Coding Plan products share an MCP wire, not credentials or destinations.
use crate::{
  extensions::shared::web_search::{SearchQuery, SearchResult},
  mcp::read::{Client, refused},
  protocol::error::Error,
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
    let reply = client
      .call(self.search_endpoint(), key, "webSearchPrime", |schema| {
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
    let reply = client
      .call(self.fetch_endpoint(), key, "webReader", |schema| {
        arguments(schema, &["url"], url, refresh)
      })
      .await?;
    let page = payload(reply, key)?;
    let page = page.get("reader_result").unwrap_or(&page);
    let body = field(page, &["content", "markdown"])?
      .filter(|s| !s.trim().is_empty())
      .ok_or_else(malformed)?;
    Ok((field(page, &["title"])?.unwrap_or_default(), body))
  }
}

fn malformed() -> Error {
  Error::Malformed("Coding Plan MCP returned an invalid or unsupported tool result".into())
}
fn schema_error() -> Error {
  Error::build_unsupported(
    "tool arguments",
    "Coding Plan MCP",
    "the declared input schema is not supported; no tool call was sent",
  )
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
    return Err(schema_error());
  }
  let properties = schema["properties"].as_object().ok_or_else(schema_error)?;
  let required = match schema.get("required") {
    None => &[][..],
    Some(list) => list.as_array().ok_or_else(schema_error)?.as_slice(),
  };
  let mut known = target_names.iter().copied().filter(|name| properties.contains_key(*name));
  let target = match required {
    [required] => {
      required.as_str().filter(|name| target_names.contains(name)).ok_or_else(schema_error)?
    }
    [] => {
      let target = known.next().ok_or_else(schema_error)?;
      if known.next().is_some() {
        return Err(schema_error());
      }
      target
    }
    _ => return Err(schema_error()),
  };
  let string = properties.get(target).ok_or_else(schema_error)?;
  if !keys_allowed(
    string,
    &["type", "description", "title", "examples", "default", "minLength", "maxLength", "format"],
  ) || string["type"] != "string"
    || string.get("format").is_some_and(|f| target != "url" || f != "uri")
  {
    return Err(schema_error());
  }
  for (field, min) in [("minLength", true), ("maxLength", false)] {
    if let Some(bound) = string.get(field) {
      let bound = bound.as_u64().ok_or_else(schema_error)?;
      let len = value.chars().count() as u64;
      if (min && len < bound) || (!min && len > bound) {
        return Err(schema_error());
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
      return Err(refresh_error());
    };
    let prop = &properties[*name];
    if prop["type"] != "boolean"
      || !keys_allowed(prop, &["type", "title", "description", "default", "examples"])
    {
      return Err(refresh_error());
    }
    args[*name] = Value::Bool(true);
  }
  Ok(args)
}
fn refresh_error() -> Error {
  Error::build_unsupported(
    "upstream cache bypass",
    "Coding Plan MCP",
    "the reader did not advertise a supported refresh option; no tool call was sent",
  )
}
fn keys_allowed(obj: &Value, keys: &[&str]) -> bool {
  obj.as_object().is_some_and(|fields| fields.keys().all(|field| keys.contains(&field.as_str())))
}

/// The vendor docs describe fields, not wire schemas. Decode only these narrow compatibility
/// shapes, from MCP structuredContent or a single JSON text block. Unknown shapes stay errors.
fn payload(mut reply: Value, key: &str) -> Result<Value, Error> {
  if !reply.is_object() {
    return Err(malformed());
  }
  match reply.get("isError") {
    Some(Value::Bool(true)) => return Err(refused(&reply["structuredContent"], false)),
    None | Some(Value::Bool(false)) => (),
    _ => return Err(malformed()),
  }
  let value = if reply.get("structuredContent").is_some() {
    if !reply["structuredContent"].is_object() {
      return Err(malformed());
    }
    reply["structuredContent"].take()
  } else {
    let content = reply["content"].as_array().ok_or_else(malformed)?;
    let [block] = content.as_slice() else {
      return Err(malformed());
    };
    if block["type"] != "text" {
      return Err(malformed());
    }
    serde_json::from_str(block["text"].as_str().ok_or_else(malformed)?).map_err(|_| malformed())?
  };
  // Don't relay an upstream echo of the authorization secret (including in key names).
  fn reflects(v: &Value, key: &str) -> bool {
    match v {
      Value::String(s) => s.contains(key),
      Value::Array(a) => a.iter().any(|v| reflects(v, key)),
      Value::Object(o) => o.iter().any(|(n, v)| n.contains(key) || reflects(v, key)),
      _ => false,
    }
  }
  if reflects(&value, key) {
    return Err(malformed());
  }
  Ok(value)
}
fn field(item: &Value, keys: &[&str]) -> Result<Option<String>, Error> {
  if !item.is_object() {
    return Err(malformed());
  }
  for name in keys {
    match item.get(*name) {
      Some(Value::String(s)) => return Ok(Some(s.clone())),
      None | Some(Value::Null) => continue,
      _ => return Err(malformed()),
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
    .ok_or_else(malformed)?;
  hits
    .iter()
    .map(|item| {
      let url = field(item, &["url", "link"])?.ok_or_else(malformed)?;
      let parsed = reqwest::Url::parse(&url).map_err(|_| malformed())?;
      if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
      {
        return Err(malformed());
      }
      Ok(SearchResult {
        url,
        title: field(item, &["title"])?.unwrap_or_default(),
        snippet: field(item, &["snippet", "summary", "content"])?,
        site: field(item, &["site", "site_name", "media"])?,
        published: field(item, &["published", "publish_date"])?,
      })
    })
    .collect()
}

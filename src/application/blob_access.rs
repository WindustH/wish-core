//! One session-scoped file capability for the model tool and `wish blob` command.
use super::{app::App, attachments, error::ApplicationError, session::SessionSlot};
use crate::{protocol::Tool, storage::blobs};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::io::AsyncReadExt;

// Keep coordinates exact across the CLI, JSON clients and the browser.
pub(crate) const MAX_MENTION_LINE: u64 = 9_007_199_254_740_991;

fn yes() -> bool {
  true
}
fn limit() -> usize {
  80
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
  List {
    #[serde(default = "yes")]
    all: bool,
    #[serde(default)]
    start: usize,
    #[serde(default = "limit")]
    limit: usize,
  },
  Add {
    path: String,
    name: Option<String>,
    visible: Option<bool>,
  },
  #[serde(alias = "symlink")]
  Link {
    path: String,
    visible: Option<bool>,
  },
  Website {
    url: String,
    name: Option<String>,
  },
  Mention {
    source: String,
    label: Option<String>,
    page: Option<u32>,
    time: Option<f64>,
    line: Option<u64>,
    visible: Option<bool>,
  },
  Update {
    id: String,
    visible: Option<bool>,
    pinned: Option<bool>,
  },
  Delete {
    id: String,
  },
}
pub fn specification() -> Tool {
  Tool {
    name: "blob".into(),
    description: "Manage files belonging to this session. IDs and paths accept session environment aliases such as $WISH_BLOB_ID_0 and $WISH_BLOB_ROOT/$WISH_BLOB_ID_0. Markdown also accepts [file](wish://blob/$WISH_SESSION_ID_0/$WISH_BLOB_ID_0). list includes hidden files by default. add copies a local file; link (symlink) records its local path without copying or modifying it. website adds a live local development website to the Library using url and optional name. mention accepts a blob ID or local path (silently linked), returns a clickable user-facing reference and Markdown; optional page is a 1-based PDF page, and time is video/audio seconds. Optional line targets one 1-based text line and cannot be combined with page or time. Include the returned Markdown in your answer, or write [label](/absolute/path/file) directly without calling mention; append #line=N, #page=N or #time=SECONDS for a location. A line anchor is #line=N on wish://blob links too. add/link appear in the Library by default; mention alone does not add to the displayed Library. update sets visible/pinned. delete removes stored bytes or the link, NEVER the original linked file; refused for images required by current/standby context or pending input. Hiding is always available.".into(),
    input_schema: json!({"type":"object","required":["action"],"properties":{
      "action":{"type":"string","enum":["list","add","link","symlink","website","mention","update","delete"]},
      "all":{"type":"boolean"},"start":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":200},
      "id":{"type":"string","description":"Session-local blob ID"},
      "path":{"type":"string","x-preserve-whitespace":true},
      "url":{"type":"string","description":"Development host loopback HTTP(S) URL for a website resource"},
      "source":{"type":"string","description":"Blob ID or local file path, resolved relative to this session's working directory","x-preserve-whitespace":true},
      "name":{"type":"string"},"label":{"type":"string"},
      "page":{"type":"integer","minimum":1},"time":{"type":"number","minimum":0},
      "line":{"type":"integer","minimum":1,"maximum":MAX_MENTION_LINE,"description":"One 1-based text line for mention; cannot be combined with page or time"},
      "visible":{"type":"boolean"},"pinned":{"type":"boolean"}
    },"additionalProperties":false}),
  }
}
pub fn parse_request(arguments: &Value) -> Result<Request, ApplicationError> {
  // The generic optional-field normalizer treats null or empty strings as omission.
  // An explicitly supplied line coordinate must be a positive JSON integer instead.
  if let Some(line) = arguments.get("line")
    && !line.as_u64().is_some_and(|n| (1..=MAX_MENTION_LINE).contains(&n))
  {
    return Err(ApplicationError::invalid(format!(
      "line must be an integer from 1 to {MAX_MENTION_LINE}"
    )));
  }
  let value = crate::tool::arguments::normalize(arguments, &specification().input_schema)
    .map_err(ApplicationError::invalid)?;
  let request = serde_json::from_value(value)
    .map_err(|e| ApplicationError::invalid(format!("{e}; use wish blob --help")))?;
  if matches!(
    &request,
    Request::Mention { line: Some(_), page: Some(_), .. }
      | Request::Mention { line: Some(_), time: Some(_), .. }
  ) {
    return Err(ApplicationError::invalid("line cannot be combined with page or time"));
  }
  Ok(request)
}
fn path(slot: &SessionSlot, value: &str) -> Result<PathBuf, ApplicationError> {
  if value.is_empty() || value.contains('\0') {
    return Err(ApplicationError::invalid("supply a local file path"));
  }
  let path = PathBuf::from(value);
  Ok(if path.is_absolute() { path } else { slot.get_descriptor().cwd.join(path) })
}
pub async fn execute(
  app: &Arc<App>,
  slot: Arc<SessionSlot>,
  mut request: Request,
) -> Result<Value, ApplicationError> {
  app.lifecycle.require_open()?;
  slot.require_live()?;
  match &mut request {
    Request::Add { path, .. } | Request::Link { path, .. } => *path = slot.aliases.expand(path)?,
    Request::Mention { source, .. } => *source = slot.aliases.expand(source)?,
    Request::Update { id, .. } | Request::Delete { id } => *id = slot.aliases.expand(id)?,
    Request::List { .. } | Request::Website { .. } => {}
  }
  let descriptor = slot.get_descriptor();
  if !descriptor.tools.blob {
    return Err(ApplicationError::conflict("blob is disabled for this session"));
  }
  let owner = descriptor.id;
  match request {
    Request::List { all, start, limit } => {
      serde_json::to_value(attachments::list(app, &owner, start, limit, all).await?)
        .map_err(ApplicationError::internal)
    }
    Request::Add { path: input, name, visible } => {
      let path = path(&slot, &input)?;
      let name = name.or_else(|| path.file_name().map(|name| name.to_string_lossy().into_owned()));
      let metadata = tokio::fs::metadata(&path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
          ApplicationError::not_found()
        } else {
          ApplicationError::invalid(error.to_string())
        }
      })?;
      if !metadata.is_file() {
        return Err(ApplicationError::invalid("path must be a regular file"));
      }
      let mut options = tokio::fs::OpenOptions::new();
      options.read(true);
      // The path may be replaced between metadata and open; a FIFO must never block a worker.
      #[cfg(unix)]
      options.custom_flags(libc::O_NONBLOCK);
      let file =
        options.open(path).await.map_err(|error| ApplicationError::invalid(error.to_string()))?;
      if !file.metadata().await.map_err(ApplicationError::internal)?.is_file() {
        return Err(ApplicationError::invalid("path must be a regular file"));
      }
      let stream = futures_util::stream::try_unfold(file, |mut file| async move {
        let mut bytes = vec![0u8; 64 * 1024];
        let count = file.read(&mut bytes).await?;
        if count == 0 {
          return Ok::<_, std::io::Error>(None);
        }
        bytes.truncate(count);
        Ok(Some((bytes, file)))
      });
      let blob =
        attachments::upload_stream(app, &owner, stream, visible == Some(false), name).await?;
      Ok(json!(blob))
    }
    Request::Website { url, name } => Ok(json!(
      super::websites::create(app, &owner, super::websites::Website { url, name, parent: None })
        .await?
    )),
    Request::Link { path: input, visible } => {
      let path = path(&slot, &input)?;
      Ok(json!(
        attachments::link(app, &owner, &path.to_string_lossy(), visible == Some(false)).await?
      ))
    }
    Request::Update { id, visible, pinned } => Ok(json!(
      attachments::update_library(
        app,
        &owner,
        &id,
        blobs::library::Patch { visible, pinned, ..Default::default() }
      )
      .await?
    )),
    Request::Delete { id } => {
      attachments::delete(app, &owner, &id).await?;
      Ok(json!({"deleted":true,"id":id}))
    }
    Request::Mention { source, label, page, time, line, visible } => {
      if page == Some(0) || time.is_some_and(|time| !time.is_finite() || time < 0.) {
        return Err(ApplicationError::invalid(
          "page must be at least 1; time must be finite non-negative seconds",
        ));
      }
      if label.as_ref().is_some_and(|s| s.len() > 1024) {
        return Err(ApplicationError::invalid("label exceeds 1024 bytes"));
      }
      let source = std::path::Path::new(&source)
        .strip_prefix(slot.aliases.root())
        .ok()
        .and_then(|path| path.to_str())
        .filter(|id| blobs::is_blob_id(id))
        .map(str::to_owned)
        .unwrap_or(source);
      let (id, file_name) = if blobs::is_blob_id(&source) {
        (source, None)
      } else {
        let path = path(&slot, &source)?;
        let blob = attachments::link(app, &owner, &path.to_string_lossy(), true).await?;
        (blob.id, path.file_name().map(|s| s.to_string_lossy().into_owned()))
      };
      let metadata = serde_json::to_value(attachments::metadata(app, &owner, &id).await?)
        .map_err(ApplicationError::internal)?;
      if let Some(visible) = visible {
        attachments::update_library(
          app,
          &owner,
          &id,
          blobs::library::Patch { visible: Some(visible), pinned: None, ..Default::default() },
        )
        .await?;
      }
      let name = label
        .or(file_name)
        .or_else(|| metadata["name"].as_str().map(str::to_owned))
        .unwrap_or_else(|| id[..12].into());
      let mut url = reqwest::Url::parse("wish://blob/").map_err(ApplicationError::internal)?;
      url
        .path_segments_mut()
        .map_err(|_| ApplicationError::internal("blob URL"))?
        .clear()
        .push(&owner)
        .push(&id);
      if page.is_some() || time.is_some() {
        let mut query = url.query_pairs_mut();
        if let Some(page) = page {
          query.append_pair("page", &page.to_string());
        }
        if let Some(time) = time {
          query.append_pair("time", &time.to_string());
        }
      }
      if let Some(line) = line {
        url.set_fragment(Some(&format!("line={line}")));
      }
      let label = name
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace(['\n', '\r'], " ");
      let mut mention = json!({"owner":owner,"id":id,"name":name,"mime_type":metadata["mime_type"],"page":page,"time":time});
      if let Some(line) = line {
        mention["line"] = line.into();
      }
      Ok(json!({"mention":mention,"markdown":format!("[{label}](<{url}>)")}))
    }
  }
}

//! Scoped resource access. Supplier wire formats and parameter conversion stay in extensions.
use super::*;
use crate::extensions::{
  image_runtime::ImageRequest,
  invocation::{Failure, Future, Host, Read, Report},
  media_runtime::MediaRequest,
  shared::web_search::SearchQuery,
  transcription_runtime::Transcription,
};
pub(super) struct Adapter<'a> {
  pub tools: &'a SessionTools,
  pub registration: &'static Registration,
  pub services: Vec<Value>,
  pub call_id: &'a str,
  pub model: Option<&'a str>,
  pub control: &'a ExecutionControl,
  pub submission: &'a crate::application::media_generation::Submission,
}
impl Adapter<'_> {
  fn require(&self, permission: Permission) -> Result<(), Failure> {
    if self.registration.permission == permission {
      Ok(())
    } else {
      Err("extension facility not authorized".into())
    }
  }
  // Extension defaults may advance only within the registration's ordered services. Never use
  // the unrestricted chain here: a search query or private URL belongs to this extension.
  async fn read_chain<'b, T, F: std::future::Future<Output = Result<T, String>>>(
    &'b self,
    requested: Option<&'b str>,
    cursor: bool,
    mut run: impl FnMut(Option<&'b str>) -> F,
  ) -> Result<T, Failure> {
    let ids = self
      .services
      .iter()
      .filter_map(|s| s["id"].as_str())
      .filter(|id| requested.is_none_or(|s| s == *id))
      .collect::<Vec<_>>();
    if ids.is_empty() {
      return Err("no enabled service for this extension tool".into());
    }
    if cursor {
      return Ok(run(requested).await?);
    }
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
      let mut errors = Vec::new();
      for id in ids {
        match run(Some(id)).await {
          Ok(v) => return Ok(v),
          Err(e) => {
            errors.push(e);
            let coding_plan = self
              .services
              .iter()
              .find(|s| s["id"] == id)
              .and_then(|s| s["preset"].as_str())
              .is_some_and(|preset| {
                use crate::extensions::package::CodingRegion as Region;
                Region::for_search(preset).is_some() || Region::for_fetch(preset).is_some()
              });
            if coding_plan {
              break;
            }
            let owner = self.tools.slot.upgrade().ok_or("session is closed")?;
            let app = owner.app.upgrade().ok_or("server is closed")?;
            let accounts = app.get_service_accounts();
            let cooling = match self.registration.permission {
              Permission::WebFetch => app.fetch.pool_cooling(id, &accounts),
              Permission::WebSearch => app.search.pool_cooling(id, &accounts),
              _ => false,
            };
            if !cooling {
              break;
            }
          }
        }
      }
      Err(Failure::Rejected(errors.join("; ")))
    })
    .await
    .map_err(|_| Failure::Rejected("web request exceeded the 120 second total budget".into()))?
  }
}
fn paid(error: crate::tool::paid_operation::Failure) -> Failure {
  match error {
    crate::tool::paid_operation::Failure::Rejected(e) => Failure::Rejected(e),
    crate::tool::paid_operation::Failure::Unknown(e) => Failure::Unknown(format!(
      "{e}; upstream may have processed the request; do not automatically resubmit"
    )),
  }
}
impl Host for Adapter<'_> {
  fn image(&self, mut request: ImageRequest) -> Future<'_> {
    Box::pin(async move {
      self.require(Permission::ImageGeneration)?;
      let owner = self.tools.slot.upgrade().ok_or("session is closed")?;
      for image in request
        .images
        .iter_mut()
        .chain(request.mask.iter_mut())
        .chain(request.markup.iter_mut())
        .chain(request.references.iter_mut().map(|reference| &mut reference.image))
      {
        *image = owner.aliases.expand(image).map_err(|e| e.to_string())?;
      }
      request.model = self.model.map(str::to_owned);
      let selected = self.services.iter().find(|service| {
        if let Some(id) = &request.provider {
          return service["id"] == *id;
        }
        let Some(preset) = crate::application::image_generation::presets()
          .iter()
          .find(|p| service["preset"] == p.id)
        else {
          return false;
        };
        let model = self.model.or_else(|| service["model"].as_str()).unwrap_or_default();
        let protocol = preset.protocol;
        protocol.accepts_options(model, &request.options)
          && protocol.accepts_reference_count(model, request.images.len())
          && request.images.iter().all(|image| protocol.accepts_input(model, image))
          && (request.references.is_empty() || protocol.precise_references(model))
          && (request.mask.is_none() || protocol.mask_editing(model))
          && (request.markup.is_none() || protocol.markup_editing(model))
      });
      request.provider = Some(
        selected
          .and_then(|s| s["id"].as_str())
          .ok_or("no enabled compatible extension service")?
          .to_owned(),
      );
      (self.tools.image_generate.0)(request).await.map(Report::json).map_err(paid)
    })
  }
  fn media(&self, mut request: MediaRequest) -> Future<'_> {
    Box::pin(async move {
      request.model = self.model.map(str::to_owned);
      let video = match self.registration.permission {
        Permission::VideoGeneration => true,
        Permission::AudioGeneration => false,
        _ => return Err("extension facility not authorized".into()),
      };
      let owner = self.tools.slot.upgrade().ok_or("session is closed")?;
      let app = owner.app.upgrade().ok_or("server is closed")?;
      for input in &mut request.inputs {
        if let Some(blob) = &mut input.blob_id {
          *blob = owner.aliases.expand(blob).map_err(|e| e.to_string())?;
        }
      }
      let accounts = app.get_service_accounts();
      let hub = if video { &app.videos } else { &app.audio };
      let admission = owner.admit().map_err(|e| e.to_string())?;
      let publication = owner.publication().await.map_err(|e| e.to_string())?;
      hub
        .execute_scoped(
          request,
          self.call_id,
          &owner.blob_dir,
          &accounts,
          crate::application::media_generation::Scope {
            video,
            presets: self.registration.service_presets,
          },
          Some(crate::application::media_generation::Caller {
            app: &app,
            control: self.control,
            submission: self.submission,
            owner: owner.clone(),
            leases: (admission, publication),
          }),
        )
        .await
        .map(Report::json)
        .map_err(|error| {
          if self.submission.cancel() { Failure::Unknown(error) } else { Failure::Rejected(error) }
        })
    })
  }
  fn transcribe(&self, request: Box<dyn Transcription>) -> Future<'_> {
    Box::pin(async move {
      self.require(Permission::Transcription)?;
      if request.registration().name != self.registration.name {
        return Err("extension tool identity mismatch".into());
      }
      let owner = self.tools.slot.upgrade().ok_or("session is closed")?;
      let app = owner.app.upgrade().ok_or("server is closed")?;
      let accounts = app.get_service_accounts();
      // Resolve the session-owned resource before entering the supplier-independent runner.
      let blob_id = owner.aliases.expand(request.blob_id()).map_err(|e| e.to_string())?;
      app
        .asr
        .transcribe_scoped(request, blob_id, &owner.blob_dir, &accounts, self.model)
        .await
        .map(Report::json)
        .map_err(paid)
    })
  }
  fn read(&self, request: Read) -> Future<'_> {
    Box::pin(async move {
      self.require(Permission::WebFetch)?;
      let allowed: Vec<_> = self.services.iter().filter_map(|s| s["id"].as_str()).collect();
      let page = self
        .read_chain(
          request.service.as_deref(),
          request.cursor.as_deref().is_some_and(|s| !s.trim().is_empty()),
          |provider| {
            self.tools.web_fetch.read(
              request.url.as_deref(),
              request.cursor.as_deref(),
              request.refresh,
              provider,
              &allowed,
              self.registration.extension,
            )
          },
        )
        .await?;
      Ok(Report {
        text: crate::application::fetch::reader::render(&page.output, self.registration.name),
        output: page.output,
        metadata: page.metadata,
      })
    })
  }
  fn search(&self, mut query: SearchQuery, service: Option<String>) -> Future<'_> {
    Box::pin(async move {
      self.require(Permission::WebSearch)?;
      query.model = self.model.map(str::to_owned);
      self
        .read_chain(service.as_deref(), false, |id| {
          self.tools.web_search.run(query.clone(), id.map(str::to_owned))
        })
        .await
    })
  }
}

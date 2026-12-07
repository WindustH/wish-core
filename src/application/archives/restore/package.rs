//! Read the native v1 package; never expand ZIP names with a generic extractor.
use crate::{
  application::{
    app::App,
    error::{ApplicationError as Error, ErrorKind},
    session::Descriptor,
  },
  session::{RestoreSession, Session},
  storage::{
    Storage, StorageOptions,
    archive::{ArchiveList, ArchiveRows},
    blobs::{self, Blob},
    management::{FolderRecord, FolderTree, archives::SessionTree},
  },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
  collections::{BTreeMap, BTreeSet},
  fs::File,
  io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
  path::Path,
};
use zip::{CompressionMethod, ZipArchive};

const MAX_ARCHIVE: u64 = 16 << 30;
const MAX_EXPANDED: u64 = 32 << 30;
const MAX_ENTRY: u64 = 4 << 30;
const MAX_FILES: usize = 32_768;
const MAX_MEMBERS: usize = 1024;
const MAX_ENGINE: u64 = 96 << 20;
const MAX_ROWS: usize = 750_000;
const MAX_LINE: u64 = 16 << 20;
const MAX_METADATA: u64 = 16 << 20;
const MAX_REWRITTEN_METADATA: u64 = 64 << 20;

pub(super) type Warnings = BTreeMap<&'static str, u64>;
pub(super) fn warn(warnings: &mut Warnings, code: &'static str, count: u64) {
  if count > 0 {
    *warnings.entry(code).or_default() += count;
  }
}
pub(super) fn invalid() -> Error {
  Error::invalid("Archive data is incomplete, inconsistent, or damaged")
    .with_code("archive.restore_invalid")
    .with_kind(ErrorKind::Rejected)
}
pub(super) fn version() -> Error {
  Error::invalid("Archive format or storage schema is not supported for restoration")
    .with_code("archive.restore_version_unsupported")
    .with_kind(ErrorKind::Rejected)
}
pub(super) fn too_large() -> Error {
  Error::invalid("Archive exceeds restoration limits")
    .with_code("archive.restore_too_large")
    .with_kind(ErrorKind::TooLarge)
}
pub(super) fn supported(kind: &str) -> bool {
  matches!(kind, "session" | "session_group" | "folder")
}
pub(super) fn unsupported() -> Error {
  Error::invalid("Only complete durable session and folder archives can be restored")
    .with_code("archive.restore_not_supported")
    .with_kind(ErrorKind::Rejected)
}
pub(super) fn platform_unsupported() -> Error {
  Error::invalid("Archive restoration is unavailable on this server platform")
    .with_code("archive.restore_not_supported")
    .with_kind(ErrorKind::Rejected)
}
pub(super) fn canonical_uuid(id: &str) -> bool {
  uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}
fn valid_id(value: &Value) -> Result<String, Error> {
  value.as_str().filter(|id| canonical_uuid(id)).map(str::to_owned).ok_or_else(invalid)
}
#[derive(Clone, Serialize)]
pub(super) struct Root {
  pub kind: &'static str,
  pub id: String,
}

#[derive(Deserialize)]
struct SessionMetadata {
  session: Descriptor,
  #[serde(default)]
  folder: Option<String>,
  #[serde(default)]
  pinned: bool,
  #[serde(default)]
  folder_path: Vec<String>,
}
pub(super) struct Member {
  pub descriptor: Descriptor,
  pub folder: Option<String>,
  pub pinned: bool,
  files: Vec<OwnedFile>,
  links: BTreeSet<String>,
  owned: BTreeSet<String>,
  unfinished: bool,
  env_redacted: bool,
}
pub(super) struct Package {
  pub kind: String,
  pub root: Root,
  pub folders: Vec<FolderRecord>,
  pub members: BTreeMap<String, Member>,
  pub rows: Vec<(String, ArchiveRows)>,
  pub digest: String,
  pub size: u64,
  zip: ZipArchive<File>,
}
struct OwnedFile {
  name: String,
  data: FileData,
}
enum FileData {
  Verified(usize),
  Rewritten(Vec<u8>),
}

/// Validate and rewind the same anchored regular file that will be decoded. The catalog digest
/// is an integrity check, not a reason to trust path strings or defer structural validation.
pub(super) fn open(app: &App, id: &str) -> Result<File, Error> {
  if !canonical_uuid(id) {
    return Err(Error::not_found());
  }
  super::super::writer::open_owned(&app.data_dir.packages(false), Path::new(&format!("{id}.zip")))
    .map_err(|_| invalid())
}
pub(super) fn checksum(file: &mut File, max: u64) -> Result<(String, u64), Error> {
  if file.metadata().map_err(|_| invalid())?.len() > max {
    return Err(too_large());
  }
  let mut digest = Sha256::new();
  file.rewind().map_err(|_| invalid())?;
  let n = io::copy(&mut file.take(max + 1), &mut crate::utils::DigestWriter(&mut digest))
    .map_err(|_| invalid())?;
  if n > max {
    return Err(too_large());
  }
  file.rewind().map_err(|_| invalid())?;
  Ok((hex::encode(digest.finalize()), n))
}

// Before the library builds its central-directory map, cap the native footer's entry count
// and bytes. Wish never writes comments or multi-disk packages. ZIP64 is a normal writer mode.
fn footer(file: &mut File, size: u64) -> Result<(u64, usize), Error> {
  fn read<const N: usize>(file: &mut File, offset: u64) -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    file
      .seek(SeekFrom::Start(offset))
      .and_then(|_| file.read_exact(&mut bytes))
      .map_err(|_| invalid())?;
    Ok(bytes)
  }
  let end = size.checked_sub(22).ok_or_else(invalid)?;
  let record = read::<22>(file, end)?;
  let u16_at = |i| u16::from_le_bytes([record[i], record[i + 1]]);
  let u32_at = |i| u32::from_le_bytes([record[i], record[i + 1], record[i + 2], record[i + 3]]);
  if record[..4] != *b"PK\x05\x06"
    || u16_at(4) != 0
    || u16_at(6) != 0
    || u16_at(8) != u16_at(10)
    || u16_at(20) != 0
  {
    return Err(invalid());
  }
  let (mut limit, mut count, mut bytes, mut start) =
    (end, u16_at(10) as u64, u32_at(12) as u64, u32_at(16) as u64);
  if end >= 20 {
    let locator = read::<20>(file, end - 20)?;
    if locator[..4] == *b"PK\x06\x07" {
      if locator[4..8] != [0; 4] || locator[16..20] != [1, 0, 0, 0] {
        return Err(invalid());
      }
      let offset = u64::from_le_bytes(locator[8..16].try_into().map_err(|_| invalid())?);
      if offset.checked_add(56) != Some(end - 20) {
        return Err(invalid());
      }
      let zip64 = read::<56>(file, offset)?;
      let field =
        |i: usize| zip64[i..i + 8].try_into().map(u64::from_le_bytes).map_err(|_| invalid());
      if zip64[..4] != *b"PK\x06\x06"
        || field(4)? != 44
        || zip64[16..24] != [0; 8]
        || field(24)? != field(32)?
      {
        return Err(invalid());
      }
      (limit, count, bytes, start) = (offset, field(32)?, field(40)?, field(48)?);
    }
  }
  if count > MAX_FILES as u64 || bytes > 32 << 20 {
    return Err(too_large());
  }
  if count == 0 || bytes < count * 46 || start.checked_add(bytes) != Some(limit) {
    return Err(invalid());
  }
  file.rewind().map_err(|_| invalid())?;
  Ok((start, count as usize))
}

struct Entries(BTreeMap<String, (usize, u64)>);
impl Entries {
  fn scan(zip: &mut ZipArchive<File>) -> Result<Self, Error> {
    if zip.len() > MAX_FILES {
      return Err(too_large());
    }
    if zip.has_duplicate_names() || zip.offset() != 0 || zip.validate_header_consistency().is_err()
    {
      return Err(invalid());
    }
    let mut paths = BTreeMap::new();
    let mut folded = BTreeMap::new();
    let mut total = 0u64;
    for i in 0..zip.len() {
      let file = zip.by_index(i).map_err(|_| invalid())?;
      let name = std::str::from_utf8(file.name_raw()).map_err(|_| invalid())?;
      if !safe_name(name)
        || !file.is_file()
        || file.unix_mode().is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
        || !matches!(file.compression(), CompressionMethod::Stored | CompressionMethod::Deflated)
      {
        return Err(invalid());
      }
      if file.size() > MAX_ENTRY {
        return Err(too_large());
      }
      total =
        total.checked_add(file.size()).filter(|n| *n <= MAX_EXPANDED).ok_or_else(too_large)?;
      // A file cannot also be an ancestor of another entry. Check both original spelling and
      // portable case equivalence for every component, including implicit directories.
      for (index, _) in name.match_indices('/').chain(std::iter::once((name.len(), ""))) {
        let part = &name[..index];
        let is_file = index == name.len();
        let lower = part.to_lowercase();
        if let Some((previous, was_file)) = folded.insert(lower, (part.to_owned(), is_file))
          && (previous != part || is_file || was_file)
        {
          return Err(invalid());
        }
      }
      paths.insert(name.to_owned(), (i, file.size()));
    }
    Ok(Self(paths))
  }
  fn take(&mut self, name: &str) -> Result<(usize, u64), Error> {
    self.0.remove(name).ok_or_else(invalid)
  }
  fn json<T: DeserializeOwned>(
    &mut self,
    zip: &mut ZipArchive<File>,
    name: &str,
  ) -> Result<T, Error> {
    let entry = self.take(name)?;
    parse(zip, entry, MAX_METADATA)
  }
}
fn safe_name(name: &str) -> bool {
  !name.is_empty()
    && name.len() <= 768
    && name.split('/').count() <= 12
    && name.split('/').all(|part| {
      let base = part.split('.').next().unwrap_or_default().to_ascii_uppercase();
      !part.is_empty()
        && part.len() <= 255
        && !part.ends_with(['.', ' '])
        && !part.chars().any(|c| c.is_control() || "\\:<>\"|?*".contains(c))
        && !matches!(
          base.as_str(),
          "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
        )
    })
}
fn stream(
  zip: &mut ZipArchive<File>,
  (index, size): (usize, u64),
  out: &mut impl Write,
  cancelled: impl Fn() -> bool,
) -> Result<(), Error> {
  let mut entry = zip.by_index(index).map_err(|_| invalid())?.take(size + 1);
  let mut buffer = [0u8; 65536];
  let mut total = 0;
  loop {
    if cancelled() {
      return Err(Error::shutting_down());
    }
    let n = entry.read(&mut buffer).map_err(|_| invalid())?;
    if n == 0 {
      break;
    }
    total += n as u64;
    if total > size {
      return Err(invalid());
    }
    out.write_all(&buffer[..n]).map_err(file_error)?;
  }
  if total != size {
    return Err(invalid());
  }
  Ok(())
}
pub(super) fn file_error(error: io::Error) -> Error {
  if error.kind() == io::ErrorKind::StorageFull { too_large() } else { Error::internal(error) }
}
fn parse<T: DeserializeOwned>(
  zip: &mut ZipArchive<File>,
  entry: (usize, u64),
  max: u64,
) -> Result<T, Error> {
  if entry.1 > max {
    return Err(too_large());
  }
  let mut data = Vec::new();
  stream(zip, entry, &mut data, || false)?;
  serde_json::from_slice(&data).map_err(|_| invalid())
}

impl Package {
  pub fn read(app: &App, id: &str, catalog: &Value) -> Result<Self, Error> {
    if !supported(catalog["kind"].as_str().unwrap_or_default())
      || catalog["expires_at"].is_number()
      || catalog["disposition"] != "archive"
    {
      return Err(unsupported());
    }
    let mut file = open(app, id)?;
    let (digest, size) = checksum(&mut file, MAX_ARCHIVE)?;
    if catalog["sha256"] != digest || catalog["archive_bytes"] != size {
      return Err(invalid());
    }
    let (start, count) = footer(&mut file, size)?;
    let mut zip = ZipArchive::new(file).map_err(|_| invalid())?;
    if zip.central_directory_start() != start || (zip.len() != count && !zip.has_duplicate_names())
    {
      return Err(invalid());
    }
    let mut entries = Entries::scan(&mut zip)?;
    let manifest: Value = entries.json(&mut zip, "manifest.json")?;
    for key in [
      "archive_id",
      "archive_version",
      "kind",
      "disposition",
      "format_version",
      "storage_schema_version",
      "session_id",
      "folder_id",
      "archived_at",
    ] {
      if manifest[key] != catalog[key] {
        return Err(invalid());
      }
    }
    if manifest["archive_id"] != id
      || manifest["disposition"] != "archive"
      || manifest["expires_at"].is_number()
    {
      return Err(invalid());
    }
    let kind = manifest["kind"].as_str().ok_or_else(invalid)?.to_owned();
    let format = manifest["format_version"].as_u64().unwrap_or_default();
    // The original solo writer shipped at format 15, folder archives at 16, and structural
    // session groups at 17. Later formats add settlements, editable instructions and input modes.
    // All use physical schema 4.
    // No global data-dir migration runs here.
    let first = match kind.as_str() {
      "session" => 15,
      "folder" => 16,
      "session_group" => 17,
      _ => return Err(version()),
    };
    if manifest["archive_version"] != 1
      || !(first..=u64::from(crate::migration::LATEST)).contains(&format)
    {
      return Err(version());
    }
    let mut folders = Vec::new();
    let mut group = None;
    let mut folder_members = None;
    let (root, ids) = match kind.as_str() {
      "folder" => {
        let tree: FolderTree = entries.json(&mut zip, "folders.json")?;
        let root = valid_id(&manifest["folder_id"])?;
        if tree.root != root {
          return Err(invalid());
        }
        let ids: BTreeSet<_> = tree.sessions.iter().map(|member| member.id.clone()).collect();
        if ids.len() != tree.sessions.len() {
          return Err(invalid());
        }
        folders = tree.folders;
        folder_members = Some(tree.sessions);
        (Root { kind: "folder", id: root }, ids)
      }
      "session_group" => {
        let tree: SessionTree = entries.json(&mut zip, "sessions.json")?;
        let root = valid_id(&manifest["session_id"])?;
        if tree.root != root {
          return Err(invalid());
        }
        let ids: BTreeSet<_> = tree.members.iter().map(|member| member.id.clone()).collect();
        if ids.len() != tree.members.len() || ids.len() < 2 || !ids.contains(&root) {
          return Err(invalid());
        }
        group = Some(tree);
        (Root { kind: "session", id: root }, ids)
      }
      "session" => {
        let root = valid_id(&manifest["session_id"])?;
        if ["blobs", "shell"].into_iter().any(|key| manifest["included"][key] == false) {
          return Err(unsupported());
        }
        (Root { kind: "session", id: root.clone() }, BTreeSet::from([root]))
      }
      _ => return Err(unsupported()),
    };
    if (!(kind == "folder" && ids.is_empty()) || !manifest["storage_schema_version"].is_null())
      && manifest["storage_schema_version"] != 4
    {
      return Err(version());
    }
    for (record, actual) in [
      (&manifest["counts"]["sessions"], ids.len()),
      (&manifest["counts"]["subfolders"], folders.len().saturating_sub(1)),
      (&manifest["included_sessions"], ids.len()),
    ] {
      if !record.is_null() && record.as_u64() != Some(actual as u64) {
        return Err(invalid());
      }
    }
    if ids.len() + folders.len() > MAX_MEMBERS {
      return Err(too_large());
    }
    if ids.iter().any(|id| !canonical_uuid(id)) {
      return Err(invalid());
    }
    let mut members = BTreeMap::new();
    let mut rows = Vec::new();
    let mut engine_bytes = 0;
    let mut row_count = 0;
    let mut metadata_bytes = 0;
    for id in &ids {
      let prefix = if kind == "session" { String::new() } else { format!("sessions/{id}/") };
      let meta: SessionMetadata = entries.json(&mut zip, &format!("{prefix}management.json"))?;
      let desc = &meta.session;
      if &desc.id != id
        || desc.created_at > i64::MAX as u64
        || desc.updated_at > i64::MAX as u64
        || desc.revision >= i64::MAX as u64
        || [&desc.parent_id, &desc.created_by, &meta.folder]
          .into_iter()
          .flatten()
          .any(|id| !canonical_uuid(id))
        || (format < 17 && desc.parent_id.is_some())
        || (meta.folder.is_none() && !meta.folder_path.is_empty())
      {
        return Err(invalid());
      }
      let item = engine(&mut zip, &mut entries, &prefix, &mut engine_bytes, &mut row_count)?;
      rows.push((id.clone(), item));
      let files = member_files(&mut zip, &mut entries, &prefix, app, id, &mut metadata_bytes)?;
      let env_redacted = desc.shell_override.as_ref().is_some_and(|shell| !shell.env.is_empty());
      members.insert(
        id.clone(),
        Member {
          descriptor: meta.session,
          folder: meta.folder,
          pinned: meta.pinned,
          files: files.files,
          links: files.links,
          owned: files.owned,
          unfinished: files.unfinished,
          env_redacted,
        },
      );
    }
    if !entries.0.is_empty() {
      return Err(invalid());
    }
    if let Some(tree) = group {
      for node in tree.members {
        let desc = &members[&node.id].descriptor;
        if node.parent_id != desc.parent_id || node.created_by != desc.created_by {
          return Err(invalid());
        }
      }
      for id in ids.iter().filter(|id| **id != root.id) {
        reaches(id, &root.id, |node| {
          members.get(node).and_then(|member| member.descriptor.parent_id.as_deref())
        })?;
      }
    }
    if kind == "folder" {
      let by_id: BTreeMap<_, _> =
        folders.iter().map(|folder| (folder.id.as_str(), folder)).collect();
      if !by_id.contains_key(root.id.as_str())
        || by_id.len() != folders.len()
        || folders.iter().any(|folder| {
          !canonical_uuid(&folder.id)
            || folder.created_at > i64::MAX as u64
            || ids.contains(&folder.id)
            || folder.parent.as_ref().is_some_and(|p| !canonical_uuid(p))
        })
      {
        return Err(invalid());
      }
      for folder in folders.iter().filter(|folder| folder.id != root.id) {
        reaches(&folder.id, &root.id, |node| by_id.get(node).and_then(|f| f.parent.as_deref()))?;
      }
      if by_id[&*root.id].parent.as_deref().is_some_and(|parent| by_id.contains_key(parent)) {
        return Err(invalid());
      }
      for node in folder_members.unwrap_or_default() {
        let member = &members[&node.id];
        if member.folder.as_deref() != Some(&node.folder)
          || member.pinned != node.pinned
          || !by_id.contains_key(node.folder.as_str())
        {
          return Err(invalid());
        }
      }
    }
    // Folder placement and session ancestry are independent; detect internal structural cycles.
    for id in members.keys() {
      let mut seen = BTreeSet::new();
      let mut node = Some(id.as_str());
      while let Some(next) = node {
        if !seen.insert(next) {
          return Err(invalid());
        }
        node = members.get(next).and_then(|member| member.descriptor.parent_id.as_deref());
      }
    }
    Ok(Self { kind, root, folders, members, rows, digest, size, zip })
  }
  pub(super) fn validate_engine(&self) -> Result<Warnings, Error> {
    // A private in-memory rehearsal gives preview exactly the same typed row/ref checks as
    // publication. Keep the raw byte rows for the eventual insert into the real worker.
    let memory = Storage::open_in_memory(StorageOptions { cache_capacity_bytes: 8 << 20 })
      .map_err(Error::internal)?;
    let summaries = Session::restore_rows(&memory, self.rows.clone(), None).map_err(|error| {
      eprintln!("archive restore row validation: {error}");
      invalid()
    })?;
    let mut warnings = Warnings::new();
    for (id, summary) in summaries {
      self.members[&id].check_files(summary, &mut warnings)?;
    }
    Ok(warnings)
  }
  pub(super) fn recheck_file(&self, app: &App, id: &str) -> Result<(), Error> {
    let mut current = open(app, id)?;
    if checksum(&mut current, MAX_ARCHIVE)? != (self.digest.clone(), self.size) {
      return Err(invalid());
    }
    Ok(())
  }
  pub(super) fn materialize(&mut self, app: &App, stage: &Path) -> Result<(), Error> {
    for (id, member) in &self.members {
      for (sub, owner) in
        [("blobs", stage.join("blobs").join(id)), ("shell", stage.join("shell").join(id))]
      {
        super::files::make_private(&owner)?;
        if sub == "shell" {
          super::files::make_private(&owner.join(".restore-workdir/wish-core").join(id))?;
        }
        for entry in member.files.iter().filter(|entry| entry.name.starts_with(&format!("{sub}/")))
        {
          let destination =
            stage.join(sub).join(id).join(entry.name.split_once('/').ok_or_else(invalid)?.1);
          super::files::make_private(destination.parent().ok_or_else(invalid)?)?;
          let mut file = super::files::new_file(&destination)?;
          match &entry.data {
            FileData::Verified(index) => {
              let size = self.zip.by_index_data(*index).map_err(|_| invalid())?.size();
              stream(&mut self.zip, (*index, size), &mut file, || {
                app.lifecycle.stop.is_cancelled()
              })?;
            }
            FileData::Rewritten(bytes) => file.write_all(bytes).map_err(file_error)?,
          }
          file.sync_all().map_err(file_error)?;
        }
      }
    }
    Ok(())
  }
}
impl Member {
  fn check_files(&self, summary: RestoreSession, warnings: &mut Warnings) -> Result<(), Error> {
    if summary.required_blobs.iter().any(|id| !self.owned.contains(id)) {
      return Err(invalid());
    }
    // A retained Library entry or sidecar is authoritative. Old historical attachment
    // metadata alone may refer to an intentionally pruned file, and is kept unchanged.
    warn(warnings, "archive.external_links_inactive", self.links.len() as u64);
    warn(warnings, "archive.shell_env_redacted", u64::from(self.env_redacted));
    warn(warnings, "archive.workdir_not_reused", 1);
    warn(warnings, "archive.pending_inputs_inactive", summary.queued);
    warn(
      warnings,
      "archive.unfinished_work_inactive",
      u64::from(summary.unfinished || self.unfinished),
    );
    Ok(())
  }
}
fn reaches<'a>(
  mut id: &'a str,
  root: &str,
  parent: impl Fn(&str) -> Option<&'a str>,
) -> Result<(), Error> {
  for _ in 0..=MAX_MEMBERS {
    if id == root {
      return Ok(());
    }
    id = parent(id).ok_or_else(invalid)?;
  }
  Err(invalid())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectRow<'a> {
  name: String,
  kind: String,
  #[serde(borrow)]
  value: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRow {
  id: i64,
  name: String,
  kind: String,
  length: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemRow<'a> {
  list: String,
  position: u64,
  #[serde(borrow)]
  value: &'a RawValue,
  #[serde(default)]
  released: bool,
}
fn engine(
  zip: &mut ZipArchive<File>,
  entries: &mut Entries,
  prefix: &str,
  bytes: &mut u64,
  rows: &mut usize,
) -> Result<ArchiveRows, Error> {
  let mut result = ArchiveRows::default();
  let mut physical = BTreeSet::new();
  for (index, name) in ["objects", "lists", "items"].into_iter().enumerate() {
    let entry = entries.take(&format!("{prefix}storage/{name}.jsonl"))?;
    *bytes = bytes.checked_add(entry.1).filter(|n| *n <= MAX_ENGINE).ok_or_else(too_large)?;
    lines(zip, entry, |line| {
      *rows += 1;
      if *rows > MAX_ROWS {
        return Err(too_large());
      }
      match index {
        0 => {
          let row: ObjectRow<'_> = serde_json::from_slice(line).map_err(|_| invalid())?;
          result.objects.push((row.name, row.kind, row.value.get().as_bytes().to_vec()));
        }
        1 => {
          let row: ListRow = serde_json::from_slice(line).map_err(|_| invalid())?;
          if row.length > MAX_ROWS as u64 {
            return Err(too_large());
          }
          if row.id <= 0
            || !physical.insert(row.id)
            || result
              .lists
              .insert(row.name, ArchiveList { kind: row.kind, length: row.length, items: vec![] })
              .is_some()
          {
            return Err(invalid());
          }
        }
        _ => {
          let row: ItemRow<'_> = serde_json::from_slice(line).map_err(|_| invalid())?;
          let list = result.lists.get_mut(&row.list).ok_or_else(invalid)?;
          if row.position >= list.length
            || row.position != list.items.len() as u64
            || (row.released && row.value.get() != "null")
          {
            return Err(invalid());
          }
          list.items.push(if row.released {
            Vec::new()
          } else {
            row.value.get().as_bytes().to_vec()
          });
        }
      }
      Ok(())
    })?;
  }
  Ok(result)
}
fn lines(
  zip: &mut ZipArchive<File>,
  (index, size): (usize, u64),
  mut visit: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
  let mut reader = BufReader::new(zip.by_index(index).map_err(|_| invalid())?.take(size + 1));
  let mut line = Vec::new();
  let mut read = 0;
  loop {
    line.clear();
    let n =
      reader.by_ref().take(MAX_LINE + 1).read_until(b'\n', &mut line).map_err(|_| invalid())?;
    if n == 0 {
      break;
    }
    if n as u64 > MAX_LINE {
      return Err(too_large());
    }
    if line.pop() != Some(b'\n') {
      return Err(invalid());
    }
    read += n as u64;
    visit(&line)?;
  }
  if read != size {
    return Err(invalid());
  }
  Ok(())
}

struct Files {
  files: Vec<OwnedFile>,
  links: BTreeSet<String>,
  owned: BTreeSet<String>,
  unfinished: bool,
}
fn member_files(
  zip: &mut ZipArchive<File>,
  entries: &mut Entries,
  prefix: &str,
  app: &App,
  id: &str,
  metadata_bytes: &mut u64,
) -> Result<Files, Error> {
  let mut result =
    Files { files: vec![], links: BTreeSet::new(), owned: BTreeSet::new(), unfinished: false };
  let mut sidecars = BTreeMap::new();
  let mut library = None;
  let mut aliases = None;
  let mut inactive = Vec::new();
  let mut websites = BTreeSet::new();
  let mut owned_sizes = BTreeMap::new();
  let keys: Vec<_> = entries
    .0
    .range(prefix.to_owned()..)
    .take_while(|(name, _)| name.starts_with(prefix))
    .map(|(name, _)| name.clone())
    .collect();
  for name in keys {
    let short = &name[prefix.len()..];
    let entry = entries.take(&name)?;
    match short {
      "transcript.md" => stream(zip, entry, &mut io::sink(), || app.lifecycle.stop.is_cancelled())?,
      "blobs/.library.json" => {
        library = Some(read_meta::<Value>(zip, entry, metadata_bytes, MAX_METADATA)?)
      }
      "blobs/.env-aliases.json" => {
        aliases = Some(read_meta::<Value>(zip, entry, metadata_bytes, 4 << 20)?)
      }
      "blobs/.restore-owner" | "shell/.restore-owner" => {
        stream(zip, entry, &mut io::sink(), || false)?
      }
      "blobs/.archive-inactive.json" => {
        let previous: Vec<Value> = read_meta(zip, entry, metadata_bytes, MAX_METADATA)?;
        for value in previous {
          let kind = value["kind"].as_str().ok_or_else(invalid)?;
          let link = value["id"].as_str().ok_or_else(invalid)?;
          if !matches!(kind, "file" | "folder" | "website") || link.len() > 128 {
            return Err(invalid());
          }
          result.links.insert(format!("{kind}:{link}"));
          inactive.push(value);
        }
      }
      _ if short.starts_with("blobs/") => {
        let filename = &short[6..];
        if blobs::is_blob_id(filename) {
          let mut sum = BlobHash::default();
          stream(zip, entry, &mut sum, || app.lifecycle.stop.is_cancelled())?;
          if hex::encode(sum.digest.finalize()) != filename {
            return Err(invalid());
          }
          if sum.prefix.starts_with(blobs::WEBSITE_PREFIX.as_bytes()) {
            websites.insert(filename.to_owned());
          }
          result.owned.insert(filename.to_owned());
          owned_sizes.insert(filename.to_owned(), entry.1);
          result.files.push(OwnedFile { name: short.into(), data: FileData::Verified(entry.0) });
        } else if let Some(id) = filename.strip_suffix(".json").filter(|id| blobs::is_blob_id(id)) {
          let sidecar: Blob = read_meta(zip, entry, metadata_bytes, 64 << 10)?;
          if sidecar.id != id {
            return Err(invalid());
          }
          sidecars.insert(id.to_owned(), sidecar);
        } else if filename.starts_with(".media-jobs/") {
          let job: Value = read_meta(zip, entry, metadata_bytes, 2 << 20)?;
          let job_id = filename
            .strip_prefix(".media-jobs/")
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| blobs::is_blob_id(id) && job["id"].as_str() == Some(id))
            .ok_or_else(invalid)?;
          let phase = job["phase"].as_str().ok_or_else(invalid)?;
          result.unfinished |= matches!(phase, "running" | "submitting" | "downloading");
          // An archived registry is audit data and must never be installed as a live transport.
          result.files.push(OwnedFile {
            name: format!("blobs/.archive-captures/media/{job_id}.json"),
            data: FileData::Verified(entry.0),
          });
        } else if filename.starts_with(".archive-captures/") {
          stream(zip, entry, &mut io::sink(), || app.lifecycle.stop.is_cancelled())?;
          result.files.push(OwnedFile { name: short.into(), data: FileData::Verified(entry.0) });
        } else if filename == ".catalog.sqlite" || filename.starts_with(".catalog.sqlite-") {
          stream(zip, entry, &mut io::sink(), || app.lifecycle.stop.is_cancelled())?;
        } else {
          return Err(invalid());
        }
      }
      _ if short.starts_with("shell/") => {
        let name = &short[6..];
        // Task registries/edits and other auxiliary captures are preserved outside the names
        // that TaskManager interprets. No old task ID/path will be admitted as a live task.
        let task_capture = name
          .split_once('/')
          .is_some_and(|(directory, _)| crate::task::is_execution_id(directory));
        let registry = name.ends_with("/task.json") && !name.starts_with(".archive-captures/");
        if registry {
          let task: Value = read_meta(zip, entry, metadata_bytes, 2 << 20)?;
          result.unfinished |= task["process"]["status"] == "running";
        } else if name.starts_with(".restore-workdir/") {
          return Err(invalid());
        } else {
          stream(zip, entry, &mut io::sink(), || app.lifecycle.stop.is_cancelled())?;
        }
        let path = if task_capture || registry {
          format!("shell/.archive-captures/{name}")
        } else {
          short.to_owned()
        };
        result.files.push(OwnedFile { name: path, data: FileData::Verified(entry.0) });
      }
      _ => return Err(invalid()),
    }
  }
  for (blob_id, mut blob) in sidecars {
    if blob.linked {
      if result.owned.contains(&blob_id) {
        return Err(invalid());
      }
      result.links.insert(format!("file:{blob_id}"));
      inactive.push(json!({"kind":"file","id":blob_id,"path":blob.path}));
    } else {
      if owned_sizes.get(&blob_id) != Some(&(blob.byte_count as u64)) {
        return Err(invalid());
      }
      if websites.contains(&blob_id) {
        continue;
      }
      blob.path = app.data_dir.blobs(id).join(&blob_id).to_str().ok_or_else(invalid)?.to_owned();
      result.files.push(rewritten(format!("blobs/{blob_id}.json"), &blob)?);
    }
  }
  for website in websites {
    result.links.insert(format!("website:{website}"));
    inactive.push(json!({"kind":"website","id":website}));
    if let Some(file) =
      result.files.iter_mut().find(|entry| entry.name == format!("blobs/{website}"))
    {
      file.name = format!("blobs/.archive-captures/websites/{website}");
    }
    result.owned.remove(&website);
  }
  if let Some(mut library) = library {
    if library["version"] != 1 {
      return Err(version());
    }
    let fields = library["entries"].as_object().ok_or_else(invalid)?;
    for blob in fields.keys() {
      if !blobs::is_blob_id(blob)
        || !(result.owned.contains(blob)
          || result.links.contains(&format!("file:{blob}"))
          || result.links.contains(&format!("website:{blob}")))
      {
        return Err(invalid());
      }
    }
    if let Some(folders) = library["folders"].as_object_mut() {
      for (folder_id, folder) in folders {
        if let Some(path) = folder["linked_path"].as_str() {
          result.links.insert(format!("folder:{folder_id}"));
          inactive.push(json!({"kind":"folder","id":folder_id,"path":path}));
          let obj = folder.as_object_mut().ok_or_else(invalid)?;
          obj.remove("linked_path");
          obj.remove("aliases");
        } else if folder["aliases"].as_object().is_some_and(|aliases| !aliases.is_empty()) {
          return Err(invalid());
        }
      }
    }
    crate::storage::blobs::library::validate_archive(&library).map_err(|_| invalid())?;
    result.files.push(rewritten("blobs/.library.json".into(), &library)?);
  }
  if !inactive.is_empty() {
    result.files.push(rewritten("blobs/.archive-inactive.json".into(), &inactive)?);
  }
  if let Some(mut aliases) = aliases {
    crate::application::env_aliases::validate_archive(&aliases, id)?;
    // The restored runtime is intentionally not the archived environment. No queued notice.
    aliases["announced"] = json!(true);
    result.files.push(rewritten("blobs/.env-aliases.json".into(), &aliases)?);
  } else {
    result.files.push(rewritten(
      "blobs/.env-aliases.json".into(),
      &json!({"version":1,"blobs":[],"sessions":[id],"announced":true}),
    )?);
  }
  let mut names = BTreeSet::new();
  if result.files.iter().any(|f| !names.insert(f.name.clone())) {
    return Err(invalid());
  }
  Ok(result)
}
fn read_meta<T: DeserializeOwned>(
  zip: &mut ZipArchive<File>,
  entry: (usize, u64),
  budget: &mut u64,
  limit: u64,
) -> Result<T, Error> {
  *budget =
    budget.checked_add(entry.1).filter(|n| *n <= MAX_REWRITTEN_METADATA).ok_or_else(too_large)?;
  parse(zip, entry, limit)
}
fn rewritten(name: String, value: &impl Serialize) -> Result<OwnedFile, Error> {
  let bytes = serde_json::to_vec(value).map_err(Error::internal)?;
  if bytes.len() as u64 > MAX_METADATA {
    return Err(too_large());
  }
  Ok(OwnedFile { name, data: FileData::Rewritten(bytes) })
}
#[derive(Default)]
struct BlobHash {
  digest: Sha256,
  prefix: Vec<u8>,
}
impl Write for BlobHash {
  fn write(&mut self, data: &[u8]) -> io::Result<usize> {
    let prefix = 256usize.saturating_sub(self.prefix.len()).min(data.len());
    self.prefix.extend_from_slice(&data[..prefix]);
    self.digest.update(data);
    Ok(data.len())
  }
  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

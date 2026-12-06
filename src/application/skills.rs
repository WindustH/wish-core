//! Skills: instructions, and the scripts or reference files beside them, for particular kinds of
//! tasks. A skill is a directory holding a `SKILL.md` whose YAML front matter names it and says what
//! it is for, the format other agents read too. The model is told of none: it finds them with
//! `wish skill` in its shell (`cli`), through the bridge, so adding or removing one never changes
//! what the model is sent.
//!
//! Skills are found, in order, in the session's `.agents/skills`, in Wish's own directory and in the
//! configured ones, each searched a few levels deep so they can sit in folders by kind. A name is
//! the first directory's that has it; when that directory has it twice, in different folders,
//! neither is used, since which one was meant can't be told. One switched off is left out wherever
//! it is. A root and its descendants must be real directories; linked or special instruction
//! files are not skills. Counting limits fail closed instead of changing precedence.

mod directory;

use crate::application::config::SkillsConfig;
use directory::{Directory, EntryKind, Identity};
use serde::Serialize;
use std::{
  collections::{HashMap, HashSet},
  ffi::OsStr,
  io::{self, Read},
  path::{Path, PathBuf},
};

const SKILL_FILE: &str = "SKILL.md";
/// How many folders under a root a skill may sit.
const DEPTH: usize = 4;
/// The most of a skill's other files `show` names.
const FILE_LIMIT: usize = 60;
/// How much of a loaded `SKILL.md` contributes to search ranking.
const SEARCH_BYTES: usize = 64 * 1024;
const DOCUMENT_BYTES: usize = 256 * 1024;
const DESCRIPTION_BYTES: usize = 1024;
const NAME_BYTES: usize = 256;
const ROOT_LIMIT: usize = 32;
const ENTRY_LIMIT: usize = 8192;
const DOCUMENT_LIMIT: usize = 128;
const CATALOG_BYTES: usize = 8 * 1024 * 1024;
const PROBLEM_LIMIT: usize = 64;
pub const QUERY_BYTES: usize = 256;

/// A place skills are found: where it comes from, as settings show it, and the directory.
#[derive(Clone, Debug)]
pub struct Root {
  /// `project`, `wish`, or a configured directory as written.
  pub source: String,
  pub dir: PathBuf,
  project: Option<PathBuf>,
}
impl Root {
  fn open(&self) -> io::Result<Directory> {
    match &self.project {
      Some(cwd) => Directory::open(cwd)?.child(OsStr::new(".agents"))?.child(OsStr::new("skills")),
      None => Directory::open(&self.dir),
    }
  }
  pub fn exists(&self) -> bool {
    self.open().is_ok()
  }
}

/// The places to look, first first: the project's, Wish's own, then the configured ones.
pub fn roots(
  project: Option<&Path>,
  own: &Path,
  config: &SkillsConfig,
) -> Result<Vec<Root>, &'static str> {
  let project = project.map(|cwd| Root {
    source: "project".into(),
    dir: cwd.join(".agents/skills"),
    project: Some(cwd.to_owned()),
  });
  let own = Root { source: "wish".into(), dir: own.to_owned(), project: None };
  let configured = config.dirs.iter().filter(|dir| !dir.trim().is_empty()).map(|dir| Root {
    source: dir.clone(),
    dir: expand_home(dir.trim()),
    project: None,
  });
  let roots: Vec<_> =
    project.into_iter().chain([own]).chain(configured).take(ROOT_LIMIT + 1).collect();
  if roots.len() > ROOT_LIMIT {
    return Err("too many skill roots");
  }
  Ok(roots)
}

/// A path with a leading `~` read as the home directory.
fn expand_home(path: &str) -> PathBuf {
  let home =
    || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
  match path.strip_prefix('~') {
    Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => match home() {
      Some(home) => home.join(rest.trim_start_matches(['/', '\\'])),
      None => PathBuf::from(path),
    },
    _ => PathBuf::from(path),
  }
}

pub struct Skill {
  pub name: String,
  pub description: String,
  /// The folders it sits in under its root, if any: `configuration` for `configuration/nvim`.
  pub category: Option<String>,
  /// Its directory under its root: `configuration/nvim`.
  pub path: String,
  /// The directory holding its `SKILL.md`.
  pub dir: PathBuf,
  pub source: String,
  root: usize,
  identity: Identity,
  text: String,
}

/// What a look through the roots found: every skill, first first, and what could not be read.
#[derive(Default)]
pub struct Found {
  pub skills: Vec<Skill>,
  pub problems: Vec<(PathBuf, String)>,
}
impl Found {
  /// How each skill stands among those of its name, in the order of `skills`.
  pub fn standings(&self) -> Vec<Standing> {
    // The directory that first has a name, and how many skills of the name it has.
    let mut owners: HashMap<&str, (&str, usize)> = HashMap::new();
    for skill in &self.skills {
      let owner = owners.entry(&skill.name).or_insert((&skill.source, 0));
      if owner.0 == skill.source {
        owner.1 += 1;
      }
    }
    self
      .skills
      .iter()
      .map(|skill| match owners[skill.name.as_str()] {
        (source, _) if source != skill.source => Standing::Shadowed,
        (_, 1) => Standing::Used,
        _ => Standing::Conflict,
      })
      .collect()
  }

  /// The skills a session sees: each name's, without those switched off.
  pub fn usable(&self, config: &SkillsConfig) -> Vec<&Skill> {
    let disabled: HashSet<_> = config.disabled.iter().map(String::as_str).collect();
    self
      .skills
      .iter()
      .zip(self.standings())
      .filter(|(skill, standing)| {
        *standing == Standing::Used && !disabled.contains(skill.name.as_str())
      })
      .map(|(skill, _)| skill)
      .collect()
  }
}

/// How a skill stands among those of its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
  /// Sessions see it by its name.
  Used,
  /// An earlier directory has a skill of its name.
  Shadowed,
  /// Its directory has another skill of its name, so neither is used.
  Conflict,
}

/// Discover the complete bounded catalog. If it cannot fit, don't silently use a partial
/// catalog: that could bypass same-root conflicts or let a lower-priority name win.
pub fn discover(roots: &[Root]) -> Result<Found, &'static str> {
  let mut scan = Scan::default();
  for (index, root) in roots.iter().enumerate() {
    match root.open() {
      Ok(handle) => scan.walk(index, root, &root.dir, &handle, 0)?,
      Err(error) if error.kind() == io::ErrorKind::NotFound => {}
      Err(error) => scan.problem(root.dir.clone(), error),
    }
  }
  Ok(scan.found)
}

#[derive(Default)]
struct Scan {
  found: Found,
  seen: HashSet<Identity>,
  entries: Budget,
  documents: usize,
  bytes: usize,
}
impl Scan {
  fn problem(&mut self, path: PathBuf, error: impl std::fmt::Display) {
    if self.found.problems.len() < PROBLEM_LIMIT {
      self.found.problems.push((path, error.to_string()));
    }
  }
  fn walk(
    &mut self,
    index: usize,
    root: &Root,
    dir: &Path,
    handle: &Directory,
    depth: usize,
  ) -> Result<(), &'static str> {
    let identity = match handle.identity() {
      Ok(identity) => identity,
      Err(error) => {
        self.problem(dir.to_owned(), error);
        return Ok(());
      }
    };
    if !self.seen.insert(identity) {
      return Ok(());
    }
    match handle.file(OsStr::new(SKILL_FILE)) {
      Ok(file) => {
        self.documents += 1;
        if self.documents > DOCUMENT_LIMIT {
          return Err("too many skill documents");
        }
        let document = read_document(file, &mut self.bytes);
        if self.bytes > CATALOG_BYTES {
          return Err("skill documents exceed the 8 MiB discovery budget");
        }
        match document.and_then(|text| read_skill(index, root, dir, text, identity)) {
          Ok(skill) => self.found.skills.push(skill),
          Err(error) => self.problem(dir.join(SKILL_FILE), error),
        }
        return Ok(());
      }
      Err(error) if error.kind() == io::ErrorKind::NotFound => {}
      Err(error) => {
        self.problem(dir.join(SKILL_FILE), error);
        return Ok(());
      }
    }
    if depth == DEPTH {
      return Ok(());
    }
    let children = match self.entries.visible(handle, |kind| kind == EntryKind::Directory) {
      Ok(children) => children,
      Err(ScanError::Limit) => return Err("too many directory entries while discovering skills"),
      Err(ScanError::Io(error)) => {
        self.problem(dir.to_owned(), error);
        return Ok(());
      }
    };
    for (name, _) in children {
      // The type observed while enumerating is just a filter. Opening enforces it again.
      if let Ok(child) = handle.child(OsStr::new(&name)) {
        self.walk(index, root, &dir.join(name), &child, depth + 1)?;
      }
    }
    Ok(())
  }
}

#[derive(Default)]
struct Budget(usize);
enum ScanError {
  Limit,
  Io(io::Error),
}
impl Budget {
  fn visible(
    &mut self,
    dir: &Directory,
    include: impl Fn(EntryKind) -> bool,
  ) -> Result<Vec<(String, EntryKind)>, ScanError> {
    let mut children = Vec::new();
    for item in dir.entries().map_err(ScanError::Io)? {
      self.0 += 1;
      if self.0 > ENTRY_LIMIT {
        return Err(ScanError::Limit);
      }
      let (name, mut kind) = item.map_err(ScanError::Io)?;
      let Ok(name) = name.into_string() else { continue };
      if name.starts_with('.') {
        continue;
      }
      if kind == EntryKind::Unknown {
        let Ok(actual) = dir.kind(OsStr::new(&name)) else { continue };
        kind = actual;
      }
      if include(kind) {
        children.push((name, kind));
      }
    }
    children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
  }
}

fn read_document(file: std::fs::File, total: &mut usize) -> io::Result<String> {
  let mut bytes = Vec::new();
  let too_large = || io::Error::other("skill instructions exceed 256 KiB");
  if file.metadata()?.len() > DOCUMENT_BYTES as u64 {
    return Err(too_large());
  }
  let read = file.take((DOCUMENT_BYTES + 1) as u64).read_to_end(&mut bytes);
  *total += bytes.len();
  read?;
  if bytes.len() > DOCUMENT_BYTES {
    return Err(too_large());
  }
  String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_skill(
  index: usize,
  root: &Root,
  dir: &Path,
  text: String,
  identity: Identity,
) -> io::Result<Skill> {
  let (fields, body) = front_matter(&text);
  let field = |key: &str| {
    fields
      .iter()
      .find(|(name, _)| name == key)
      .map(|(_, value)| value.trim().to_owned())
      .filter(|value| !value.is_empty())
  };
  let folder =
    || dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
  // A skill without a description is known by the first line of what it says.
  let mut description = field("description").unwrap_or_else(|| {
    body
      .lines()
      .map(|line| line.trim().trim_start_matches('#').trim())
      .find(|line| !line.is_empty())
      .unwrap_or_default()
      .to_owned()
  });
  description.truncate(description.floor_char_boundary(DESCRIPTION_BYTES));
  let name = field("name").unwrap_or_else(folder);
  if name.len() > NAME_BYTES {
    return Err(io::Error::other("skill name exceeds 256 bytes"));
  }
  let relative = |path: &Path| {
    path.strip_prefix(&root.dir).ok().map(|path| path.to_string_lossy().replace('\\', "/"))
  };
  let category = dir.parent().and_then(relative).filter(|path| !path.is_empty());
  Ok(Skill {
    name,
    description,
    category,
    path: relative(dir).unwrap_or_default(),
    dir: dir.to_owned(),
    source: root.source.clone(),
    root: index,
    identity,
    text,
  })
}

/// The top-level fields of a `SKILL.md`'s YAML front matter, and what follows it. Only what skills
/// use is read: `key: value` lines, quoted or not, continued on indented lines, and `|` or `>`
/// blocks. A file without front matter is all body.
fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
  let text = text.strip_prefix('\u{feff}').unwrap_or(text);
  let Some(rest) = text.strip_prefix("---").filter(|rest| rest.starts_with(['\n', '\r'])) else {
    return (Vec::new(), text);
  };
  let rest = rest.trim_start_matches(['\r', '\n']);
  let (header, body) = match rest.find("\n---") {
    Some(end) => {
      let after = &rest[end + 4..];
      (&rest[..end], after.split_once('\n').map_or("", |(_, body)| body))
    }
    None => return (Vec::new(), text),
  };
  let mut fields: Vec<(String, String)> = Vec::new();
  // How the value being read goes on: folded into one line, kept as lines, or a plain scalar.
  let mut block: Option<char> = None;
  for line in header.lines() {
    let indented = line.starts_with([' ', '\t']);
    if !indented && let Some((key, value)) = line.split_once(':') {
      if key.is_empty() || key.contains(char::is_whitespace) || key.starts_with('#') {
        continue;
      }
      let value = value.trim();
      block = match value.chars().next() {
        Some(mark @ ('|' | '>')) => Some(mark),
        _ => None,
      };
      let value = if block.is_some() { String::new() } else { unquote(value) };
      fields.push((key.trim().to_owned(), value));
      continue;
    }
    let Some((_, value)) = fields.last_mut() else { continue };
    let line = line.trim();
    if line.is_empty() {
      if block == Some('|') {
        value.push('\n');
      }
      continue;
    }
    if !value.is_empty() {
      value.push(if block == Some('|') { '\n' } else { ' ' });
    }
    value.push_str(line);
  }
  (fields, body)
}

fn unquote(value: &str) -> String {
  for quote in ['"', '\''] {
    if let Some(inner) = value.strip_prefix(quote).and_then(|value| value.strip_suffix(quote)) {
      return if quote == '"' { inner.replace("\\\"", "\"") } else { inner.replace("''", "'") };
    }
  }
  value.to_owned()
}

/// The skills that fit a query, best first: its words weighed where they are found - the name
/// most, then the folder and description, then the instructions. Words of Chinese, Japanese or
/// Korean, written without spaces, are matched two characters at a time.
pub fn find<'a>(skills: &[&'a Skill], query: &str) -> Vec<&'a Skill> {
  let words: Vec<_> = query
    .to_lowercase()
    .split(|c: char| c.is_whitespace() || ",;:/|".contains(c))
    .filter(|word| !word.is_empty())
    .map(|word| (word.to_owned(), pieces(word).collect::<Vec<_>>()))
    .collect();
  let mut scored: Vec<(u32, &Skill)> = skills
    .iter()
    .map(|skill| {
      let name = skill.name.to_lowercase();
      let fields = [
        (name.clone(), 6),
        (skill.category.as_deref().unwrap_or_default().to_lowercase(), 3),
        (skill.description.to_lowercase(), 3),
        (skill.text[..skill.text.floor_char_boundary(SEARCH_BYTES)].to_lowercase(), 1),
      ];
      let mut score = 0;
      for (word, pieces) in &words {
        if *word == name {
          score += 10;
        }
        for (text, weight) in &fields {
          score += if text.contains(word.as_str()) {
            weight * 2
          } else {
            pieces.iter().filter(|piece| text.contains(piece.as_str())).count() as u32 * weight / 2
          };
        }
      }
      (score, *skill)
    })
    .filter(|(score, _)| *score > 0)
    .collect();
  scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
  scored.into_iter().map(|(_, skill)| skill).collect()
}

/// A word of CJK script in two-character pieces; none for other words.
fn pieces(word: &str) -> impl Iterator<Item = String> + '_ {
  let chars: Vec<char> = word.chars().collect();
  let cjk = chars.iter().any(
    |c| matches!(*c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF),
  );
  let count = if cjk && chars.len() > 2 { chars.len() - 1 } else { 0 };
  (0..count).map(move |start| chars[start..start + 2].iter().collect())
}

/// A skill as `show` gives it: its instructions, and the files beside them.
#[derive(Serialize)]
pub struct Shown {
  pub name: String,
  pub description: String,
  pub dir: PathBuf,
  pub body: String,
  /// Its other files, relative to its directory, the first [`FILE_LIMIT`] of them by path.
  pub files: Vec<String>,
  pub more_files: usize,
}

pub fn show(roots: &[Root], skill: &Skill) -> io::Result<Shown> {
  let root = &roots[skill.root];
  let mut handle = root.open()?;
  for part in skill.dir.strip_prefix(&root.dir).expect("skill below its root").components() {
    handle = handle.child(part.as_os_str())?;
  }
  if handle.identity()? != skill.identity {
    return Err(io::Error::other("skill directory changed during discovery"));
  }
  let body = front_matter(&skill.text).1.trim().to_owned();
  let mut files = Vec::new();
  list_files(&handle, "", 0, &mut Budget::default(), &mut files)?;
  files.sort();
  let more_files = files.len().saturating_sub(FILE_LIMIT);
  files.truncate(FILE_LIMIT);
  Ok(Shown {
    name: skill.name.clone(),
    description: skill.description.clone(),
    dir: skill.dir.clone(),
    body,
    files,
    more_files,
  })
}

fn list_files(
  dir: &Directory,
  prefix: &str,
  depth: usize,
  budget: &mut Budget,
  files: &mut Vec<String>,
) -> io::Result<()> {
  let children = budget.visible(dir, |kind| matches!(kind, EntryKind::Directory | EntryKind::File));
  let children = match children {
    Ok(children) => children,
    Err(ScanError::Limit) => {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "too many directory entries while listing skill files",
      ));
    }
    // Preserve the prior behavior for a directory which cannot be listed.
    Err(ScanError::Io(_)) => return Ok(()),
  };
  for (name, kind) in children {
    if depth == 0 && name == SKILL_FILE {
      continue;
    }
    let path = format!("{prefix}{name}");
    if kind == EntryKind::Directory {
      if depth < DEPTH
        && let Ok(child) = dir.child(OsStr::new(&name))
      {
        list_files(&child, &format!("{path}/"), depth + 1, budget, files)?;
      }
    } else {
      files.push(path);
    }
  }
  Ok(())
}

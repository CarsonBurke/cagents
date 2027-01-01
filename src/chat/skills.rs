//! A draft skill catalogue for the composer before a conversation starts. The
//! running provider remains authoritative for plugin, remote, and dynamically
//! supplied skills.
use super::{Launch, Skill};
use crate::agent::Provider;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use yaml_rust::YamlLoader;
use yaml_rust::scanner::{Scanner, TokenType};

const MAX_ENTRIES: usize = 8192;
const MAX_DEPTH: usize = 12;
const MAX_DOCUMENT_BYTES: u64 = 64 * 1024;
const MAX_MANIFEST_DEPTH: usize = 8;
const MUSE_SKILLS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const MUSE_SKILLS_STDOUT_LIMIT: usize = 1024 * 1024;
const MUSE_SKILLS_STDERR_LIMIT: usize = 64 * 1024;

pub fn discover(launch: &Launch) -> Vec<Skill> {
    if launch.provider == Provider::Muse
        && let Some(skills) = discover_muse_cli(launch)
    {
        return skills;
    }
    let Some(root) = launch.provider.authored_content_root(&launch.recipe) else {
        return Vec::new();
    };
    let Some(home) = launch.recipe.environment.get("HOME") else {
        return Vec::new();
    };
    discover_at(launch, Path::new(home), &root)
}

fn discover_at(launch: &Launch, home: &Path, root: &Path) -> Vec<Skill> {
    if launch.provider == Provider::Claude
        && launch
            .recipe
            .arguments
            .iter()
            .any(|arg| arg == "--disable-slash-commands" || arg == "--bare")
    {
        return Vec::new();
    }
    if launch.provider == Provider::Omp
        && launch
            .recipe
            .arguments
            .iter()
            .any(|arg| arg == "--no-skills")
    {
        return Vec::new();
    }
    let cwd = &launch.recipe.working_directory;
    let root = cwd.join(root);
    let mut roots = Vec::new();
    let mut commands = Vec::new();
    let mut antigravity_manifests: Vec<(PathBuf, PathBuf)> = Vec::new();
    if launch.provider == Provider::Claude {
        // Claude gives personal skills precedence over project skills.
        roots.push((root.join("skills"), false));
        commands.push(root.join("commands"));
    }
    let mut project_root = cwd.as_path();
    for directory in cwd.ancestors() {
        project_root = directory;
        match launch.provider {
            Provider::Codex => roots.push((directory.join(".agents/skills"), true)),
            Provider::Claude => {
                // The selected account replaces the personal .claude directory.
                if directory != home {
                    roots.push((directory.join(".claude/skills"), false));
                    commands.push(directory.join(".claude/commands"));
                }
            }
            Provider::Omp => {
                roots.push((directory.join(".omp/skills"), true));
                roots.push((directory.join(".agents/skills"), false));
                roots.push((directory.join(".agent/skills"), false));
            }
            Provider::Antigravity => {
                for dot_dir in crate::agent::antigravity::CUSTOMIZATION_FOLDERS {
                    let base = directory.join(dot_dir);
                    roots.push((base.join("skills"), false));
                    let manifest = base.join("skills.json");
                    if manifest.is_file() {
                        antigravity_manifests.push((manifest, directory.to_path_buf()));
                    }
                }
            }
            Provider::Muse => {
                roots.push((directory.join(".agents/skills"), false));
            }
            Provider::OpenCode => {
                roots.push((directory.join(".opencode/skills"), false));
                roots.push((directory.join(".agents/skills"), false));
            }
            // Mistral Vibe looks only in the folder it works in.
            Provider::Vibe if directory == cwd => {
                roots.push((directory.join(".vibe/skills"), false));
                roots.push((directory.join(".agents/skills"), false));
            }
            Provider::Vibe => {}
        }
        if directory == home || crate::git_marker::present(&directory.join(".git")).unwrap_or(false)
        {
            break;
        }
    }
    match launch.provider {
        Provider::Claude => {}
        Provider::Codex => {
            roots.push((root.join("skills"), true));
            roots.push((home.join(".agents/skills"), true));
        }
        Provider::Omp => {
            roots.push((root.join("skills"), true));
            roots.push((home.join(".agents/skills"), false));
            roots.push((home.join(".agent/skills"), false));
        }
        Provider::Antigravity => {
            let config_dir = antigravity_config_dir(&root);
            roots.push((config_dir.join("skills"), false));
            if let Some(gemini_dir) = config_dir.parent() {
                roots.push((gemini_dir.join("skills"), false));
                roots.push((gemini_dir.join("antigravity-cli/skills"), false));
            }
            let global_manifest = config_dir.join("skills.json");
            if global_manifest.is_file() {
                antigravity_manifests.push((global_manifest, config_dir));
            }
            // Antigravity 1.6.4 reads these only in its default home. An
            // account of cagents names them in its manifest.
            if matches!(
                crate::agent::antigravity::selected_home(&launch.recipe.arguments),
                Ok(None)
            ) {
                roots.push((home.join(".agents/skills"), false));
            }
        }
        Provider::Muse => {
            roots.push((home.join(".agents/skills"), false));
        }
        Provider::OpenCode => {
            roots.push((root.join("skills"), false));
            roots.push((home.join(".agents/skills"), false));
        }
        Provider::Vibe => {
            roots.push((root.join("skills"), false));
            roots.push((home.join(".agents/skills"), false));
        }
    }
    let disabled = if launch.provider == Provider::Codex {
        disabled_codex_skills(&root)
    } else {
        HashSet::new()
    };
    let mut catalog = Catalog {
        provider: launch.provider,
        disabled,
        visited: HashSet::new(),
        remaining: MAX_ENTRIES,
        skills: BTreeMap::new(),
    };
    for (root, require_description) in roots {
        // A symlinked root may participate in more than one discovery source
        // with different metadata requirements. Only suppress cycles within
        // a source; the catalogue itself deduplicates discovered identities.
        catalog.visited.clear();
        catalog.scan(&root, 0, require_description);
    }
    if launch.provider == Provider::Antigravity {
        for (manifest, base_dir) in antigravity_manifests {
            let mut seen_manifests = HashSet::new();
            let mut entries = Vec::new();
            collect_antigravity_manifest(
                &manifest,
                &base_dir,
                project_root,
                home,
                0,
                &mut seen_manifests,
                &mut entries,
            );
            for entry in entries {
                catalog.visited.clear();
                catalog.scan_antigravity_entry(&entry);
            }
        }
    }
    for root in commands {
        catalog.visited.clear();
        catalog.scan_commands(&root, &root, 0);
    }
    catalog.skills.into_values().collect()
}

/// Antigravity's `authored_content_root` points at `<gemini_dir>/antigravity-cli`,
/// while its global user customizations live beside it in `<gemini_dir>/config`.
fn antigravity_config_dir(root: &Path) -> PathBuf {
    if root
        .file_name()
        .is_some_and(|name| name == "antigravity-cli")
        && let Some(parent) = root.parent()
    {
        return parent.join("config");
    }
    root.join("config")
}

/// Queries Muse's own skill catalogue (`muse skills list --json --workspace DIR`)
/// using the launch's resolved subcommand executable and environment. Returns
/// `None` if Muse cannot be invoked or does not return a valid JSON catalogue,
/// allowing the caller to fall back to filesystem discovery.
fn discover_muse_cli(launch: &Launch) -> Option<Vec<Skill>> {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};

    let cwd = &launch.recipe.working_directory;
    let path_env = launch
        .recipe
        .environment
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    let program = Provider::Muse.subcommand_program(&launch.recipe.program, cwd, &path_env);
    let mut command = CommandSpec::new(&program)
        .cwd(cwd)
        .arg("skills")
        .arg("list")
        .arg("--json")
        .arg("--workspace")
        .arg(cwd.as_os_str())
        .timeout(MUSE_SKILLS_TIMEOUT)
        .output_limits(MUSE_SKILLS_STDOUT_LIMIT, MUSE_SKILLS_STDERR_LIMIT);
    for key in &launch.recipe.unset_environment {
        command = command.env_remove(key);
    }
    for (key, value) in &launch.recipe.environment {
        command = command.env(key, value);
    }
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .ok()?;
    if !output.success {
        return None;
    }
    parse_muse_skills_json(&output.stdout)
}

fn parse_muse_skills_json(stdout: &[u8]) -> Option<Vec<Skill>> {
    let payload: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let entries = payload.get("skills")?.as_array()?;
    let mut skills = BTreeMap::new();
    for entry in entries.iter().take(MAX_ENTRIES) {
        if entry
            .get("activation")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|state| state.eq_ignore_ascii_case("off"))
            || entry.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
        {
            continue;
        }
        let Some(name) = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| valid_skill_name(name))
        else {
            continue;
        };
        let description = entry
            .get("description")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                entry
                    .get("short_description")
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or_default()
            .trim()
            .chars()
            .take(160)
            .collect();
        skills.entry(name.to_owned()).or_insert_with(|| Skill {
            name: name.to_owned(),
            description,
            invocation: format!("/{name}"),
        });
    }
    Some(skills.into_values().collect())
}

struct AntigravityManifestEntry {
    path: PathBuf,
    include_only: Vec<String>,
    exclude: Vec<String>,
    inherit_include_only: Vec<String>,
}

fn resolve_manifest_path(raw: &str, base_dir: &Path, project_root: &Path, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.join(rest);
    }
    if trimmed == "~" {
        return home.to_path_buf();
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let under_base = base_dir.join(path);
    if under_base.exists() {
        under_base
    } else {
        project_root.join(path)
    }
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn collect_antigravity_manifest(
    manifest_path: &Path,
    base_dir: &Path,
    project_root: &Path,
    home: &Path,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<AntigravityManifestEntry>,
) {
    if depth > MAX_MANIFEST_DEPTH {
        return;
    }
    let Ok(canonical) = fs::canonicalize(manifest_path) else {
        return;
    };
    if !seen.insert(canonical) {
        return;
    }
    let Some(text) = read_document(manifest_path) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if let Some(entries) = value.get("entries").and_then(serde_json::Value::as_array) {
        for entry in entries {
            let Some(raw_path) = entry.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let path = resolve_manifest_path(raw_path, base_dir, project_root, home);
            out.push(AntigravityManifestEntry {
                path,
                include_only: string_list(entry.get("include_only")),
                exclude: string_list(entry.get("exclude")),
                inherit_include_only: Vec::new(),
            });
        }
    }
    if let Some(inherits) = value.get("inherits").and_then(serde_json::Value::as_array) {
        for inherit in inherits {
            let Some(raw_path) = inherit.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let child_path = resolve_manifest_path(raw_path, base_dir, project_root, home);
            let child_base = child_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| base_dir.to_path_buf());
            let include_only = string_list(inherit.get("include_only"));
            let exclude = string_list(inherit.get("exclude"));
            let start = out.len();
            collect_antigravity_manifest(
                &child_path,
                &child_base,
                project_root,
                home,
                depth + 1,
                seen,
                out,
            );
            for entry in &mut out[start..] {
                entry.exclude.extend(exclude.iter().cloned());
                if !include_only.is_empty() {
                    entry
                        .inherit_include_only
                        .extend(include_only.iter().cloned());
                }
            }
        }
    }
}

fn matches_suffix_pattern(dir_name: &str, full_path: &str, pattern: &str) -> bool {
    if pattern.contains('/') {
        full_path.ends_with(pattern)
    } else {
        dir_name == pattern
    }
}

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '$'))
}

fn disabled_codex_skills(root: &Path) -> HashSet<PathBuf> {
    let Some(config) = read_document(&root.join("config.toml"))
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
    else {
        return HashSet::new();
    };
    config
        .get("skills")
        .and_then(|v| v.get("config"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry.get("enabled").and_then(toml::Value::as_bool) == Some(false))
        .filter_map(|entry| entry.get("path").and_then(toml::Value::as_str))
        .filter_map(|path| fs::canonicalize(root.join(path)).ok())
        .collect()
}

struct Catalog {
    provider: Provider,
    disabled: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
    remaining: usize,
    skills: BTreeMap<String, Skill>,
}

impl Catalog {
    fn scan_commands(&mut self, root: &Path, directory: &Path, depth: usize) {
        if depth > MAX_DEPTH || self.remaining == 0 {
            return;
        }
        self.remaining -= 1;
        let Ok(canonical) = fs::canonicalize(directory) else {
            return;
        };
        if !self.visited.insert(canonical) {
            return;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut entries: Vec<_> = entries
            .take(self.remaining)
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            if self.remaining == 0 {
                break;
            }
            if path.is_dir() {
                self.scan_commands(root, &path, depth + 1);
            } else {
                self.remaining -= 1;
                if path.extension().is_some_and(|extension| extension == "md")
                    && let Some(skill) = parse_command(root, &path)
                {
                    self.skills.entry(skill.name.clone()).or_insert(skill);
                }
            }
        }
    }

    fn scan(&mut self, directory: &Path, depth: usize, require_description: bool) {
        if depth > MAX_DEPTH || self.remaining == 0 || (self.provider == Provider::Omp && depth > 1)
        {
            return;
        }
        self.remaining -= 1;
        let Ok(canonical) = fs::canonicalize(directory) else {
            return;
        };
        if !self.visited.insert(canonical.clone()) || self.disabled.contains(&canonical) {
            return;
        }
        let skill_file = directory.join("SKILL.md");
        if skill_file.is_file() && (self.provider != Provider::Omp || depth == 1) {
            if fs::canonicalize(&skill_file).is_ok_and(|path| !self.disabled.contains(&path))
                && let Some(skill) = parse_skill(&skill_file, self.provider, require_description)
            {
                let key = if self.provider == Provider::Codex {
                    format!("{}:{}", skill.name, skill.invocation)
                } else {
                    skill.name.clone()
                };
                self.skills.entry(key).or_insert(skill);
            }
            // Resources inside a skill are not separate skills.
            return;
        }
        if self.provider == Provider::Omp && depth == 1 {
            return;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut children: Vec<_> = entries
            .take(self.remaining)
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        children.sort();
        for path in children {
            if self.remaining == 0 {
                break;
            }
            if path.file_name().is_some_and(|name| {
                name != ".git"
                    && (self.provider != Provider::Omp || !name.to_string_lossy().starts_with('.'))
            }) && path.is_dir()
            {
                self.scan(&path, depth + 1, require_description);
            } else {
                self.remaining = self.remaining.saturating_sub(1);
            }
        }
    }

    /// Scans one directory entry declared in an Antigravity `skills.json`
    /// manifest (one level deep, plus explicit relative subpaths in
    /// `include_only`), applying `include_only` and `exclude` filters.
    fn scan_antigravity_entry(&mut self, entry: &AntigravityManifestEntry) {
        if self.remaining == 0 {
            return;
        }
        let Ok(root_canonical) = fs::canonicalize(&entry.path) else {
            return;
        };
        if !self.visited.insert(root_canonical) {
            return;
        }
        let candidates: Vec<PathBuf> = if !entry.include_only.is_empty() {
            entry
                .include_only
                .iter()
                .filter(|rel| {
                    !rel.starts_with('/')
                        && !Path::new(rel)
                            .components()
                            .any(|c| matches!(c, std::path::Component::ParentDir))
                })
                .map(|rel| entry.path.join(rel))
                .filter(|path| path.is_dir())
                .collect()
        } else {
            let Ok(read_dir) = fs::read_dir(&entry.path) else {
                return;
            };
            let mut dirs: Vec<_> = read_dir
                .take(self.remaining)
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p.file_name().is_some_and(|name| name != ".git"))
                .collect();
            dirs.sort();
            dirs
        };
        for dir in candidates {
            if self.remaining == 0 {
                break;
            }
            self.remaining = self.remaining.saturating_sub(1);
            let Some(dir_name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let full_path = dir.to_string_lossy();
            if entry
                .exclude
                .iter()
                .any(|pattern| matches_suffix_pattern(dir_name, &full_path, pattern))
            {
                continue;
            }
            if !entry.inherit_include_only.is_empty()
                && !entry
                    .inherit_include_only
                    .iter()
                    .any(|pattern| matches_suffix_pattern(dir_name, &full_path, pattern))
            {
                continue;
            }
            let skill_file = dir.join("SKILL.md");
            if skill_file.is_file()
                && let Some(skill) = parse_skill(&skill_file, self.provider, false)
            {
                self.skills.entry(skill.name.clone()).or_insert(skill);
            }
        }
    }
}

fn read_document(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_DOCUMENT_BYTES {
        return None;
    }
    let mut contents = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    (contents.len() as u64 <= MAX_DOCUMENT_BYTES).then_some(contents)
}

fn parse_command(root: &Path, path: &Path) -> Option<Skill> {
    let text = read_document(path)?;
    let name = path
        .strip_prefix(root)
        .ok()?
        .with_extension("")
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?
        .join(":");
    let (document, body) = frontmatter(text.trim_start_matches('\u{feff}'), Provider::Claude)?;
    if document["user-invocable"].as_bool() == Some(false) {
        return None;
    }
    let description = document["description"].as_str().unwrap_or_else(|| {
        body.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
    });
    let description = description.trim().chars().take(160).collect();
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return None;
    }
    Some(Skill {
        invocation: format!("/{name}"),
        name,
        description,
    })
}

/// The YAML of a header, unless it is malformed or holds aliases or deep
/// nesting.
fn metadata(header: &str) -> Option<yaml_rust::Yaml> {
    // The file-size bound alone does not bound YAML alias expansion.
    // Skill metadata needs neither aliases nor deeply nested trees.
    let mut depth = 0usize;
    for token in Scanner::new(header.chars()) {
        match token.1 {
            TokenType::Alias(_) => return None,
            TokenType::BlockSequenceStart
            | TokenType::BlockMappingStart
            | TokenType::FlowSequenceStart
            | TokenType::FlowMappingStart => {
                depth += 1;
                if depth > 32 {
                    return None;
                }
            }
            TokenType::BlockEnd | TokenType::FlowSequenceEnd | TokenType::FlowMappingEnd => {
                depth = depth.saturating_sub(1)
            }
            _ => {}
        }
    }
    let documents = YamlLoader::load_from_str(header).ok()?;
    if documents.len() > 1 {
        return None;
    }
    Some(
        documents
            .into_iter()
            .next()
            .unwrap_or(yaml_rust::Yaml::Null),
    )
}

/// `header` with its plain top-level values quoted where they hold characters
/// YAML gives a meaning, such as the colon in `description: Reviewing: checks
/// types`. Claude reads a header that is not YAML this way.
fn quote_plain_values(header: &str) -> String {
    let mut quoted = String::with_capacity(header.len());
    for line in header.lines() {
        match line.split_once(':') {
            Some((key, value)) if is_plain_key(key) && needs_quotes(value) => {
                let value = value.trim().replace('\\', "\\\\").replace('"', "\\\"");
                quoted.push_str(&format!("{key}: \"{value}\""));
            }
            _ => quoted.push_str(line),
        }
        quoted.push('\n');
    }
    quoted
}

fn is_plain_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'-'))
}

/// Whether `value`, all that follows a key's colon, is an unquoted one that
/// YAML could read as something else.
fn needs_quotes(value: &str) -> bool {
    let text = value.trim();
    let is_quoted = text.len() > 1
        && ['"', '\'']
            .iter()
            .any(|quote| text.starts_with(*quote) && text.ends_with(*quote));
    value.starts_with(char::is_whitespace)
        && !is_quoted
        && (text.contains(": ")
            || text.contains([
                '{', '}', '[', ']', '*', '&', '#', '!', '|', '>', '%', '@', '`',
            ]))
}

/// Missing metadata is valid for Claude and shared OMP skills. An opened but
/// malformed or unterminated header is not silently treated as instructions.
fn frontmatter(text: &str, provider: Provider) -> Option<(yaml_rust::Yaml, &str)> {
    let Some(first) = text.lines().next() else {
        return Some((yaml_rust::Yaml::Null, text));
    };
    if first.trim() != "---" {
        return Some((yaml_rust::Yaml::Null, text));
    }
    let header_start = text.find('\n')? + 1;
    let mut offset = header_start;
    for line in text[header_start..].split_inclusive('\n') {
        if line.trim() == "---" {
            let header = &text[header_start..offset];
            let document = match metadata(header) {
                Some(document) => document,
                None if provider == Provider::Claude => metadata(&quote_plain_values(header))?,
                None => return None,
            };
            return Some((document, &text[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn parse_skill(path: &Path, provider: Provider, require_description: bool) -> Option<Skill> {
    let text = read_document(path)?;
    let text = text.trim_start_matches('\u{feff}');
    let (document, body) = frontmatter(text, provider)?;
    if provider == Provider::Codex && document.is_null() {
        return None;
    }
    if (provider == Provider::Claude && document["user-invocable"].as_bool() == Some(false))
        || (provider == Provider::Omp && document["enabled"].as_bool() == Some(false))
        || (provider == Provider::Antigravity
            && (document["disable-slash-command"].as_bool() == Some(true)
                || document["user-invocable"].as_bool() == Some(false)))
    {
        return None;
    }
    let fallback = path.parent()?.file_name()?.to_str()?;
    let name = document["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| (provider != Provider::Codex).then_some(fallback))?
        .trim();
    if !valid_skill_name(name) {
        return None;
    }
    let description = document["description"].as_str().unwrap_or_default().trim();
    if require_description && description.is_empty() {
        return None;
    }
    let description =
        if description.is_empty() && (provider == Provider::Claude || provider.is_acp()) {
            body.lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .trim()
        } else {
            description
        };
    let description: String = description.chars().take(160).collect();
    let invocation = match provider {
        Provider::Codex => {
            let path = fs::canonicalize(path).ok()?;
            let path = path.to_str()?;
            // A name unique on disk can still collide with a plugin skill
            // discovered at startup. Carry the selected path all the way to
            // the provider rather than resolving the name a second time.
            if path.contains(')') {
                return None;
            }
            format!("[${name}]({path})")
        }
        Provider::Omp => format!("/skill:{name}"),
        _ => format!("/{name}"),
    };
    Some(Skill {
        name: name.into(),
        description,
        invocation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LaunchRecipe;

    #[test]
    fn metadata_cannot_expand_aliases_or_unbounded_nesting() {
        assert!(
            frontmatter(
                "---\nname: &name review\ndescription: *name\n---\n",
                Provider::Codex
            )
            .is_none()
        );
        let nested = format!("---\nextra: {}0{}\n---\n", "[".repeat(33), "]".repeat(33));
        assert!(frontmatter(&nested, Provider::Codex).is_none());
        assert!(
            frontmatter(
                "---\nname: review\ndescription: 'literal *name'\n---\n",
                Provider::Codex
            )
            .is_some()
        );
    }

    fn write_skill(path: &Path, name: &str, description: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nInstructions"),
        )
        .unwrap();
    }

    fn launch(provider: Provider, cwd: &Path, home: &Path, root: &Path) -> Launch {
        let key = match provider {
            Provider::Codex => "CODEX_HOME",
            Provider::Claude => "CLAUDE_CONFIG_DIR",
            Provider::Omp => "PI_CODING_AGENT_DIR",
            Provider::Vibe => "VIBE_HOME",
            Provider::Antigravity | Provider::Muse | Provider::OpenCode => {
                unreachable!("no native chat")
            }
        };
        Launch {
            provider,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: provider.executable().into(),
                arguments: vec![],
                working_directory: cwd.into(),
                environment: [
                    ("HOME".into(), home.display().to_string()),
                    (key.into(), root.display().to_string()),
                ]
                .into(),
            },
            session_id: None,
            draft_model: None,
        }
    }

    #[test]
    fn account_and_project_scopes_preserve_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("project/subdirectory");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(home.join("project/.git")).unwrap();
        fs::write(home.join("project/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let account = home.join("account");
        write_skill(
            &account.join("skills/account"),
            "account",
            "Selected account",
        );
        write_skill(&home.join(".codex/skills/other"), "other", "Wrong account");
        write_skill(&home.join(".agents/skills/shared"), "shared", "Shared");
        write_skill(
            &home.join("project/.agents/skills/shared"),
            "shared",
            "Project",
        );
        let skills = discover(&launch(Provider::Codex, &cwd, home, &account));
        assert_eq!(
            skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["account", "shared", "shared"]
        );
        assert!(skills.iter().any(|skill| skill.description == "Project"));
        assert!(skills[0].invocation.starts_with("[$account]("));
        assert!(skills[1].invocation.starts_with("[$shared]("));
    }

    #[test]
    fn symlinked_catalogues_and_cycles_are_safe() {
        let temp = tempfile::tempdir().unwrap();
        let account = temp.path().join("account");
        let source = temp.path().join("source");
        write_skill(
            &source.join("review"),
            "review",
            ">-\n  Review changes\n  carefully",
        );
        fs::create_dir_all(&account).unwrap();
        std::os::unix::fs::symlink(&source, account.join("skills")).unwrap();
        std::os::unix::fs::symlink(&source, source.join("loop")).unwrap();
        let skills = discover(&launch(
            Provider::Claude,
            temp.path(),
            temp.path(),
            &account,
        ));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "Review changes carefully");
        assert_eq!(skills[0].invocation, "/review");
    }

    #[test]
    fn disabled_and_malformed_skills_are_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let account = temp.path().join("account");
        write_skill(&account.join("skills/disabled"), "disabled", "Disabled");
        write_skill(&account.join("skills/malformed"), "malformed", "[invalid");
        write_skill(&account.join("skills/valid"), "valid", "Valid");
        fs::write(
            account.join("config.toml"),
            format!(
                "[[skills.config]]\npath = {:?}\nenabled = false\n",
                account.join("skills/disabled/SKILL.md")
            ),
        )
        .unwrap();
        let skills = discover(&launch(Provider::Codex, temp.path(), temp.path(), &account));
        assert_eq!(
            skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["valid"]
        );
    }

    /// Claude quotes such values and reads the header again; Codex does not.
    #[test]
    fn a_plain_value_yaml_cannot_hold_is_read_for_claude_only() {
        let temp = tempfile::tempdir().unwrap();
        let account = temp.path().join("account");
        for (name, description) in [
            ("colon", "Use when reviewing: checks \"X\" and C:\\x"),
            ("star", "*Always* use this"),
            ("still-broken", "First: line\n  second: line"),
        ] {
            write_skill(&account.join("skills").join(name), name, description);
        }
        fs::create_dir_all(account.join("commands")).unwrap();
        fs::write(
            account.join("commands/ship.md"),
            "---\ndescription: Ship it: tag and push\n---\nShip",
        )
        .unwrap();
        let found = |provider| {
            discover(&launch(provider, temp.path(), temp.path(), &account))
                .into_iter()
                .map(|skill| (skill.name, skill.description))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found(Provider::Claude),
            [
                ("colon", "Use when reviewing: checks \"X\" and C:\\x"),
                ("ship", "Ship it: tag and push"),
                ("star", "*Always* use this"),
            ]
            .map(|(name, description)| (name.to_owned(), description.to_owned()))
        );
        assert!(found(Provider::Codex).is_empty());
    }

    #[test]
    fn claude_commands_use_selected_account_and_project_scope() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let account = temp.path().join("account");
        fs::create_dir_all(cwd.join(".claude/commands/team")).unwrap();
        fs::create_dir_all(account.join("commands")).unwrap();
        fs::create_dir_all(temp.path().join(".claude/commands")).unwrap();
        fs::write(
            cwd.join(".claude/commands/team/review.md"),
            "---\ndescription: Project review\n---\nReview",
        )
        .unwrap();
        fs::write(account.join("commands/personal.md"), "Review my changes").unwrap();
        fs::write(
            temp.path().join(".claude/commands/wrong.md"),
            "Wrong account",
        )
        .unwrap();
        fs::write(
            account.join("commands/broken.md"),
            "---\ndescription: Missing end",
        )
        .unwrap();
        let mut launch = launch(Provider::Claude, &cwd, temp.path(), &account);
        let skills = discover(&launch);
        assert_eq!(
            skills
                .iter()
                .map(|s| s.invocation.as_str())
                .collect::<Vec<_>>(),
            ["/personal", "/team:review"]
        );
        launch
            .recipe
            .arguments
            .push("--disable-slash-commands".into());
        assert!(discover(&launch).is_empty());
    }

    #[test]
    fn claude_discovery_stops_at_repository_or_worktree_root() {
        for worktree in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path();
            let repository = home.join("parent/project");
            let cwd = repository.join("src");
            let account = home.join("account");
            fs::create_dir_all(cwd.join(".git")).unwrap();
            if worktree {
                fs::write(
                    repository.join(".git"),
                    "gitdir: ../main/.git/worktrees/project",
                )
                .unwrap();
            } else {
                fs::create_dir(repository.join(".git")).unwrap();
                fs::write(repository.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            }
            write_skill(
                &repository.join(".claude/skills/inside"),
                "inside",
                "Project",
            );
            write_skill(
                &home.join("parent/.claude/skills/outside"),
                "outside",
                "Parent",
            );
            fs::create_dir_all(home.join("parent/.claude/commands")).unwrap();
            fs::write(
                home.join("parent/.claude/commands/outside-command.md"),
                "Outside command",
            )
            .unwrap();
            let launch = launch(Provider::Claude, &cwd, home, &account);
            let skills = discover(&launch);
            assert_eq!(
                skills
                    .iter()
                    .map(|skill| skill.name.as_str())
                    .collect::<Vec<_>>(),
                ["inside"]
            );
            fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            assert!(discover(&launch).is_empty());
        }
    }

    #[test]
    fn claude_personal_skills_win_and_skills_override_commands() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        let account = temp.path().join("account");
        write_skill(&account.join("skills/shared"), "shared", "Personal skill");
        write_skill(
            &cwd.join(".claude/skills/shared"),
            "shared",
            "Project skill",
        );
        write_skill(
            &cwd.join(".claude/skills/project"),
            "project",
            "Project skill beats command",
        );
        fs::create_dir_all(account.join("commands")).unwrap();
        fs::write(
            account.join("commands/shared.md"),
            "Personal shared command",
        )
        .unwrap();
        fs::write(
            account.join("commands/project.md"),
            "Personal project command",
        )
        .unwrap();
        let skills = discover(&launch(Provider::Claude, &cwd, temp.path(), &account));
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].description, "Project skill beats command");
        assert_eq!(skills[1].description, "Personal skill");
    }

    #[test]
    fn omp_xdg_configuration_is_separate_from_session_data() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let data = temp.path().join("data");
        write_skill(
            &config.join("omp/skills/configured"),
            "configured",
            "Configuration",
        );
        write_skill(&data.join("omp/skills/wrong"), "wrong", "Data");
        let mut launch = launch(
            Provider::Omp,
            temp.path(),
            temp.path(),
            &temp.path().join(".omp/agent"),
        );
        launch.recipe.environment.remove("PI_CODING_AGENT_DIR");
        launch
            .recipe
            .environment
            .insert("XDG_CONFIG_HOME".into(), config.display().to_string());
        launch
            .recipe
            .environment
            .insert("XDG_DATA_HOME".into(), data.display().to_string());
        assert_eq!(
            discover(&launch)
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["configured"]
        );
    }

    #[test]
    fn claude_skills_without_metadata_use_directory_and_body() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("skills/plain");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            "Review the project carefully.\nMore instructions.",
        )
        .unwrap();
        let skills = discover(&launch(
            Provider::Claude,
            temp.path(),
            temp.path(),
            temp.path(),
        ));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "plain");
        assert_eq!(skills[0].description, "Review the project carefully.");
        assert_eq!(skills[0].invocation, "/plain");
    }

    #[test]
    fn codex_skills_with_unrepresentable_paths_are_not_offered() {
        let temp = tempfile::tempdir().unwrap();
        write_skill(&temp.path().join("skills/unsafe)"), "shared", "Unsafe link");
        write_skill(&temp.path().join("skills/safe"), "shared", "Safe link");
        write_skill(
            &temp.path().join("skills/unique)"),
            "unique",
            "Unrepresentable path",
        );
        let skills = discover(&launch(
            Provider::Codex,
            temp.path(),
            temp.path(),
            temp.path(),
        ));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "Safe link");
        assert!(skills[0].invocation.starts_with("[$shared]("));
    }

    #[test]
    fn omp_shared_skills_allow_missing_description_but_native_skills_require_it() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join(".agents/skills/shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("SKILL.md"), "Instructions without metadata").unwrap();
        write_skill(&temp.path().join("skills/native"), "native", "''");
        write_skill(
            &temp.path().join("skills/disabled"),
            "disabled",
            "Disabled\nenabled: false",
        );
        let skills = discover(&launch(
            Provider::Omp,
            temp.path(),
            temp.path(),
            temp.path(),
        ));
        assert_eq!(
            skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["shared"]
        );
    }

    #[test]
    fn omp_can_disable_discovery_without_a_child_process() {
        let temp = tempfile::tempdir().unwrap();
        write_skill(&temp.path().join("skills/test"), "test", "Test");
        let mut launch = launch(Provider::Omp, temp.path(), temp.path(), temp.path());
        assert_eq!(discover(&launch)[0].invocation, "/skill:test");
        launch.recipe.arguments.push("--no-skills".into());
        assert!(discover(&launch).is_empty());
    }

    fn antigravity_launch(cwd: &Path, home: &Path, gemini_dir: &Path) -> Launch {
        Launch {
            provider: Provider::Antigravity,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: Provider::Antigravity.executable().into(),
                arguments: vec![
                    "acp".into(),
                    "--gemini_dir".into(),
                    gemini_dir.display().to_string(),
                ],
                working_directory: cwd.into(),
                environment: [("HOME".into(), home.display().to_string())].into(),
            },
            session_id: None,
            draft_model: None,
        }
    }

    #[test]
    fn antigravity_discovers_workspace_account_home_and_manifest_skills() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let repo = home.join("repo");
        let cwd = repo.join("crates/app");
        let gemini_dir = home.join("agy-account");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        // Workspace .agents/skills (closest ancestor wins over repo root, account, home).
        write_skill(
            &cwd.join(".agents/skills/solve-task"),
            "solve-task",
            "Nested solve-task",
        );
        write_skill(
            &repo.join(".agents/skills/solve-task"),
            "solve-task",
            "Root solve-task",
        );
        write_skill(&repo.join(".agents/skills/review"), "review", "Repo review");
        // Skill outside repo root is not walked into.
        write_skill(
            &home.join(".agents/skills/personal"),
            "personal",
            "Personal shared skill",
        );
        for folder in ["skills", "antigravity-cli/skills"] {
            let name = folder.replace('/', "-");
            write_skill(&gemini_dir.join(folder).join(&name), &name, "Account skill");
        }
        // Account config skill.
        write_skill(
            &gemini_dir.join("config/skills/account-skill"),
            "account-skill",
            "Account skill",
        );
        // Builtin skills with disable-slash-command (or any skill with it) are excluded.
        write_skill(
            &repo.join(".agents/skills/hidden"),
            "hidden",
            "Hidden\ndisable-slash-command: true",
        );
        // Manifest entries & inherits with exclude + include_only + cycle safety.
        write_skill(&repo.join("shared-skills/team-a"), "team-a", "Team A skill");
        write_skill(
            &repo.join("shared-skills/deprecated"),
            "deprecated",
            "Deprecated skill",
        );
        write_skill(
            &home.join("inherited-skills/picked"),
            "picked",
            "Inherited picked",
        );
        write_skill(
            &home.join("inherited-skills/ignored"),
            "ignored",
            "Inherited ignored",
        );
        fs::write(
            home.join("inherited.json"),
            serde_json::json!({
                "inherits": [{"path": repo.join(".agents/skills.json")}],
                "entries": [{"path": "~/inherited-skills"}]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            repo.join(".agents/skills.json"),
            serde_json::json!({
                "inherits": [{
                    "path": home.join("inherited.json"),
                    "include_only": ["picked"]
                }],
                "entries": [{
                    "path": "shared-skills",
                    "exclude": ["deprecated"]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let skills = discover(&antigravity_launch(&cwd, home, &gemini_dir));
        let names: Vec<_> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "account-skill",
                "antigravity-cli-skills",
                "picked",
                "review",
                "skills",
                "solve-task",
                "team-a"
            ]
        );
        let solve = skills.iter().find(|s| s.name == "solve-task").unwrap();
        assert_eq!(solve.description, "Nested solve-task");
        assert_eq!(solve.invocation, "/solve-task");

        // The manifest cagents gives an account names the personal folder.
        fs::write(
            gemini_dir.join("config/skills.json"),
            r#"{"inherits":[{"path":"/absent.json"}],"entries":[{"path":"~/.agents/skills"}]}"#,
        )
        .unwrap();
        let skills = discover(&antigravity_launch(&cwd, home, &gemini_dir));
        assert!(skills.iter().any(|skill| skill.name == "personal"));
    }

    #[test]
    fn muse_parses_cli_json_catalogue_and_falls_back_to_filesystem() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let repo = home.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        write_skill(
            &repo.join(".agents/skills/disk-skill"),
            "disk-skill",
            "From disk",
        );

        let fake_muse = home.join("fake-muse");
        fs::write(
            &fake_muse,
            "#!/bin/sh\n\
             if [ \"$1\" = \"skills\" ] && [ \"$2\" = \"list\" ] && [ \"$3\" = \"--json\" ]; then\n\
               printf '%s\\n' '{\"skills\":[{\"name\":\"solve-task\",\"description\":\"Solve a task\",\"activation\":\"on\"},{\"name\":\"disabled-one\",\"description\":\"Off\",\"activation\":\"off\"},{\"name\":\"short-only\",\"description\":null,\"short_description\":\"Short desc\",\"activation\":\"on\"}]}'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake_muse, fs::Permissions::from_mode(0o755)).unwrap();

        let muse_launch = Launch {
            provider: Provider::Muse,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: fake_muse.display().to_string(),
                arguments: vec!["acp".into()],
                working_directory: repo.clone(),
                environment: [("HOME".into(), home.display().to_string())].into(),
            },
            session_id: None,
            draft_model: None,
        };
        let skills = discover(&muse_launch);
        assert_eq!(
            skills
                .iter()
                .map(|s| (
                    s.name.as_str(),
                    s.invocation.as_str(),
                    s.description.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("short-only", "/short-only", "Short desc"),
                ("solve-task", "/solve-task", "Solve a task"),
            ]
        );

        // When the CLI is unavailable, Muse falls back cleanly to filesystem discovery.
        let mut fallback = muse_launch;
        fallback.recipe.program = home.join("missing-muse").display().to_string();
        let skills = discover(&fallback);
        assert_eq!(
            skills
                .iter()
                .map(|s| (s.name.as_str(), s.invocation.as_str()))
                .collect::<Vec<_>>(),
            [("disk-skill", "/disk-skill")]
        );
    }
}

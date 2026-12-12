//! AutomationStore — JSON persistence + owner isolation for tasks / skills /
//! MCP connections. Mirrors `db/history.rs`: pure `&Path` dir, unit-testable
//! with a temp dir, best-effort reads (missing/unparseable file → empty).

use super::types::{AutomationError, McpConnection, ScheduledTask, Skill};
use crate::agent::ApiCredential;
use parking_lot::RwLock;
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const TASKS_FILE: &str = "tasks.json";
const SKILLS_FILE: &str = "skills.json";
const MCPS_FILE: &str = "mcps.json";
const BUILTIN_PREFS_FILE: &str = "builtin_prefs.json";

/// In-memory store. Reads are synchronous and cheap; the whole store is guarded
/// by one write lock, consistent with the small scale of this data.
pub struct AutomationStore {
    dir: PathBuf,
    include_builtins: bool,
    pub runs: super::runs::TaskRuns,
    inner: RwLock<StoreInner>,
}

#[derive(Default)]
struct StoreInner {
    tasks: Vec<ScheduledTask>,
    skills: Vec<Skill>,
    mcps: Vec<McpConnection>,
    /// Per-owner disabled built-in skill IDs, persisted to `builtin_prefs.json`.
    disabled_builtins: HashMap<String, HashSet<String>>,
    /// MCP credentials, session-only (never serialized). Keyed by mcp id.
    mcp_creds: HashMap<String, ApiCredential>,
}

/// Disk shape — credential intentionally absent.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiskShape {
    tasks: Vec<ScheduledTask>,
    skills: Vec<Skill>,
    mcps: Vec<McpConnection>,
    disabled_builtins: HashMap<String, HashSet<String>>,
}

impl AutomationStore {
    /// Opens (or creates on first write) a store rooted at `dir`.
    /// Pure user-only storage by default; call `.with_builtins()` to expose
    /// the bundled built-in skill catalog alongside user skills.
    pub fn open(dir: &Path) -> Self {
        let disk = load_shape(dir);
        Self {
            dir: dir.to_path_buf(),
            include_builtins: false,
            runs: super::runs::TaskRuns::open(dir),
            inner: RwLock::new(StoreInner {
                tasks: disk.tasks,
                skills: disk.skills,
                mcps: disk.mcps,
                disabled_builtins: disk.disabled_builtins,
                mcp_creds: HashMap::new(),
            }),
        }
    }

    /// Enables the bundled built-in operational and database skill catalog.
    pub fn with_builtins(mut self) -> Self {
        self.include_builtins = true;
        self
    }

    // ---- tasks ----

    pub fn list_tasks(&self, owner: &str) -> Vec<ScheduledTask> {
        self.inner
            .read()
            .tasks
            .iter()
            .filter(|t| t.owner_id == owner)
            .cloned()
            .collect()
    }

    pub fn upsert_task(&self, task: &ScheduledTask) -> Result<(), AutomationError> {
        task.validate()?;
        let mut task = task.clone();
        for reference in &mut task.skill_ids {
            let skill = self.selected_skill(&task.owner_id, task.target_ref.as_deref().unwrap_or(""), reference).ok_or_else(|| AutomationError::Invalid("selected skill unavailable for this target".into()))?;
            *reference = format!("{}@v{}", skill.id, skill.version);
        }
        let mut g = self.inner.write();
        if let Some(existing) = g.tasks.iter_mut().find(|t| t.id == task.id) {
            if existing.owner_id != task.owner_id { return Err(AutomationError::Invalid("task owner mismatch".into())); }
            *existing = task.clone();
        } else {
            g.tasks.push(task.clone());
        }
        self.save_locked(&g)
    }

    pub fn delete_task(&self, owner: &str, id: &str) -> Result<(), AutomationError> {
        let mut g = self.inner.write();
        let pos = g
            .tasks
            .iter()
            .position(|t| t.id == id && t.owner_id == owner)
            .ok_or_else(|| AutomationError::NotFound(id.into()))?;
        self.runs.forget(id).map_err(AutomationError::Storage)?;
        g.tasks.remove(pos);
        self.save_locked(&g)
    }

    /// All enabled tasks across owners — the scheduler's view. Owner identity
    /// stays attached to each task so dispatch can route by owner.
    pub fn all_enabled_tasks(&self) -> Vec<ScheduledTask> {
        self.inner
            .read()
            .tasks
            .iter()
            .filter(|t| t.enabled)
            .cloned()
            .collect()
    }

    pub fn set_task_enabled(
        &self,
        owner: &str,
        id: &str,
        enabled: bool,
    ) -> Result<(), AutomationError> {
        let mut g = self.inner.write();
        let task = g
            .tasks
            .iter_mut()
            .find(|t| t.id == id && t.owner_id == owner)
            .ok_or_else(|| AutomationError::NotFound(id.into()))?;
        if !task.enabled && enabled { self.runs.forget(id).map_err(AutomationError::Storage)?; }
        task.enabled = enabled;
        self.save_locked(&g)
    }

    // ---- skills ----

    pub fn list_skills(&self, owner: &str) -> Vec<Skill> {
        let guard = self.inner.read();
        let mut seen = HashSet::new();
        let mut out: Vec<Skill> = guard
            .skills
            .iter()
            .rev()
            .filter(|skill| {
                skill.owner_id == owner
                    && !(self.include_builtins && is_reserved_builtin_skill(skill))
                    && seen.insert(skill.id.clone())
            })
            .cloned()
            .collect();
        if self.include_builtins {
            let disabled = guard.disabled_builtins.get(owner);
            for mut skill in super::builtin_skills::catalog(owner) {
                if seen.insert(skill.id.clone()) {
                    if disabled.is_some_and(|set| set.contains(&skill.id)) {
                        skill.enabled = false;
                    }
                    out.push(skill);
                }
            }
        }
        out
    }

    pub fn selected_skill(&self, owner: &str, target: &str, reference: &str) -> Option<Skill> {
        let guard = self.inner.read();
        let (id, version) = reference
            .rsplit_once("@v")
            .and_then(|(id, version)| Some((id, Some(version.parse::<u32>().ok()?))))
            .unwrap_or((reference, None));
        let applies = |skill: &Skill| {
            skill.scope == super::SkillScope::Global
                || (!target.is_empty() && skill.target_ref.as_deref() == Some(target))
        };
        if self.include_builtins && super::builtin_skills::is_builtin_id(id) {
            let builtin = super::builtin_skills::find_by_id(id, owner)?;
            let is_disabled = guard
                .disabled_builtins
                .get(owner)
                .is_some_and(|set| set.contains(&builtin.id));
            if is_disabled || !applies(&builtin) {
                return None;
            }
            if let Some(version) = version {
                if version == 0 || version > builtin.version {
                    return None;
                }
            }
            return Some(builtin);
        }
        if let Some(latest) = guard.skills.iter().rev().find(|skill| {
            skill.owner_id == owner
                && skill.id == id
                && !(self.include_builtins && is_reserved_builtin_skill(skill))
        }) {
            if !latest.enabled || !applies(latest) {
                return None;
            }
            if let Some(version) = version {
                return guard
                    .skills
                    .iter()
                    .find(|skill| {
                        skill.id == id
                            && skill.owner_id == owner
                            && skill.version == version
                            && !(self.include_builtins && is_reserved_builtin_skill(skill))
                            && applies(skill)
                    })
                    .cloned();
            }
            return Some(latest.clone());
        }
        None
    }

    pub fn rollback_skill(&self, owner: &str, id: &str, expected: u32) -> Result<(), AutomationError> {
        if is_reserved_builtin_id(id) {
            return Err(AutomationError::Invalid("built-in skills cannot be rolled back".into()));
        }
        let mut guard = self.inner.write();
        let mut chain = guard.skills.iter().rev().filter(|skill| skill.id == id && skill.owner_id == owner);
        let current = chain.next().filter(|skill| skill.version == expected).ok_or_else(|| AutomationError::Invalid("skill changed; refresh first".into()))?;
        let mut restored = chain.next().cloned().ok_or_else(|| AutomationError::Invalid("no earlier skill version".into()))?;
        restored.version = current.version.checked_add(1).ok_or_else(|| AutomationError::Invalid("version overflow".into()))?;
        restored.enabled = current.enabled;
        guard.skills.push(restored);
        self.save_locked(&guard)
    }

    pub fn upsert_skill(&self, skill: &Skill) -> Result<(), AutomationError> {
        if is_reserved_builtin_skill(skill) {
            return Err(AutomationError::Invalid(
                "built-in skills are read-only; duplicate to customize".into(),
            ));
        }
        if skill.name.trim().is_empty() {
            return Err(AutomationError::Invalid("skill name is required".into()));
        }
        if skill.prompt_template.trim().is_empty() {
            return Err(AutomationError::Invalid(
                "skill prompt_template is required".into(),
            ));
        }
        if skill.scope == super::types::SkillScope::Target
            && skill.target_ref.as_deref().unwrap_or("").is_empty()
        {
            return Err(AutomationError::Invalid(
                "target-scoped skill requires target_ref".into(),
            ));
        }
        let mut g = self.inner.write();
        let mut next = skill.clone();
        if let Some(current) = g.skills.iter().rev().find(|stored| stored.id == skill.id) {
            if current.owner_id != skill.owner_id { return Err(AutomationError::Invalid("skill owner mismatch".into())); }
            next.version = current.version.checked_add(1).ok_or_else(|| AutomationError::Invalid("version overflow".into()))?;
        }
        g.skills.push(next);
        self.save_locked(&g)
    }

    pub fn delete_skill(&self, owner: &str, id: &str) -> Result<(), AutomationError> {
        if is_reserved_builtin_id(id) {
            return Err(AutomationError::Invalid(
                "built-in skills cannot be deleted; disable them instead".into(),
            ));
        }
        let mut g = self.inner.write();
        let before = g.skills.len();
        g.skills.retain(|skill| skill.id != id || skill.owner_id != owner);
        if g.skills.len() == before { return Err(AutomationError::NotFound(id.into())); }
        self.save_locked(&g)
    }

    pub fn set_skill_enabled(
        &self,
        owner: &str,
        id: &str,
        enabled: bool,
    ) -> Result<(), AutomationError> {
        let mut g = self.inner.write();
        if self.include_builtins && super::builtin_skills::is_builtin_id(id) {
            let prev = g.disabled_builtins.get(owner).cloned();
            if enabled {
                if let Some(set) = g.disabled_builtins.get_mut(owner) {
                    set.remove(id);
                    if set.is_empty() {
                        g.disabled_builtins.remove(owner);
                    }
                }
            } else {
                g.disabled_builtins
                    .entry(owner.to_string())
                    .or_default()
                    .insert(id.to_string());
            }
            if let Err(err) = self.save_locked(&g) {
                match prev {
                    Some(old) => {
                        g.disabled_builtins.insert(owner.to_string(), old);
                    }
                    None => {
                        g.disabled_builtins.remove(owner);
                    }
                }
                return Err(err);
            }
            return Ok(());
        }
        let prev_enabled = if let Some(skill) = g.skills.iter_mut().rev().find(|s| {
            s.id == id
                && s.owner_id == owner
                && !(self.include_builtins && is_reserved_builtin_skill(s))
        }) {
            let old = skill.enabled;
            skill.enabled = enabled;
            old
        } else {
            return Err(AutomationError::NotFound(id.into()));
        };
        if let Err(err) = self.save_locked(&g) {
            if let Some(skill) = g
                .skills
                .iter_mut()
                .rev()
                .find(|s| s.id == id && s.owner_id == owner)
            {
                skill.enabled = prev_enabled;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Clones a built-in or user skill into a fresh editable custom skill owned
    /// by `owner`, preserving prompt template, risk policy, and metadata.
    pub fn duplicate_skill(&self, owner: &str, id: &str) -> Result<Skill, AutomationError> {
        let (source, existing_slugs) = {
            let g = self.inner.read();
            let source = if self.include_builtins && super::builtin_skills::is_builtin_id(id) {
                super::builtin_skills::find_by_id(id, owner)
            } else {
                g.skills
                    .iter()
                    .rev()
                    .find(|s| {
                        s.id == id
                            && s.owner_id == owner
                            && !(self.include_builtins && is_reserved_builtin_skill(s))
                    })
                    .cloned()
                    .or_else(|| {
                        self.include_builtins
                            .then(|| super::builtin_skills::find_by_id(id, owner))
                            .flatten()
                    })
            }
            .ok_or_else(|| AutomationError::NotFound(id.into()))?;

            let mut slugs: HashSet<String> = g
                .skills
                .iter()
                .filter(|s| s.owner_id == owner && !s.slug.is_empty())
                .map(|s| s.slug.clone())
                .collect();
            if self.include_builtins {
                for b in super::builtin_skills::catalog(owner) {
                    slugs.insert(b.slug);
                }
            }
            (source, slugs)
        };
        let mut copy = source;
        copy.id = format!("skill-{}", rand::rng().random::<u64>());
        let base_name = copy.name.strip_suffix("（副本）").unwrap_or(&copy.name);
        copy.name = format!("{base_name}（副本）");
        if let Some(en) = copy.name_en.take() {
            let base_en = en.strip_suffix(" (Copy)").unwrap_or(&en);
            copy.name_en = Some(format!("{base_en} (Copy)"));
        }
        if !copy.slug.is_empty() {
            let base_slug = strip_custom_slug_suffix(&copy.slug);
            let mut candidate = format!("{base_slug}-custom");
            let mut suffix = 2u32;
            while existing_slugs.contains(&candidate) {
                candidate = format!("{base_slug}-custom-{suffix}");
                suffix += 1;
            }
            copy.slug = candidate;
        }
        copy.source = super::types::SkillSource::Import;
        copy.version = 1;
        copy.enabled = true;
        copy.owner_id = owner.to_string();
        self.upsert_skill(&copy)?;
        Ok(copy)
    }

    // ---- MCP connections ----

    pub fn list_mcps(&self, owner: &str) -> Vec<McpConnection> {
        self.inner
            .read()
            .mcps
            .iter()
            .filter(|m| m.owner_id == owner)
            .cloned()
            .collect()
    }

    /// All connections regardless of owner — used only by the Agent's tool
    /// router to advertise tool names (dispatch still enforces owner scope).
    pub fn all_mcps(&self) -> Vec<McpConnection> {
        self.inner.read().mcps.clone()
    }

    pub fn upsert_mcp(&self, mcp: &McpConnection) -> Result<(), AutomationError> {
        if mcp.name.trim().is_empty() {
            return Err(AutomationError::Invalid("mcp name is required".into()));
        }
        if mcp.url.trim().is_empty() {
            return Err(AutomationError::Invalid("mcp url is required".into()));
        }
        let mut g = self.inner.write();
        if let Some(existing) = g.mcps.iter().find(|item| item.id == mcp.id) {
            if existing.owner_id != mcp.owner_id { return Err(AutomationError::Invalid("MCP owner mismatch".into())); }
            if existing.url != mcp.url || existing.auth != mcp.auth { g.mcp_creds.remove(&mcp.id); }
        }
        if let Some(existing) = g.mcps.iter_mut().find(|m| m.id == mcp.id) {
            *existing = mcp.clone();
        } else {
            g.mcps.push(mcp.clone());
        }
        // Retain any session credential the caller provided.
        if !mcp.credential.expose().is_empty() {
            g.mcp_creds.insert(mcp.id.clone(), mcp.credential.clone());
        }
        self.save_locked(&g)
    }

    pub fn refresh_discovery(&self, conn: &McpConnection, specs: &[crate::agent::types::ToolSpec]) -> Result<(), AutomationError> {
        let mut guard = self.inner.write();
        let Some(saved) = guard.mcps.iter_mut().find(|saved| saved.id == conn.id && saved.owner_id == conn.owner_id && saved.url == conn.url && saved.auth == conn.auth) else { return Ok(()); };
        saved.discovered_tools = specs.iter().map(|spec| spec.name.clone()).collect();
        saved.discovered_specs = specs.to_vec();
        saved.status = super::McpStatus::Connected;
        self.save_locked(&guard)
    }

    pub fn delete_mcp(&self, owner: &str, id: &str) -> Result<(), AutomationError> {
        let mut g = self.inner.write();
        let pos = g
            .mcps
            .iter()
            .position(|m| m.id == id && m.owner_id == owner)
            .ok_or_else(|| AutomationError::NotFound(id.into()))?;
        g.mcps.remove(pos);
        g.mcp_creds.remove(id);
        self.save_locked(&g)
    }

    /// Session-only credential for an MCP connection. Returns `None` if the
    /// owner never supplied one this session (or the connection is unknown).
    pub fn mcp_credential_for(&self, conn: &McpConnection) -> Option<ApiCredential> {
        let guard = self.inner.read();
        guard.mcps.iter().find(|saved| saved.owner_id == conn.owner_id && saved.id == conn.id && saved.url == conn.url && saved.auth == conn.auth)?;
        guard.mcp_creds.get(&conn.id).cloned()
    }

    pub fn mcp_credential(&self, owner: &str, id: &str) -> Option<ApiCredential> {
        let g = self.inner.read();
        let owned = g.mcps.iter().any(|m| m.id == id && m.owner_id == owner);
        if !owned {
            return None;
        }
        g.mcp_creds.get(id).cloned()
    }

    /// Sets the session credential for a connection. Never persisted.
    pub fn set_mcp_credential(
        &self,
        owner: &str,
        id: &str,
        credential: ApiCredential,
    ) -> Result<(), AutomationError> {
        let mut g = self.inner.write();
        if !g.mcps.iter().any(|m| m.id == id && m.owner_id == owner) {
            return Err(AutomationError::NotFound(id.into()));
        }
        g.mcp_creds.insert(id.into(), credential);
        Ok(())
    }

    // ---- persistence ----

    fn save_locked(&self, g: &StoreInner) -> Result<(), AutomationError> {
        let shape = DiskShape {
            tasks: g.tasks.clone(),
            skills: g.skills.clone(),
            mcps: g.mcps.clone(),
            disabled_builtins: g.disabled_builtins.clone(),
        };
        write_json(&self.dir, &self.dir.join(TASKS_FILE), &shape.tasks).map_err(to_storage)?;
        write_json(&self.dir, &self.dir.join(SKILLS_FILE), &shape.skills).map_err(to_storage)?;
        write_json(&self.dir, &self.dir.join(MCPS_FILE), &shape.mcps).map_err(to_storage)?;
        if self.include_builtins || !shape.disabled_builtins.is_empty() {
            write_json_value(
                &self.dir,
                &self.dir.join(BUILTIN_PREFS_FILE),
                &shape.disabled_builtins,
            )
            .map_err(to_storage)?;
        }
        Ok(())
    }
}

fn is_reserved_builtin_id(id: &str) -> bool {
    id.starts_with("builtin-") || super::builtin_skills::is_builtin_id(id)
}

fn is_reserved_builtin_skill(skill: &Skill) -> bool {
    skill.is_builtin() || is_reserved_builtin_id(&skill.id)
}

/// Strip a trailing `-custom` or `-custom-<digits>` suffix so repeated
/// duplication produces `<base>-custom`, `<base>-custom-2`, etc.
fn strip_custom_slug_suffix(slug: &str) -> &str {
    if let Some((prefix, tail)) = slug.rsplit_once("-custom-") {
        if !prefix.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return prefix;
        }
    }
    slug.strip_suffix("-custom").filter(|p| !p.is_empty()).unwrap_or(slug)
}

fn to_storage(e: std::io::Error) -> AutomationError {
    AutomationError::Storage(e.to_string())
}

fn load_shape(dir: &Path) -> DiskShape {
    DiskShape {
        tasks: read_json(&dir.join(TASKS_FILE)),
        skills: read_json(&dir.join(SKILLS_FILE)),
        mcps: read_json(&dir.join(MCPS_FILE)),
        disabled_builtins: read_json_value(&dir.join(BUILTIN_PREFS_FILE)),
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn read_json_value<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(dir: &Path, path: &Path, entries: &[T]) -> std::io::Result<()> {
    write_json_value(dir, path, &entries)
}

fn write_json_value<T: Serialize>(dir: &Path, path: &Path, value: &T) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

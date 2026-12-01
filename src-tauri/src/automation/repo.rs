//! AutomationStore — JSON persistence + owner isolation for tasks / skills /
//! MCP connections. Mirrors `db/history.rs`: pure `&Path` dir, unit-testable
//! with a temp dir, best-effort reads (missing/unparseable file → empty).

use super::types::{AutomationError, McpConnection, ScheduledTask, Skill};
use crate::agent::ApiCredential;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const TASKS_FILE: &str = "tasks.json";
const SKILLS_FILE: &str = "skills.json";
const MCPS_FILE: &str = "mcps.json";

/// In-memory store. Reads are synchronous and cheap; the whole store is guarded
/// by one write lock, consistent with the small scale of this data.
pub struct AutomationStore {
    dir: PathBuf,
    pub runs: super::runs::TaskRuns,
    inner: RwLock<StoreInner>,
}

#[derive(Default)]
struct StoreInner {
    tasks: Vec<ScheduledTask>,
    skills: Vec<Skill>,
    mcps: Vec<McpConnection>,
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
}

impl AutomationStore {
    /// Opens (or creates on first write) a store rooted at `dir`.
    pub fn open(dir: &Path) -> Self {
        let disk = load_shape(dir);
        Self {
            dir: dir.to_path_buf(),
            runs: super::runs::TaskRuns::open(dir),
            inner: RwLock::new(StoreInner {
                tasks: disk.tasks,
                skills: disk.skills,
                mcps: disk.mcps,
                mcp_creds: HashMap::new(),
            }),
        }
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
        let mut seen = std::collections::HashSet::new();
        guard.skills.iter().rev().filter(|skill| skill.owner_id == owner && seen.insert(&skill.id)).cloned().collect()
    }

    pub fn selected_skill(&self, owner: &str, target: &str, reference: &str) -> Option<Skill> {
        let guard = self.inner.read();
        let (id, version) = reference.rsplit_once("@v").and_then(|(id, version)| Some((id, Some(version.parse::<u32>().ok()?)))).unwrap_or((reference, None));
        let applies = |skill: &Skill| skill.scope == super::SkillScope::Global || (!target.is_empty() && skill.target_ref.as_deref() == Some(target));
        let latest = guard.skills.iter().rev().find(|skill| skill.owner_id == owner && skill.id == id)?;
        if !latest.enabled || !applies(latest) { return None; }
        if let Some(version) = version {
            return guard.skills.iter().find(|skill| skill.id == id && skill.owner_id == owner && skill.version == version && applies(skill)).cloned();
        }
        Some(latest.clone())
    }

    pub fn rollback_skill(&self, owner: &str, id: &str, expected: u32) -> Result<(), AutomationError> {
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
        let skill = g
            .skills
            .iter_mut().rev()
            .find(|s| s.id == id && s.owner_id == owner)
            .ok_or_else(|| AutomationError::NotFound(id.into()))?;
        skill.enabled = enabled;
        self.save_locked(&g)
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
        };
        write_json(&self.dir, &self.dir.join(TASKS_FILE), &shape.tasks).map_err(to_storage)?;
        write_json(&self.dir, &self.dir.join(SKILLS_FILE), &shape.skills).map_err(to_storage)?;
        write_json(&self.dir, &self.dir.join(MCPS_FILE), &shape.mcps).map_err(to_storage)?;
        Ok(())
    }
}

fn to_storage(e: std::io::Error) -> AutomationError {
    AutomationError::Storage(e.to_string())
}

fn load_shape(dir: &Path) -> DiskShape {
    DiskShape {
        tasks: read_json(&dir.join(TASKS_FILE)),
        skills: read_json(&dir.join(SKILLS_FILE)),
        mcps: read_json(&dir.join(MCPS_FILE)),
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(dir: &Path, path: &Path, entries: &[T]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

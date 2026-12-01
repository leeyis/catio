use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::dispatcher::{TaskRunInfo, TaskRunStatus};
use super::{should_fire, ScheduledTask};

#[derive(Clone, Serialize, Deserialize)]
struct Slot {
    fired: DateTime<Utc>,
    info: TaskRunInfo,
}

type Slots = HashMap<String, Slot>;

pub struct TaskRuns {
    path: PathBuf,
    slots: Mutex<Result<Slots, String>>,
}

impl TaskRuns {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join("task-runs.json");
        let slots = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Slots>(&bytes).map_err(|err| err.to_string()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Slots::new()),
            Err(err) => Err(err.to_string()),
        };
        Self {
            path,
            slots: Mutex::new(slots),
        }
    }

    fn save(&self, slots: &Slots) -> Result<(), String> {
        let dir = self.path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|err| err.to_string())?;
        serde_json::to_writer(&mut file, slots).map_err(|err| err.to_string())?;
        file.flush()
            .and_then(|_| file.as_file().sync_all())
            .map_err(|err| err.to_string())?;
        file.persist(&self.path).map_err(|err| err.to_string())?;
        Ok(())
    }

    pub fn claim(&self, task: &ScheduledTask, now: DateTime<Utc>) -> Result<bool, String> {
        let mut guard = self.slots.lock();
        let slots = guard.as_mut().map_err(|err| err.clone())?;
        let previous = slots.get(&task.id);
        if previous.is_some_and(|slot| {
            matches!(
                slot.info.status,
                TaskRunStatus::Unknown | TaskRunStatus::Running
            )
        }) || !should_fire(task, previous.map(|slot| slot.fired), now)
        {
            return Ok(false);
        }
        let mut next = slots.clone();
        next.insert(
            task.id.clone(),
            Slot {
                fired: now,
                info: TaskRunInfo {
                    task_id: task.id.clone(),
                    status: TaskRunStatus::Running,
                    summary: String::new(),
                    at: now.to_rfc3339(),
                },
            },
        );
        self.save(&next)?;
        *slots = next;
        Ok(true)
    }

    pub fn finish(&self, info: &TaskRunInfo) -> Result<(), String> {
        let mut guard = self.slots.lock();
        let slots = guard.as_mut().map_err(|err| err.clone())?;
        if !slots.contains_key(&info.task_id) {
            return Ok(());
        }
        let mut next = slots.clone();
        next.get_mut(&info.task_id).unwrap().info = info.clone();
        self.save(&next)?;
        *slots = next;
        Ok(())
    }

    pub fn forget(&self, id: &str) -> Result<(), String> {
        let mut guard = self.slots.lock();
        let slots = guard.as_mut().map_err(|err| err.clone())?;
        if !slots.contains_key(id) {
            return Ok(());
        }
        let mut next = slots.clone();
        next.remove(id);
        self.save(&next)?;
        *slots = next;
        Ok(())
    }

    pub fn previous(&self) -> Result<HashMap<String, TaskRunInfo>, String> {
        let guard = self.slots.lock();
        Ok(guard
            .as_ref()
            .map_err(Clone::clone)?
            .iter()
            .map(|(id, slot)| {
                let mut info = slot.info.clone();
                if info.status == TaskRunStatus::Running {
                    info.status = TaskRunStatus::Unknown;
                    info.summary = "上次退出前未收到回执".into();
                }
                (id.clone(), info)
            })
            .collect())
    }
}

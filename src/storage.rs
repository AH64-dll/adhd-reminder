use crate::core::{
    system_local_date_ymd, Phase, Prompt, Settings, State, Task, TaskScope, STATE_VERSION,
};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const MAX_STATE_BYTES: u64 = 128 * 1024;

#[derive(Deserialize)]
enum PhaseV1 {
    Entry(#[allow(dead_code)] serde_json::Value),
    Waiting { due: i64 },
    Pending,
}

#[derive(Deserialize)]
struct StateV1 {
    version: u32,
    goal: Option<String>,
    draft: String,
    settings: Settings,
    phase: PhaseV1,
    position: Option<(i32, i32)>,
}

fn migrate_v1_to_v2(v1: StateV1, now: i64, today: &str) -> io::Result<State> {
    if v1.version != 1 {
        return Err(io::Error::other("Invalid v1 state version"));
    }
    v1.settings.validate().map_err(io::Error::other)?;
    let mut state = State {
        version: STATE_VERSION,
        next_task_id: 1,
        tasks: Vec::new(),
        focused_task_id: None,
        last_daily_reset: today.to_owned(),
        draft: v1.draft,
        settings: v1.settings,
        phase: Phase::Idle(Prompt::Initial),
        position: v1.position,
    };
    if let Some(goal) = v1.goal {
        let trimmed = goal.trim();
        if !trimmed.is_empty() {
            state.tasks.push(Task {
                id: 1,
                text: trimmed.to_owned(),
                scope: TaskScope::AllTime,
                done: false,
                created_at: now,
            });
            state.next_task_id = 2;
            state.focused_task_id = Some(1);
            state.phase = match v1.phase {
                PhaseV1::Waiting { due } => Phase::Waiting { due },
                PhaseV1::Pending | PhaseV1::Entry(_) => Phase::Pending,
            };
        }
    }
    state.normalize(today);
    state.validate().map_err(io::Error::other)?;
    Ok(state)
}

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { dir })
    }

    pub fn load(&self) -> (State, Option<String>) {
        let now = crate::ipc::now();
        let today = system_local_date_ymd();
        let primary = self.dir.join("state.json");
        match read_state(&primary, now, &today) {
            Ok((s, _migrated)) => (s, None),
            Err(err) => {
                if let Ok((s, _)) = read_state(&self.dir.join("state.backup.json"), now, &today) {
                    (
                        s,
                        Some("Recovered your tasks from the last saved backup.".into()),
                    )
                } else if err.kind() == io::ErrorKind::NotFound {
                    let s = State {
                        last_daily_reset: today,
                        ..Default::default()
                    };
                    (s, None)
                } else {
                    let s = State {
                        last_daily_reset: today,
                        ..Default::default()
                    };
                    (s, Some("Saved data could not be read. A new session is ready; the old files have been preserved.".into()))
                }
            }
        }
    }

    pub fn save(&self, state: &State) -> io::Result<()> {
        state.validate().map_err(io::Error::other)?;
        let now = crate::ipc::now();
        let today = system_local_date_ymd();
        // Preserve only a known-valid predecessor, never rotate corruption into the backup.
        let primary = self.dir.join("state.json");
        if let Ok((old, migrated)) = read_state(&primary, now, &today) {
            if migrated {
                let v1_backup = self.dir.join("state.v1.backup.json");
                if !v1_backup.exists() {
                    let _ = fs::copy(&primary, v1_backup);
                }
            } else {
                atomic_write(
                    &self.dir.join("state.backup.json"),
                    &serde_json::to_vec(&old)?,
                )?;
            }
        } else if primary.exists() {
            fs::copy(&primary, self.dir.join("state.corrupt.json"))?;
        }
        atomic_write(&primary, &serde_json::to_vec_pretty(state)?)
    }

    pub fn log(&self, message: &str) {
        let path = self.dir.join("diagnostic.log");
        if fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
            let _ = fs::remove_file(self.dir.join("diagnostic.previous.log"));
            let _ = fs::rename(&path, self.dir.join("diagnostic.previous.log"));
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{} {message}", crate::ipc::now());
        }
    }
}

fn read_state(path: &Path, now: i64, today: &str) -> io::Result<(State, bool)> {
    if fs::metadata(path)?.len() > MAX_STATE_BYTES {
        return Err(io::Error::other("State file is too large"));
    }
    let raw = fs::read(path)?;
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    let version = value.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    match version {
        1 => {
            let v1: StateV1 = serde_json::from_value(value)?;
            Ok((migrate_v1_to_v2(v1, now, today)?, true))
        }
        v if v == u64::from(STATE_VERSION) => {
            let mut state: State = serde_json::from_value(value)?;
            state.normalize(today);
            state.validate().map_err(io::Error::other)?;
            Ok((state, false))
        }
        _ => Err(io::Error::other("Unsupported state version")),
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent directory"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    #[cfg(windows)]
    {
        let mut pending = temp;
        for attempt in 0..5 {
            match pending.persist(path) {
                Ok(_) => return Ok(()),
                Err(err) if err.error.kind() == io::ErrorKind::PermissionDenied && attempt < 4 => {
                    pending = err.file;
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(err) => return Err(err.error),
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        temp.persist(path).map_err(|e| e.error)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_round_trip_and_backup_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned()).unwrap();
        let mut s = State::default();
        s.add_task(TaskScope::Daily, "First", 10, 60).unwrap();
        store.save(&s).unwrap();
        s.add_task(TaskScope::AllTime, "Second", 11, 60).unwrap();
        store.save(&s).unwrap();
        assert_eq!(store.load().0.tasks.len(), 2);

        fs::write(dir.path().join("state.json"), b"broken").unwrap();
        let (recovered, warning) = store.load();
        assert_eq!(recovered.tasks.len(), 1);
        assert_eq!(recovered.tasks[0].text, "First");
        assert!(warning.is_some());
        store.save(&recovered).unwrap();
        assert_eq!(
            fs::read(dir.path().join("state.corrupt.json")).unwrap(),
            b"broken"
        );
    }

    #[test]
    fn migrates_v1_state_with_active_goal_and_preserves_v1_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned()).unwrap();
        let v1 = serde_json::json!({
            "version": 1,
            "goal": "Finish chapter 3",
            "draft": "",
            "settings": {
                "random": false,
                "min_minutes": 20,
                "max_minutes": 30,
                "fixed_minutes": 15,
                "serious": true
            },
            "phase": { "Waiting": { "due": 123456 } },
            "position": [100, 200]
        });
        fs::write(
            dir.path().join("state.json"),
            serde_json::to_vec(&v1).unwrap(),
        )
        .unwrap();

        let (migrated, warning) = store.load();
        assert!(warning.is_none());
        assert_eq!(migrated.version, STATE_VERSION);
        assert_eq!(migrated.tasks.len(), 1);
        assert_eq!(migrated.tasks[0].text, "Finish chapter 3");
        assert_eq!(migrated.tasks[0].scope, TaskScope::AllTime);
        assert_eq!(migrated.focused_task_id, Some(1));
        assert_eq!(migrated.phase, Phase::Waiting { due: 123456 });
        assert_eq!(migrated.settings.fixed_minutes, 15);
        assert!(migrated.settings.serious);
        assert_eq!(migrated.position, Some((100, 200)));

        store.save(&migrated).unwrap();
        assert!(dir.path().join("state.v1.backup.json").exists());
    }

    #[test]
    fn rejects_future_state_version() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned()).unwrap();
        fs::write(dir.path().join("state.json"), br#"{"version": 99}"#).unwrap();
        let (loaded, warning) = store.load();
        assert!(loaded.tasks.is_empty());
        assert!(warning.is_some());
    }

    #[test]
    fn unwritable_store_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned()).unwrap();
        fs::create_dir(dir.path().join("state.json")).unwrap();
        assert!(store.save(&State::default()).is_err());
    }
}

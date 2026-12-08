use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const STATE_VERSION: u32 = 2;
pub const MAX_TASKS: usize = 200;
pub const MAX_TASK_TEXT_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub random: bool,
    pub min_minutes: u32,
    pub max_minutes: u32,
    pub fixed_minutes: u32,
    pub serious: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            random: true,
            min_minutes: 20,
            max_minutes: 30,
            fixed_minutes: 25,
            serious: false,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=1440).contains(&self.min_minutes)
            || !(1..=1440).contains(&self.max_minutes)
            || !(1..=1440).contains(&self.fixed_minutes)
        {
            return Err("Choose whole minutes between 1 and 1440.");
        }
        if self.min_minutes > self.max_minutes {
            return Err("The earliest reminder must not be later than the latest.");
        }
        Ok(())
    }

    pub fn interval_seconds(&self) -> i64 {
        let minutes = if self.random {
            rand::random_range(self.min_minutes..=self.max_minutes)
        } else {
            self.fixed_minutes
        };
        i64::from(minutes) * 60
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskScope {
    Daily,
    AllTime,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub text: String,
    pub scope: TaskScope,
    pub done: bool,
    pub created_at: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Prompt {
    #[default]
    Initial,
    AllDone,
}

impl Prompt {
    pub fn text(self) -> &'static str {
        match self {
            Self::Initial => "What are you focusing on?",
            Self::AllDone => "All done for now.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Idle(Prompt),
    Waiting { due: i64 },
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub next_task_id: u64,
    pub tasks: Vec<Task>,
    pub focused_task_id: Option<u64>,
    pub last_daily_reset: String,
    pub draft: String,
    pub settings: Settings,
    pub phase: Phase,
    pub position: Option<(i32, i32)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            next_task_id: 1,
            tasks: Vec::new(),
            focused_task_id: None,
            last_daily_reset: String::new(),
            draft: String::new(),
            settings: Settings::default(),
            phase: Phase::Idle(Prompt::Initial),
            position: None,
        }
    }
}

/// Returns the current local calendar date as `"YYYY-MM-DD"` using OS primitives
/// (zero extra date/timezone crates).
pub fn system_local_date_ymd() -> String {
    #[cfg(unix)]
    {
        let now = crate::ipc::now() as libc::time_t;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
        // SAFETY: `localtime_r` writes into our stack-allocated `tm` and is thread-safe.
        let ptr = unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) };
        if ptr.is_null() {
            return "1970-01-01".to_owned();
        }
        let tm = unsafe { tm.assume_init() };
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st = std::mem::MaybeUninit::<SYSTEMTIME>::zeroed();
        // SAFETY: `GetLocalTime` initializes `st` with the current local system time.
        unsafe { GetLocalTime(st.as_mut_ptr()) };
        let st = unsafe { st.assume_init() };
        format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
    }

    #[cfg(not(any(unix, windows)))]
    {
        "1970-01-01".to_owned()
    }
}

pub fn is_valid_ymd(date: &str) -> bool {
    let b = date.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

impl State {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != STATE_VERSION {
            return Err("Unsupported state version.");
        }
        self.settings.validate()?;
        if self.tasks.len() > MAX_TASKS {
            return Err("Too many saved tasks.");
        }
        if self.draft.chars().count() > MAX_TASK_TEXT_CHARS {
            return Err("Invalid saved draft.");
        }
        if !self.last_daily_reset.is_empty() && !is_valid_ymd(&self.last_daily_reset) {
            return Err("Invalid saved reset date.");
        }
        let mut seen = HashSet::with_capacity(self.tasks.len());
        let mut max_id = 0u64;
        for task in &self.tasks {
            if task.id == 0 || !seen.insert(task.id) {
                return Err("Invalid task identifier.");
            }
            if task.text.trim().is_empty() || task.text.chars().count() > MAX_TASK_TEXT_CHARS {
                return Err("Invalid saved task.");
            }
            max_id = max_id.max(task.id);
        }
        if self.next_task_id <= max_id {
            return Err("Invalid task ID counter.");
        }
        if let Some(focus_id) = self.focused_task_id {
            let valid_focus = self.tasks.iter().any(|t| t.id == focus_id && !t.done);
            if !valid_focus {
                return Err("Invalid focused task.");
            }
        }
        let has_active = self.has_active_tasks();
        if matches!(self.phase, Phase::Idle(_)) == has_active {
            return Err("Inconsistent reminder phase.");
        }
        Ok(())
    }

    /// Normalizes loaded or migrated state to satisfy all invariants without losing valid tasks.
    pub fn normalize(&mut self, today: &str) {
        self.version = STATE_VERSION;
        if self.draft.chars().count() > MAX_TASK_TEXT_CHARS {
            self.draft = self.draft.chars().take(MAX_TASK_TEXT_CHARS).collect();
        }
        if !is_valid_ymd(&self.last_daily_reset) && is_valid_ymd(today) {
            self.last_daily_reset = today.to_owned();
        }
        self.tasks.retain(|t| !t.text.trim().is_empty());
        if self.tasks.len() > MAX_TASKS {
            self.tasks.truncate(MAX_TASKS);
        }
        let mut seen = HashSet::with_capacity(self.tasks.len());
        let mut max_id = self
            .tasks
            .iter()
            .map(|t| t.id)
            .max()
            .unwrap_or(0)
            .max(self.next_task_id.saturating_sub(1));
        for task in &mut self.tasks {
            let trimmed = task.text.trim();
            if trimmed.len() != task.text.len() || trimmed.chars().count() > MAX_TASK_TEXT_CHARS {
                task.text = trimmed.chars().take(MAX_TASK_TEXT_CHARS).collect();
            }
            if task.id == 0 || !seen.insert(task.id) {
                max_id = max_id.saturating_add(1);
                task.id = max_id;
                seen.insert(task.id);
            }
        }
        self.next_task_id = self.next_task_id.max(max_id.saturating_add(1)).max(1);
        if let Some(focus_id) = self.focused_task_id {
            if !self.tasks.iter().any(|t| t.id == focus_id && !t.done) {
                self.focused_task_id = None;
            }
        }
        if self.has_active_tasks() {
            if matches!(self.phase, Phase::Idle(_)) {
                self.phase = Phase::Pending;
            }
        } else if !matches!(self.phase, Phase::Idle(_)) {
            self.phase = Phase::Idle(Prompt::Initial);
        }
    }

    pub fn has_active_tasks(&self) -> bool {
        self.tasks.iter().any(|t| !t.done)
    }

    pub fn active_count(&self) -> usize {
        self.tasks.iter().filter(|t| !t.done).count()
    }

    pub fn remaining_count(&self, scope: TaskScope) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.scope == scope && !t.done)
            .count()
    }

    pub fn completed_count(&self, scope: TaskScope) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.scope == scope && t.done)
            .count()
    }

    /// Returns the currently focused undone task, or falls back to the first undone Daily task,
    /// then the first undone All-time task.
    pub fn check_in_task(&self) -> Option<&Task> {
        if let Some(id) = self.focused_task_id {
            if let Some(task) = self.tasks.iter().find(|t| t.id == id && !t.done) {
                return Some(task);
            }
        }
        self.tasks
            .iter()
            .find(|t| t.scope == TaskScope::Daily && !t.done)
            .or_else(|| self.tasks.iter().find(|t| !t.done))
    }

    pub fn add_task(
        &mut self,
        scope: TaskScope,
        text: &str,
        now: i64,
        interval: i64,
    ) -> Result<u64, &'static str> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Write a task first.");
        }
        if trimmed.chars().count() > MAX_TASK_TEXT_CHARS {
            return Err("Keep each task under 240 characters.");
        }
        if self.tasks.len() >= MAX_TASKS {
            return Err("You have reached the 200-task limit. Clear some done tasks first.");
        }
        let id = self.next_task_id.max(1);
        self.next_task_id = id.saturating_add(1);
        let was_idle = matches!(self.phase, Phase::Idle(_));
        self.tasks.push(Task {
            id,
            text: trimmed.to_owned(),
            scope,
            done: false,
            created_at: now,
        });
        if self.focused_task_id.is_none() {
            self.focused_task_id = Some(id);
        }
        self.draft.clear();
        if was_idle {
            // Stay Waiting (not Pending) while the user is actively adding tasks in the open window.
            self.phase = Phase::Waiting {
                due: now.saturating_add(interval.max(1)),
            };
        }
        Ok(id)
    }

    pub fn toggle_task(&mut self, id: u64, now: i64, interval: i64) -> bool {
        let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        task.done = !task.done;
        let now_done = task.done;
        if now_done && self.focused_task_id == Some(id) {
            self.focused_task_id = None;
        }
        self.sync_phase_after_mutation(now_done, now, interval);
        true
    }

    pub fn complete_check_in_task(&mut self, now: i64, interval: i64) -> bool {
        let Some(id) = self.check_in_task().map(|t| t.id) else {
            return false;
        };
        if !self.toggle_task(id, now, interval) {
            return false;
        }
        // After answering a check-in, leave Pending so the user can calmly review their list.
        if self.has_active_tasks() {
            self.phase = Phase::Waiting {
                due: now.saturating_add(interval.max(1)),
            };
        }
        true
    }

    pub fn delete_task(&mut self, id: u64, now: i64, interval: i64) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id != id);
        if self.tasks.len() == before {
            return false;
        }
        if self.focused_task_id == Some(id) {
            self.focused_task_id = None;
        }
        self.sync_phase_after_mutation(false, now, interval);
        true
    }

    pub fn toggle_focus(&mut self, id: u64) -> bool {
        let Some(task) = self.tasks.iter().find(|t| t.id == id) else {
            return false;
        };
        if task.done {
            return false;
        }
        if self.focused_task_id == Some(id) {
            self.focused_task_id = None;
        } else {
            self.focused_task_id = Some(id);
        }
        true
    }

    /// Clears completed one-off `AllTime` tasks only.
    /// Recurring `Daily` tasks are intentionally preserved so they uncheck each morning.
    pub fn clear_completed_all_time(&mut self) -> bool {
        let before = self.tasks.len();
        self.tasks
            .retain(|t| !(t.scope == TaskScope::AllTime && t.done));
        self.tasks.len() != before
    }

    fn sync_phase_after_mutation(&mut self, completed_task: bool, now: i64, interval: i64) {
        if self.has_active_tasks() {
            if matches!(self.phase, Phase::Idle(_)) {
                self.phase = Phase::Waiting {
                    due: now.saturating_add(interval.max(1)),
                };
            }
        } else {
            self.focused_task_id = None;
            self.phase = Phase::Idle(if completed_task {
                Prompt::AllDone
            } else {
                Prompt::Initial
            });
        }
    }

    /// Resets completed `Daily` tasks when the local calendar day moves forward.
    /// Returns `true` if state was modified (date updated or tasks unchecked).
    pub fn apply_daily_reset(&mut self, today: &str, now: i64, interval: i64) -> bool {
        if !is_valid_ymd(today) {
            return false;
        }
        if self.last_daily_reset.is_empty() {
            self.last_daily_reset = today.to_owned();
            return true;
        }
        if today <= self.last_daily_reset.as_str() {
            return false;
        }
        self.last_daily_reset = today.to_owned();
        let mut unchecked_any = false;
        for task in &mut self.tasks {
            if task.scope == TaskScope::Daily && task.done {
                task.done = false;
                unchecked_any = true;
            }
        }
        if unchecked_any && matches!(self.phase, Phase::Idle(_)) {
            self.phase = Phase::Waiting {
                due: now.saturating_add(interval.max(1)),
            };
        }
        true
    }

    pub fn reset(&mut self, now: i64, interval: i64) {
        if self.has_active_tasks() {
            self.phase = Phase::Waiting {
                due: now.saturating_add(interval.max(1)),
            };
        } else if !matches!(self.phase, Phase::Idle(_)) {
            self.phase = Phase::Idle(Prompt::Initial);
        }
    }

    pub fn due(&mut self, now: i64) -> bool {
        if matches!(self.phase, Phase::Waiting { due } if now >= due) {
            if self.has_active_tasks() {
                self.phase = Phase::Pending;
                true
            } else {
                self.phase = Phase::Idle(Prompt::Initial);
                false
            }
        } else {
            false
        }
    }

    /// Startup restoration: preserves a still-future `Waiting` deadline so restarting
    /// doesn't ambush the user unnecessarily, while surfacing overdue/pending check-ins once.
    pub fn restore(&mut self, now: i64) {
        if !self.has_active_tasks() {
            if !matches!(self.phase, Phase::Idle(_)) {
                self.phase = Phase::Idle(Prompt::Initial);
            }
            return;
        }
        match self.phase {
            Phase::Waiting { due } if due > now => {}
            _ => self.phase = Phase::Pending,
        }
    }

    /// Use both clocks: a backwards wall-clock adjustment must not postpone a reminder forever.
    /// Suspension/forward jumps are picked up by the persisted wall deadline instead.
    pub fn reconcile_clock(&mut self, previous_wall: i64, wall: i64, elapsed: i64) {
        if let Phase::Waiting { ref mut due } = self.phase {
            let expected = previous_wall.saturating_add(elapsed);
            if wall < expected.saturating_sub(2) {
                *due = due.saturating_sub(expected.saturating_sub(wall));
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Desktop {
    pub locked: bool,
    pub fullscreen: bool,
    pub reliable_fullscreen: bool,
    pub description: String,
}

pub fn may_remind(settings: &Settings, desktop: &Desktop) -> bool {
    !desktop.locked && (settings.serious || !desktop.fullscreen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_add_hide_due_and_complete_all() {
        let mut s = State::default();
        assert!(s.add_task(TaskScope::Daily, "   ", 100, 60).is_err());

        let id1 = s
            .add_task(TaskScope::Daily, "  Take meds  ", 100, 10)
            .unwrap();
        let id2 = s.add_task(TaskScope::AllTime, "Ship v2", 101, 10).unwrap();
        assert_eq!(s.phase, Phase::Waiting { due: 110 });
        assert_eq!(s.focused_task_id, Some(id1));
        assert_eq!(
            s.check_in_task().map(|t| t.text.as_str()),
            Some("Take meds")
        );

        assert!(!s.due(109));
        assert!(s.due(110));
        assert_eq!(s.phase, Phase::Pending);
        assert!(!s.due(999));

        // Completing the check-in task clears focus, falls back to id2, and returns to Waiting
        assert!(s.complete_check_in_task(200, 30));
        assert_eq!(s.focused_task_id, None);
        assert_eq!(s.check_in_task().map(|t| t.id), Some(id2));
        assert_eq!(s.phase, Phase::Waiting { due: 230 });

        // Completing the last undone task transitions to Idle(AllDone)
        assert!(s.toggle_task(id2, 205, 30));
        assert_eq!(s.phase, Phase::Idle(Prompt::AllDone));
        assert!(!s.due(i64::MAX));
        s.validate().unwrap();

        // Unchecking a task returns to Waiting (not Pending)
        assert!(s.toggle_task(id2, 210, 30));
        assert_eq!(s.phase, Phase::Waiting { due: 240 });
        s.validate().unwrap();
    }

    #[test]
    fn deleting_last_active_task_goes_idle_initial() {
        let mut s = State::default();
        let id = s.add_task(TaskScope::AllTime, "Temp task", 10, 60).unwrap();
        assert!(s.delete_task(id, 15, 60));
        assert_eq!(s.phase, Phase::Idle(Prompt::Initial));
        assert_eq!(s.focused_task_id, None);
        s.validate().unwrap();
    }

    #[test]
    fn clear_completed_preserves_daily_habits() {
        let mut s = State::default();
        let d_id = s.add_task(TaskScope::Daily, "Hydrate", 10, 60).unwrap();
        let a_id = s
            .add_task(TaskScope::AllTime, "Send invoice", 11, 60)
            .unwrap();
        s.toggle_task(d_id, 12, 60);
        s.toggle_task(a_id, 13, 60);

        assert!(s.clear_completed_all_time());
        assert_eq!(s.tasks.len(), 1);
        assert_eq!(s.tasks[0].id, d_id);
        assert!(s.tasks[0].done);
        // Second call is a no-op
        assert!(!s.clear_completed_all_time());
        s.validate().unwrap();
    }

    #[test]
    fn daily_reset_unchecks_only_daily_and_guards_clock_rollback() {
        let mut s = State {
            last_daily_reset: "2026-12-08".into(),
            ..Default::default()
        };
        let d_id = s.add_task(TaskScope::Daily, "Stretch", 100, 60).unwrap();
        let a_id = s
            .add_task(TaskScope::AllTime, "File taxes", 101, 60)
            .unwrap();
        s.toggle_task(d_id, 102, 60);
        s.toggle_task(a_id, 103, 60);
        assert_eq!(s.phase, Phase::Idle(Prompt::AllDone));

        // Same day -> no-op
        assert!(!s.apply_daily_reset("2026-12-08", 200, 1200));
        // Clock rollback -> no-op
        assert!(!s.apply_daily_reset("2026-12-07", 200, 1200));

        // Next day -> unchecks Daily, leaves AllTime done, re-arms Waiting
        assert!(s.apply_daily_reset("2026-12-09", 500, 1200));
        assert_eq!(s.last_daily_reset, "2026-12-09");
        assert!(!s.tasks.iter().find(|t| t.id == d_id).unwrap().done);
        assert!(s.tasks.iter().find(|t| t.id == a_id).unwrap().done);
        assert_eq!(s.phase, Phase::Waiting { due: 1700 });
        s.validate().unwrap();
    }

    #[test]
    fn random_bounds_and_fixed_interval() {
        let mut settings = Settings::default();
        for _ in 0..1000 {
            assert!((1200..=1800).contains(&settings.interval_seconds()));
        }
        settings.random = false;
        settings.fixed_minutes = 7;
        assert_eq!(settings.interval_seconds(), 420);
        settings.fixed_minutes = 0;
        assert!(settings.validate().is_err());
        settings.fixed_minutes = 5;
        settings.min_minutes = 40;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn modes_lock_and_pending_are_independent() {
        let mut s = State::default();
        s.add_task(TaskScope::Daily, "Work", 0, 10).unwrap();
        s.due(10000);
        let d = Desktop {
            locked: false,
            fullscreen: true,
            ..Default::default()
        };
        assert!(!may_remind(&s.settings, &d));
        assert_eq!(s.phase, Phase::Pending);
        s.settings.serious = true;
        assert!(may_remind(&s.settings, &d));
        assert!(!may_remind(&s.settings, &Desktop { locked: true, ..d }));
    }

    #[test]
    fn restore_preserves_future_waiting_and_surfaces_overdue() {
        let mut s = State::default();
        let id = s.add_task(TaskScope::AllTime, "Work", 1000, 60).unwrap();
        s.reconcile_clock(1000, 500, 10);
        assert_eq!(s.phase, Phase::Waiting { due: 550 });
        assert!(s.due(550));

        // Future deadline survives restart
        s.reset(100, 100);
        s.restore(150);
        assert_eq!(s.phase, Phase::Waiting { due: 200 });

        // Overdue deadline becomes Pending once
        s.restore(250);
        assert_eq!(s.phase, Phase::Pending);

        s.toggle_task(id, 260, 100);
        s.restore(270);
        assert_eq!(s.phase, Phase::Idle(Prompt::AllDone));
    }

    #[test]
    fn normalize_repairs_broken_invariants() {
        let mut s = State {
            version: 2,
            next_task_id: 1,
            tasks: vec![
                Task {
                    id: 1,
                    text: "  Valid  ".into(),
                    scope: TaskScope::Daily,
                    done: false,
                    created_at: 0,
                },
                Task {
                    id: 1,
                    text: "Duplicate ID".into(),
                    scope: TaskScope::AllTime,
                    done: false,
                    created_at: 0,
                },
                Task {
                    id: 9,
                    text: "   ".into(),
                    scope: TaskScope::Daily,
                    done: false,
                    created_at: 0,
                },
            ],
            focused_task_id: Some(999),
            last_daily_reset: "bad-date".into(),
            draft: "x".repeat(300),
            settings: Settings::default(),
            phase: Phase::Idle(Prompt::Initial),
            position: None,
        };
        s.normalize("2026-12-08");
        s.validate().unwrap();
        assert_eq!(s.tasks.len(), 2);
        assert_ne!(s.tasks[0].id, s.tasks[1].id);
        assert_eq!(s.focused_task_id, None);
        assert_eq!(s.last_daily_reset, "2026-12-08");
        assert_eq!(s.phase, Phase::Pending);
    }

    #[test]
    fn twenty_four_hour_accelerated_soak() {
        let mut s = State::default();
        s.add_task(TaskScope::Daily, "One goal", 0, 60).unwrap();
        let mut count = 0;
        for now in 0..86400 {
            if s.due(now) {
                count += 1;
                s.reset(now, 60);
            }
            s.validate().unwrap();
        }
        assert_eq!(count, 1439);
    }
}

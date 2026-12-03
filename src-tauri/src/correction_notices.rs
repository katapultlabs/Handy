//! One FIFO for correction decisions, independent of recording visibility.
//! All native presentation changes are serialized on the main thread. A notice
//! timer starts only after the frontend acknowledges rendering that token.
use crate::dictionary_store::{DictionaryManager, DictionaryRow};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

const READING_MS: u64 = 8_000;
const CHANGED: &str = "correction-notice-changed";

/// What a notice is about.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Type, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionNoticeKind {
    /// A proposed pair waits for an answer: Accept, Reject, and
    /// AcceptInLanguage when `guard_language` is set.
    Ask,
    /// A rule just became active by itself (a History edit, or capture's
    /// second sighting). The notice offers Undo.
    Learned,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type, PartialEq)]
pub struct CorrectionNotice {
    pub token: u64,
    pub entry: DictionaryRow,
    pub kind: CorrectionNoticeKind,
    /// `Some("es")` when "Always in <language>" applies to an Ask notice.
    pub guard_language: Option<String>,
    pub remaining_ms: u64,
    pub pending_count: u32,
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type, PartialEq)]
pub struct CorrectionNoticeSnapshot {
    pub revision: u64,
    pub recording: bool,
    pub notice: Option<CorrectionNotice>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionNoticeAction {
    /// Ask: make the rule active in every language.
    Accept,
    /// Ask: never propose the pair again.
    Reject,
    /// Ask: make the rule active in `guard_language` only.
    AcceptInLanguage,
    /// Learned: remove the rule and never learn the pair again.
    Undo,
}

/// One notice waiting for its turn on screen.
#[derive(Debug, Clone, PartialEq)]
pub struct NoticeRequest {
    pub entry: DictionaryRow,
    pub kind: CorrectionNoticeKind,
    pub guard_language: Option<String>,
}

impl NoticeRequest {
    pub fn ask(entry: DictionaryRow, guard_language: Option<String>) -> Self {
        Self {
            entry,
            kind: CorrectionNoticeKind::Ask,
            guard_language,
        }
    }

    pub fn learned(entry: DictionaryRow) -> Self {
        Self {
            entry,
            kind: CorrectionNoticeKind::Learned,
            guard_language: None,
        }
    }
}

struct ActiveNotice {
    request: NoticeRequest,
    token: u64,
    remaining: u64,
    started: Option<u64>,
    acknowledged: bool,
    paused: bool,
    busy: bool,
}

impl ActiveNotice {
    fn remaining_at(&self, now: u64) -> u64 {
        self.remaining
            .saturating_sub(self.started.map_or(0, |start| now.saturating_sub(start)))
    }

    fn stop_clock(&mut self, now: u64) {
        self.remaining = self.remaining_at(now);
        self.started = None;
    }
}

#[derive(Default)]
struct NoticeQueue {
    pending: VecDeque<NoticeRequest>,
    active: Option<ActiveNotice>,
    recording: bool,
    revision: u64,
    next_token: u64,
}

impl NoticeQueue {
    fn changed(&mut self) {
        self.revision += 1;
    }

    fn activate_next(&mut self) {
        if self.recording || self.active.is_some() {
            return;
        }
        if let Some(request) = self.pending.pop_front() {
            self.next_token += 1;
            self.active = Some(ActiveNotice {
                request,
                token: self.next_token,
                remaining: READING_MS,
                started: None,
                acknowledged: false,
                paused: false,
                busy: false,
            });
        }
    }

    fn enqueue(&mut self, requests: Vec<NoticeRequest>) {
        for request in requests {
            let id = request.entry.id;
            if request.entry.state == "rejected"
                || self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.request.entry.id == id)
                || self.pending.iter().any(|p| p.entry.id == id)
            {
                continue;
            }
            self.pending.push_back(request);
        }
        self.activate_next();
        self.changed();
    }

    fn set_recording(&mut self, recording: bool, now: u64) {
        if self.recording == recording {
            return;
        }
        self.recording = recording;
        if let Some(active) = &mut self.active {
            active.stop_clock(now);
            self.next_token += 1;
            active.token = self.next_token;
            active.acknowledged = false;
            active.paused = false;
        }
        // A recording event that arrived at the expiry boundary must not
        // leave a zero-duration card stuck waiting to be acknowledged.
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.remaining == 0 && !a.busy)
        {
            self.active = None;
        }
        self.activate_next();
        self.changed();
    }

    fn current_mut(&mut self, token: u64) -> Option<&mut ActiveNotice> {
        if self.recording {
            return None;
        }
        self.active.as_mut().filter(|a| a.token == token)
    }

    fn acknowledge(&mut self, token: u64, now: u64) {
        if let Some(active) = self.current_mut(token) {
            if active.acknowledged {
                return;
            }
            active.acknowledged = true;
            if !active.paused && !active.busy {
                active.started = Some(now);
            }
            self.changed();
        }
    }

    fn pause(&mut self, token: u64, paused: bool, now: u64) {
        if let Some(active) = self.current_mut(token) {
            if active.paused == paused {
                return;
            }
            active.stop_clock(now);
            active.paused = paused;
            if !paused && active.acknowledged && !active.busy {
                active.started = Some(now);
            }
            self.changed();
        }
    }

    fn dismiss(&mut self, token: u64) {
        if self.current_mut(token).is_some_and(|a| !a.busy) {
            self.active = None;
            self.activate_next();
            self.changed();
        }
    }

    fn remove_entry(&mut self, id: i64) {
        self.pending.retain(|request| request.entry.id != id);
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.request.entry.id == id)
        {
            self.active = None;
        }
        self.activate_next();
        self.changed();
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.active = None;
        self.changed();
    }

    fn begin_action(&mut self, token: u64, now: u64) -> Result<(i64, Option<String>), String> {
        let active = self
            .current_mut(token)
            .ok_or("This correction notice has changed")?;
        if active.busy {
            return Err("A correction action is already running".into());
        }
        active.stop_clock(now);
        active.busy = true;
        let id = active.request.entry.id;
        let guard = active.request.guard_language.clone();
        self.changed();
        Ok((id, guard))
    }

    fn failed_action(&mut self, id: i64) {
        if let Some(active) = &mut self.active {
            if active.request.entry.id == id {
                active.busy = false;
                // Preserve the failed decision on screen for a retry. A user
                // action must not consume its remaining reading time.
                active.paused = true;
                self.changed();
            }
        }
    }

    fn timer(&self) -> Option<(u64, u64)> {
        let active = self.active.as_ref()?;
        if self.recording || active.paused || active.busy {
            return None;
        }
        active
            .started
            .map(|start| (active.token, start + active.remaining))
    }

    fn expire(&mut self, token: u64, deadline: u64, now: u64) {
        if self.timer() == Some((token, deadline)) && now >= deadline {
            self.active = None;
            self.activate_next();
            self.changed();
        }
    }

    fn snapshot(&self, now: u64) -> CorrectionNoticeSnapshot {
        CorrectionNoticeSnapshot {
            revision: self.revision,
            recording: self.recording,
            notice: if self.recording {
                None
            } else {
                self.active.as_ref().map(|a| CorrectionNotice {
                    token: a.token,
                    entry: a.request.entry.clone(),
                    kind: a.request.kind,
                    guard_language: a.request.guard_language.clone(),
                    remaining_ms: a.remaining_at(now),
                    pending_count: self.pending.len().min(u32::MAX as usize) as u32,
                    busy: a.busy,
                })
            },
        }
    }
}

static QUEUE: OnceLock<Mutex<NoticeQueue>> = OnceLock::new();
static CLOCK: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn queue() -> &'static Mutex<NoticeQueue> {
    QUEUE.get_or_init(|| Mutex::new(NoticeQueue::default()))
}

/// Must run on the main thread: queue changes and native presentation form one
/// ordered operation, including recording starts, timer expiry, and UI actions.
fn mutate<R>(
    app: &AppHandle,
    force_show: bool,
    change: impl FnOnce(&mut NoticeQueue, u64) -> Result<R, String>,
) -> Result<(R, CorrectionNoticeSnapshot), String> {
    let now = now_ms();
    let (result, before, after, old_timer, timer) = {
        let mut state = queue()
            .lock()
            .map_err(|_| "Correction notice queue unavailable")?;
        let before = state.snapshot(now);
        let old_timer = state.timer();
        let result = change(&mut state, now)?;
        let after = state.snapshot(now);
        (result, before, after, old_timer, state.timer())
    };
    if let Some(notice) = &after.notice {
        if force_show || before.notice.as_ref().map(|n| n.token) != Some(notice.token) {
            log::debug!(
                "correction notice: showing token={} pending={} remaining_ms={}",
                notice.token,
                notice.pending_count,
                notice.remaining_ms
            );
            crate::overlay::show_correction_notice_on_main(app);
        }
    } else if !after.recording && before.notice.is_some() {
        crate::overlay::hide_overlay_window_on_main(app);
    }
    if force_show || before.revision != after.revision {
        let _ = app.emit_to("recording_overlay", CHANGED, &after);
    }
    if timer != old_timer {
        if let Some((token, deadline)) = timer {
            schedule_expiry(app.clone(), token, deadline);
        }
    }
    Ok((result, after))
}

// Keep timer recursion outside generic `mutate` so each callback has a finite
// concrete type and scheduling does not recursively monomorphize the presenter.
fn schedule_expiry(handle: AppHandle, token: u64, deadline: u64) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(deadline.saturating_sub(now_ms()))).await;
        let cloned = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            let _ = mutate(&cloned, false, |state, now| {
                state.expire(token, deadline, now);
                Ok(())
            });
        });
    });
}

async fn on_main<R: Send + 'static>(
    app: AppHandle,
    force_show: bool,
    change: impl FnOnce(&mut NoticeQueue, u64) -> Result<R, String> + Send + 'static,
) -> Result<(R, CorrectionNoticeSnapshot), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let cloned = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(mutate(&cloned, force_show, change));
    })
    .map_err(|e| e.to_string())?;
    rx.await
        .map_err(|_| "Correction notice presenter unavailable".to_string())?
}

/// The learner publishes a rule that just became active by itself
/// (Learned) or a pair that waits for an answer (Ask). A rule that merely
/// applies shows nothing, and fuzzy proposals stay in Settings.
pub fn enqueue(app: &AppHandle, requests: Vec<NoticeRequest>) {
    if requests.is_empty() {
        return;
    }
    let cloned = app.clone();
    let _ = app.run_on_main_thread(move || {
        let settings = crate::settings::get_settings(&cloned);
        if !settings.experimental_enabled {
            return;
        }
        let _ = mutate(&cloned, false, |state, _| {
            state.enqueue(requests);
            Ok(())
        });
    });
}

pub fn remove_entry(app: &AppHandle, id: i64) {
    let cloned = app.clone();
    let _ = app.run_on_main_thread(move || {
        let _ = mutate(&cloned, false, |state, _| {
            state.remove_entry(id);
            Ok(())
        });
    });
}

/// Turning Dictionary off clears transient notices; stored choices remain.
pub fn clear(app: &AppHandle) {
    let cloned = app.clone();
    let _ = app.run_on_main_thread(move || {
        let _ = mutate(&cloned, false, |state, _| {
            state.clear();
            Ok(())
        });
    });
}

pub fn recording_started_on_main(app: &AppHandle) {
    let _ = mutate(app, false, |state, now| {
        state.set_recording(true, now);
        Ok(())
    });
}

/// Returns whether a correction is now using the shared window.
pub fn recording_finished_on_main(app: &AppHandle) -> bool {
    mutate(app, false, |state, now| {
        state.set_recording(false, now);
        Ok(())
    })
    .ok()
    .is_some_and(|(_, snapshot)| snapshot.notice.is_some())
}

#[tauri::command]
#[specta::specta]
pub async fn get_correction_notice(app: AppHandle) -> Result<CorrectionNoticeSnapshot, String> {
    on_main(app, true, |_, _| Ok(()))
        .await
        .map(|(_, snapshot)| snapshot)
}

#[tauri::command]
#[specta::specta]
pub async fn acknowledge_correction_notice(
    app: AppHandle,
    token: u64,
) -> Result<CorrectionNoticeSnapshot, String> {
    on_main(app, false, move |state, now| {
        let first_ack = state
            .current_mut(token)
            .is_some_and(|active| !active.acknowledged);
        state.acknowledge(token, now);
        if first_ack {
            log::debug!("correction notice: rendered token={token}");
        }
        Ok(())
    })
    .await
    .map(|(_, snapshot)| snapshot)
}

#[tauri::command]
#[specta::specta]
pub async fn pause_correction_notice(
    app: AppHandle,
    token: u64,
    paused: bool,
) -> Result<CorrectionNoticeSnapshot, String> {
    on_main(app, false, move |state, now| {
        state.pause(token, paused, now);
        Ok(())
    })
    .await
    .map(|(_, snapshot)| snapshot)
}

#[tauri::command]
#[specta::specta]
pub async fn dismiss_correction_notice(
    app: AppHandle,
    token: u64,
) -> Result<CorrectionNoticeSnapshot, String> {
    on_main(app, false, move |state, _| {
        state.dismiss(token);
        Ok(())
    })
    .await
    .map(|(_, snapshot)| snapshot)
}

#[tauri::command]
#[specta::specta]
pub async fn act_on_correction_notice(
    app: AppHandle,
    token: u64,
    action: CorrectionNoticeAction,
) -> Result<CorrectionNoticeSnapshot, String> {
    let ((id, guard), _) = on_main(app.clone(), false, move |state, now| {
        state.begin_action(token, now)
    })
    .await?;
    let manager = app
        .try_state::<Arc<DictionaryManager>>()
        .map(|m| Arc::clone(&m));
    let result = if let Some(manager) = manager {
        tauri::async_runtime::spawn_blocking(move || match action {
            CorrectionNoticeAction::Accept => manager.confirm_dictionary_entry(id),
            CorrectionNoticeAction::AcceptInLanguage => {
                let language = guard.ok_or_else(|| anyhow::anyhow!("no language to keep to"))?;
                manager.confirm_dictionary_entry(id)?;
                manager.set_language(id, Some(&language))
            }
            CorrectionNoticeAction::Reject | CorrectionNoticeAction::Undo => {
                manager.reject_dictionary_entry(id)
            }
        })
        .await
        .map_err(|err| err.to_string())
        .and_then(|result| result.map_err(|e| e.to_string()))
    } else {
        Err("Dictionary is not ready".into())
    };
    let succeeded = result.is_ok();
    let (_, snapshot) = on_main(app, false, move |state, _| {
        if succeeded {
            state.remove_entry(id);
        } else {
            state.failed_action(id);
        }
        Ok(())
    })
    .await?;
    result.map(|_| snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictionary::CaseMode;

    fn row(id: i64) -> DictionaryRow {
        DictionaryRow {
            id,
            wrong: format!("wrong{id}"),
            right: format!("right{id}"),
            case_mode: CaseMode::Exact,
            source: "capture".into(),
            state: "proposed".into(),
            enabled: true,
            auto_learned: false,
            context_words: vec![],
            seen_count: 1,
            language: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn ask(id: i64) -> NoticeRequest {
        NoticeRequest::ask(row(id), None)
    }

    fn token(q: &NoticeQueue) -> u64 {
        q.active.as_ref().unwrap().token
    }

    #[test]
    fn disabling_discards_notices_and_invalidates_in_flight_timers() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1), ask(2)]);
        let old = token(&q);
        q.acknowledge(old, 0);
        q.clear();
        assert!(q.snapshot(100).notice.is_none());
        q.set_recording(true, 100);
        q.set_recording(false, 200);
        assert!(q.snapshot(200).notice.is_none());
        q.enqueue(vec![ask(3)]);
        q.expire(old, 8000, 8000);
        assert_eq!(q.snapshot(8000).notice.unwrap().entry.id, 3);
        assert!(q.begin_action(old, 8000).is_err());
    }

    #[test]
    fn burst_batches_are_fifo_and_deduplicated() {
        let mut q = NoticeQueue::default();
        q.set_recording(true, 0);
        q.enqueue(vec![ask(1), ask(2)]);
        q.enqueue(vec![ask(2), ask(3)]);
        assert!(q.snapshot(0).notice.is_none());
        q.set_recording(false, 100);
        for id in [1, 2, 3] {
            assert_eq!(q.snapshot(100).notice.unwrap().entry.id, id);
            q.dismiss(token(&q));
        }
        assert!(q.snapshot(100).notice.is_none());
    }

    #[test]
    fn reading_time_starts_only_after_actual_render_acknowledgement() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1)]);
        let id = token(&q);
        assert!(q.timer().is_none());
        q.acknowledge(id, 100_000);
        assert_eq!(q.timer(), Some((id, 108_000)));
        q.acknowledge(id, 105_000);
        assert_eq!(q.timer(), Some((id, 108_000)));
    }

    #[test]
    fn recording_restores_remaining_reading_time_with_a_fresh_token() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1), ask(2)]);
        let old = token(&q);
        q.acknowledge(old, 0);
        q.set_recording(true, 2000);
        assert!(q.snapshot(3000).notice.is_none());
        q.expire(old, 8000, 9000);
        q.set_recording(false, 10_000);
        let new = token(&q);
        assert_ne!(new, old);
        assert_eq!(q.snapshot(10_000).notice.unwrap().remaining_ms, 6000);
        q.acknowledge(old, 11_000);
        assert!(q.timer().is_none());
        q.acknowledge(new, 11_000);
        assert_eq!(q.timer(), Some((new, 17_000)));
        q.expire(old, 8000, 12_000);
        assert_eq!(q.active.as_ref().unwrap().request.entry.id, 1);
    }

    #[test]
    fn hover_and_slow_actions_do_not_consume_reading_time() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1)]);
        let id = token(&q);
        q.acknowledge(id, 0);
        q.pause(id, true, 1000);
        assert!(q.timer().is_none());
        q.pause(id, false, 10_000);
        assert_eq!(q.timer(), Some((id, 17_000)));
        q.begin_action(id, 11_000).unwrap();
        assert!(q.timer().is_none());
        q.failed_action(1);
        assert!(q.timer().is_none());
        q.pause(id, false, 20_000);
        assert_eq!(q.timer(), Some((id, 26_000)));
    }

    #[test]
    fn old_timer_cannot_hide_next_notice_and_each_gets_full_time() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1)]);
        let old = token(&q);
        q.acknowledge(old, 0);
        q.enqueue(vec![ask(2)]);
        q.dismiss(old);
        let new = token(&q);
        q.acknowledge(new, 3000);
        q.expire(old, 8000, 8000);
        assert_eq!(q.active.as_ref().unwrap().request.entry.id, 2);
        assert_eq!(q.timer(), Some((new, 11_000)));
        q.expire(new, 11_000, 11_000);
        assert!(q.active.is_none());
    }

    #[test]
    fn stale_clicks_and_external_decisions_do_not_affect_next_entry() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1), ask(2), ask(3)]);
        let old = token(&q);
        q.remove_entry(1);
        q.remove_entry(3);
        assert!(q.begin_action(old, 0).is_err());
        q.dismiss(old);
        assert_eq!(q.active.as_ref().unwrap().request.entry.id, 2);
        assert_eq!(q.snapshot(0).notice.unwrap().pending_count, 0);
    }

    #[test]
    fn notices_carry_their_kind_and_guard_language() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![
            NoticeRequest::learned(row(1)),
            NoticeRequest::ask(row(2), Some("en".into())),
        ]);
        let learned = q.snapshot(0).notice.unwrap();
        assert_eq!(learned.kind, CorrectionNoticeKind::Learned);
        assert_eq!(learned.guard_language, None);
        q.dismiss(token(&q));
        let asked = q.snapshot(0).notice.unwrap();
        assert_eq!(asked.kind, CorrectionNoticeKind::Ask);
        assert_eq!(asked.guard_language.as_deref(), Some("en"));
        assert_eq!(
            q.begin_action(token(&q), 0).unwrap(),
            (2, Some("en".to_string()))
        );
    }

    #[test]
    fn action_can_complete_after_recording_interrupts_its_notice() {
        let mut q = NoticeQueue::default();
        q.enqueue(vec![ask(1), ask(2)]);
        let (id, _) = q.begin_action(token(&q), 0).unwrap();
        q.set_recording(true, 1);
        q.remove_entry(id);
        q.set_recording(false, 2);
        assert_eq!(q.active.as_ref().unwrap().request.entry.id, 2);
        assert!(!q.active.as_ref().unwrap().busy);
    }
}

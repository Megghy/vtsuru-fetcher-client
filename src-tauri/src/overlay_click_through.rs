use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Manager, WebviewWindow};

const ALLOWED_OVERLAY_LABELS: &[&str] = &["danmaku-window", "gift-window"];
const POLL_INTERVAL: Duration = Duration::from_millis(30);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.width && py >= self.y && py <= self.y + self.height
    }
}

#[derive(Debug, Clone, Default)]
struct OverlayWindowState {
    click_through: bool,
    interactive_rects: Vec<LogicalRect>,
    applied_ignore: Option<bool>,
    revision: u64,
}

struct OverlayClickThroughManager {
    states: Mutex<HashMap<String, OverlayWindowState>>,
    poller_running: AtomicBool,
}

impl OverlayClickThroughManager {
    fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            poller_running: AtomicBool::new(false),
        }
    }

    fn has_active_hotzone(&self) -> bool {
        let states = self.states.lock();
        states
            .values()
            .any(|s| s.click_through && !s.interactive_rects.is_empty())
    }

    fn ensure_poller(&self, app: &AppHandle) {
        if !self.has_active_hotzone() {
            return;
        }
        if self
            .poller_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let app_handle = app.clone();
        tauri::async_runtime::spawn(async move {
            let mgr = manager();
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;

                let snapshots: Vec<(String, u64, bool, Vec<LogicalRect>, Option<bool>)> = {
                    let states = mgr.states.lock();
                    states
                        .iter()
                        .filter(|(_, s)| s.click_through && !s.interactive_rects.is_empty())
                        .map(|(label, s)| {
                            (
                                label.clone(),
                                s.revision,
                                s.click_through,
                                s.interactive_rects.clone(),
                                s.applied_ignore,
                            )
                        })
                        .collect()
                };

                if snapshots.is_empty() {
                    mgr.poller_running.store(false, Ordering::SeqCst);
                    // Re-check after clearing flag to avoid lost wakeup
                    if mgr.has_active_hotzone()
                        && mgr
                            .poller_running
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                    {
                        continue;
                    }
                    break;
                }

                let mut missing_labels = Vec::new();
                for (label, revision, click_through, rects, applied_ignore) in snapshots {
                    let Some(window) = app_handle.get_webview_window(&label) else {
                        missing_labels.push(label);
                        continue;
                    };

                    let desired = compute_desired_ignore(&window, click_through, &rects);
                    if applied_ignore == Some(desired) {
                        continue;
                    }

                    let still_current = {
                        let states = mgr.states.lock();
                        states
                            .get(&label)
                            .map(|s| s.revision == revision)
                            .unwrap_or(false)
                    };
                    if !still_current {
                        continue;
                    }

                    match window.set_ignore_cursor_events(desired) {
                        Ok(()) => {
                            log::info!(
                                "[OverlayClickThrough] poller flip label={} ignore={} (rects={})",
                                label,
                                desired,
                                rects.len()
                            );
                            let mut states = mgr.states.lock();
                            if let Some(state) = states.get_mut(&label) {
                                if state.revision == revision {
                                    state.applied_ignore = Some(desired);
                                }
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "[OverlayClickThrough] poller set_ignore_cursor_events failed label={} ignore={}: {}",
                                label,
                                desired,
                                err
                            );
                        }
                    }
                }

                if !missing_labels.is_empty() {
                    let mut states = mgr.states.lock();
                    for label in missing_labels {
                        states.remove(&label);
                    }
                }
            }
        });
    }
}

fn manager() -> &'static OverlayClickThroughManager {
    static INSTANCE: OnceLock<OverlayClickThroughManager> = OnceLock::new();
    INSTANCE.get_or_init(OverlayClickThroughManager::new)
}

fn validate_label(label: &str) -> Result<(), String> {
    if ALLOWED_OVERLAY_LABELS.contains(&label) {
        Ok(())
    } else {
        Err(format!("不支持的浮窗标识: {label}"))
    }
}

fn cursor_hits_any_rect(
    cursor_phys_x: f64,
    cursor_phys_y: f64,
    origin_phys_x: i32,
    origin_phys_y: i32,
    scale_factor: f64,
    rects: &[LogicalRect],
) -> bool {
    if !scale_factor.is_finite() || scale_factor <= 0.0 || rects.is_empty() {
        return false;
    }
    let rel_x = (cursor_phys_x - origin_phys_x as f64) / scale_factor;
    let rel_y = (cursor_phys_y - origin_phys_y as f64) / scale_factor;
    rects.iter().any(|r| r.contains(rel_x, rel_y))
}

fn compute_desired_ignore(
    window: &WebviewWindow,
    click_through: bool,
    rects: &[LogicalRect],
) -> bool {
    if !click_through {
        return false;
    }
    if rects.is_empty() {
        return true;
    }
    if !window.is_visible().unwrap_or(false) {
        return true;
    }

    let (Ok(cursor), Ok(origin), Ok(scale)) = (
        window.cursor_position(),
        window.inner_position(),
        window.scale_factor(),
    ) else {
        return true;
    };

    !cursor_hits_any_rect(cursor.x, cursor.y, origin.x, origin.y, scale, rects)
}

fn apply_for_label(app: &AppHandle, label: &str) -> Result<(), String> {
    let mgr = manager();
    let Some((revision, click_through, rects, prev_applied)) = ({
        let states = mgr.states.lock();
        states.get(label).map(|s| {
            (
                s.revision,
                s.click_through,
                s.interactive_rects.clone(),
                s.applied_ignore,
            )
        })
    }) else {
        return Ok(());
    };

    if let Some(window) = app.get_webview_window(label) {
        let desired = compute_desired_ignore(&window, click_through, &rects);
        if prev_applied != Some(desired) {
            log::info!(
                "[OverlayClickThrough] apply label={} click_through={} rects={} => ignore={}",
                label,
                click_through,
                rects.len(),
                desired
            );
        }
        window
            .set_ignore_cursor_events(desired)
            .map_err(|e| format!("设置窗口鼠标穿透失败: {e}"))?;

        let mut states = mgr.states.lock();
        if let Some(state) = states.get_mut(label) {
            if state.revision == revision {
                state.applied_ignore = Some(desired);
            }
        }
    }

    mgr.ensure_poller(app);
    Ok(())
}

pub fn cleanup_window(label: &str) {
    if !ALLOWED_OVERLAY_LABELS.contains(&label) {
        return;
    }
    let mut states = manager().states.lock();
    states.remove(label);
}

pub fn unlock_all_overlays(app: &AppHandle) {
    for &label in ALLOWED_OVERLAY_LABELS {
        {
            let mut states = manager().states.lock();
            let entry = states.entry(label.to_string()).or_default();
            entry.click_through = false;
            entry.revision = entry.revision.wrapping_add(1);
        }
        let _ = apply_for_label(app, label);
    }
}

#[tauri::command]
pub async fn set_overlay_click_through(
    app: AppHandle,
    label: String,
    enabled: bool,
) -> Result<(), String> {
    validate_label(&label)?;
    {
        let mut states = manager().states.lock();
        let entry = states.entry(label.clone()).or_default();
        entry.click_through = enabled;
        entry.revision = entry.revision.wrapping_add(1);
    }
    apply_for_label(&app, &label)
}

#[tauri::command]
pub async fn set_overlay_interactive_rects(
    app: AppHandle,
    label: String,
    rects: Vec<LogicalRect>,
) -> Result<(), String> {
    validate_label(&label)?;
    let valid_rects: Vec<LogicalRect> = rects.into_iter().filter(LogicalRect::is_valid).collect();
    {
        let mut states = manager().states.lock();
        let entry = states.entry(label.clone()).or_default();
        entry.interactive_rects = valid_rects;
        entry.revision = entry.revision.wrapping_add(1);
    }
    apply_for_label(&app, &label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_handles_dpi_scaling() {
        let rects = vec![LogicalRect {
            x: 360.0,
            y: 8.0,
            width: 30.0,
            height: 30.0,
        }];
        // Window origin at (150, 150) physical, scale 1.5 -> logical (375, 20) is physical (150 + 562.5, 150 + 30)
        assert!(cursor_hits_any_rect(712.5, 180.0, 150, 150, 1.5, &rects));
        // Outside to the left
        assert!(!cursor_hits_any_rect(600.0, 180.0, 150, 150, 1.5, &rects));
        // Invalid scale returns false
        assert!(!cursor_hits_any_rect(712.5, 180.0, 150, 150, 0.0, &rects));
    }
}

//! The settings of the YSM models: the `ysmModels` line of
//! `horizon-extras.txt` and the Extras page section. Like the
//! cosmetics, the lines store registers with or without the feature
//! (so the switch survives it) and the page section only with it.
//!
//! The state is process-global: Stage 1 loads one pack for every
//! player, so there is no per-seat state to serve the way the
//! cosmetics serve theirs.

use horizon_hooks::pages::{Act, Label, Page, Place, Row};
use horizon_hooks::settings::Store;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The line's key in the extras file.
pub(super) const KEY: &str = "ysmModels";

static ON: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);

pub(super) fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The last load's outcome, kept here because the page reads it and
/// the frame hook (which owns the load) writes it.
#[derive(Clone)]
pub(super) enum LoadStatus {
    Loading,
    /// The loaded model's display name (`ysm.json`'s name, else the
    /// geometry id).
    Loaded(String),
    /// Why the pack did not load, in the loader's words.
    Failed(String),
}

static STATUS: Mutex<Option<LoadStatus>> = Mutex::new(None);

pub(super) fn set_status(status: LoadStatus) {
    if let Ok(mut slot) = STATUS.lock() {
        *slot = Some(status);
    }
}

fn status() -> Option<LoadStatus> {
    STATUS.lock().ok().and_then(|slot| slot.clone())
}

/// The reload button's request, taken by the frame hook.
pub(super) fn take_reload() -> bool {
    RELOAD.swap(false, Ordering::Relaxed)
}

pub(super) static STORE: Lines = Lines;

/// The `ysmModels` line of `horizon-extras.txt`, the cosmetics' file.
pub(super) struct Lines;

impl Store for Lines {
    fn file(&self) -> &'static str {
        horizon_cosmetics::prefs::FILE
    }

    fn owns(&self, key: &str) -> bool {
        key == KEY
    }

    fn load(&self, _key: &str, value: &str) {
        match value {
            "true" => ON.store(true, Ordering::Relaxed),
            "false" => ON.store(false, Ordering::Relaxed),
            _ => {}
        }
    }

    fn save(&self, line: &mut dyn FnMut(&str, &str)) {
        line(KEY, if on() { "true" } else { "false" });
    }

    fn is_default(&self) -> bool {
        !on()
    }
}

pub(super) static SECTION: Section = Section;

/// The Extras page section: the switch and the reload button.
pub(super) struct Section;

impl Page for Section {
    fn id(&self) -> &'static str {
        "horizon-ysm.extras"
    }

    fn title(&self) -> &'static str {
        "horizon.extras.header.ysm"
    }

    fn place(&self) -> Place {
        Place::Extras
    }

    fn rows(&self, rows: &mut Vec<Row>) {
        rows.push(Row::Toggle {
            label: "horizon.extras.ysm_models",
            on: on(),
        });
        rows.push(Row::button("horizon.extras.ysm_reload"));
        // While the switch is on, say what the load did: the model
        // in use, or why there is none.
        if on() {
            match status() {
                Some(LoadStatus::Loading) => rows.push(Row::Note(horizon_client::lang::get(
                    "horizon.extras.ysm_status.loading",
                ))),
                Some(LoadStatus::Loaded(name)) => {
                    rows.push(Row::Note(horizon_client::lang::tr(
                        "horizon.extras.ysm_status.loaded",
                        &[&name],
                    )));
                }
                Some(LoadStatus::Failed(why)) => {
                    rows.push(Row::Note(horizon_client::lang::tr(
                        "horizon.extras.ysm_status.failed",
                        &[&why],
                    )));
                }
                None => {}
            }
        }
    }

    fn act(&self, row: usize, act: Act) {
        match (row, act) {
            (0, Act::Press) | (0, Act::PressBack) => ON.store(!on(), Ordering::Relaxed),
            (1, Act::Press) => RELOAD.store(true, Ordering::Relaxed),
            _ => {}
        }
    }

    fn tooltip(&self, row: usize) -> Option<Label> {
        [
            "horizon.extras.ysm_models.tooltip",
            "horizon.extras.ysm_reload.tooltip",
        ]
        .get(row)
        .map(|key| Label::Key(key))
    }
}
